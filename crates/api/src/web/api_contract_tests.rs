use super::access_roles::{
    AccessRoleWire, AccessRolesBody, AccessRolesRead, AccessRolesResponse, AccessRolesSaveResponse,
};
use super::api::{
    AddBadwordResponse, BadwordAddConfigPatch, BadwordAddManyConfigPatch, BadwordDeleteConfigPatch,
    BadwordMatchItem, BanBody, BanReasonBody, BansQuery, BansResponse, CommandConfigRow,
    CommandDetailResponse, CommandListResponse, CopyConfigResponse, CreateCommandResponse,
    DeleteBadwordResponse, EventsQuery, EventsResponse, GuildAnalyticsModerator,
    GuildAnalyticsResponse, GuildConfigResponse, GuildStatsResponse, LogChannelConfigRow,
    LogChannelDetailResponse, LogChannelEntry, LogChannelListResponse, LogFilterResponse,
    NicknameReconcilePatch, OkResponse, RuleConfigPatch, RuleConfigRow, RuleDetailResponse,
    RuleMutationResponse, SettingsConfigPatch, SettingsOverrideWire, SettingsWire,
    TemplateConfigPatch, TemplateDetailResponse, TemplateListResponse, TemplateMutationResponse,
    TestBadwordsResponse, TestRegexResponse, UpdateSettingsResponse, template_wire,
};
use super::backups::{
    ApplyRestoreRequest, BackupArtifactRecord, BackupConfiguredStore, BackupDeploymentInfo,
    BackupJobResponse, BackupJobSnapshot, BackupRestoreCancelResponse,
    BackupRestorePreviewResponse, BackupRestoreUnlockResponse, BackupsOverview,
    CancelRestoreRequest, ExportRequest, UnlockRequest,
};
use super::bunny_costs;
use super::cases::{
    CaseDeleteRolesBody, CaseDeleteRolesResponse, CaseDeleteRolesRevisionResponse, CaseDetailPage,
    CaseDetailResponse, CaseEvidenceItem, CaseEvidenceListResponse, CaseHistoryItem,
    CaseHistoryResponse, CaseListResponse, CaseNoteResponse, CasePage, DirectoryNameEntry,
    NoteBody, RemoveCaseResponse,
};
use super::deletions::{
    self, CreateBody, DeletionPreviewResponse, DeletionRequestResponse, DeletionStepResponse,
    GuildDeletionListResponse, HostedGuildInfo, OwnerConfirmBody, OwnerCreateResponse,
    OwnerDeletionListResponse, OwnerGroupedDeletionRequest, OwnerGuildDeletionRequest,
    OwnerGuildOutcome, OwnerGuildsResponse, VerifyBody,
};
use super::directory::{DirectoryOverviewResponse, LeaveBody};
use super::legal::PublicDetails;
use super::list_controls::{ListQuery, SortDirection};
use super::members::{
    HistoryQuery, MemberListResponse, MemberNamesBody, MembersQuery, SyncActionBody,
};
use super::platform::{
    PlatformAnalyticsResponse, PlatformGuildMembers, PlatformMembersCounted,
    PlatformMembersResponse, PlatformQuery,
};
use super::preview::{LaunchBody, PreviewExitResponse, PreviewLaunchResponse, PreviewProfile};
use super::recovery::{RecoveryOperationResponse, RecoveryStatusResponse};
use super::server_admins::{
    AdminRequestSummaryWire, AdminReview, ChangedResponse, EnrollmentCandidateWire,
    EnrollmentSubmission, EnrollmentsResponse, GrantBody, GrantRevision, InstallUrlResponse,
    ManagedGuildRole, ManagedServerWire, RemoveEnrollmentBody, RequestRevision, RevokeGuildBody,
    ServerAdminsListResponse, SetLimitBody,
};
use super::server_names::ServerNamesResponse;
use super::system_admins::{
    GrantBody as SystemAdminGrantBody, RevokeBody as SystemAdminRevokeBody,
    SystemAdminsListResponse,
};
use super::system_log_channels::{Destinations, SaveDestination, parse_channel_id};
use super::updates::{
    AlertChannelRequest, CheckRequest, CompatibilityCheck, InstallRequest, PolicyRequest,
    UpdateInstallQueuedResponse, UpdatesSnapshot,
};
use super::usage::UsageOverviewResponse;
use super::{
    ApiError, LogoutResponse, MeEnrollmentGuildWire, MeGuildAccess, MeGuildWire, MePreviewWire,
    MeResponse, MeUserWire, resources, save, usage,
};
use crate::bot_actions::{Action, MemberSyncOperation};
use crate::config::LegalConfig;
use crate::db::guild_data::{
    AccessLevel, CaseAction, CaseData, CaseEvidence, CaseHistoryBody, CaseHistoryData, CaseId,
    CaseOutcome, CaseReasonCorrection, CaseRedaction, CaseSort, CaseSource, CaseSourceKind,
    CaseSummary, DeletionOrigin, DeletionRequest, DeletionRequestId, DeletionState,
    DirectoryCoverage, DirectoryTotals, ErasureCounts, ErasurePreview, MEMBER_SYNC_STATES,
    MemberHistoryEntry, MemberHistoryPage, MemberProfile, MemberSort, MemberStatusFilter,
    MemberSyncPhase, MemberSyncStatus, OnboardingTrapSetup, SERVER_CHANNEL_KINDS,
    ServerChannelName, ServerNames, ServerRoleName, TextEvidence, VerificationMethod,
};
use crate::db::{
    ANALYTICS_RANGES, AUDIT_EXTRA_EVENT_TYPES, AnalyticsPoint, BAN_REASON_EDIT_EVENT,
    BOT_ACTION_STATES, BackupAuditAction, BackupAuditEntry, BackupAuditOutcome, BadwordView,
    BanListModerator, BanListSort, BanListStatus, BanReasonEdit, BanRow, BootMismatchExpected,
    BootMismatchRecord, BotAction, CapacityRuntimeStatus, ComponentObservation, ComponentRelease,
    ComponentUpdate, CoreErasurePreview, EventListSort, EventRow, GuildActivityTotals,
    GuildEnrollment, KnownBadImage, LauncherCompatibility, LogFilter, ManagedServerAdmin,
    ManagedServerStatus, NicknameReconcileState, NicknameReconcileStatus, OwnerServerRow,
    PlatformAnalytics, PreviousTotals, RankedCount, ServerAdminError, ServerAdminGrant,
    ServerAdminRequest, ServerEnrollmentRemoval, ServerEnrollmentRequest,
    ServerEnrollmentReviewQueue, ServerEnrollmentStatus, ServiceUpgrade, Stats, SystemAdminGrant,
    SystemLogDestinationRow, UPDATE_CADENCES, UPDATE_CHANNELS, UPDATE_COMPONENTS,
    UPDATE_CONTROL_PROTOCOL, UpgradeCompatibility, UpgradePhase, UpgradeProof, UpgradeService,
};
use axum::extract::Query;
use axum::http::Uri;
use axum::response::IntoResponse;
use chrono::{DateTime, NaiveDate, Utc};
use jmodguard::backup::confirmation_phrase_for_checksum;
use jmodguard::backup::format::{
    BackupPreview, PreviewDbSummary, PreviewEvidenceSummary, PreviewStoreSummary, StorePolicyWire,
};
use jmodguard::ban_reason::BanAttemptTag;
use jmodguard::capacity::{GROWTH_STOP_BYTES, PRESSURE_BYTES, SNAPSHOT_PAUSE_BYTES};
use jmodguard::cgroup::{CgroupScopes, CpuLimit, MemoryLimit, MemorySource, MemoryUse};
use jmodguard::custom_rules::MEDIA_PRESET_CHANNEL_KINDS;
use jmodguard::db::bunny_costs::{BunnyCdnUsage, BunnyCpuAverages, BunnyService};
use jmodguard::db::guild_stores::StorePolicy;
use jmodguard::db::usage::{BreakdownQuality, DatabaseUsage, SnapshotHealth, UsageCategories};
use jmodguard::resources::{DiskUse, ProcessInfo, ProcessStatus};
use jmodguard::types::{
    ACTIVITY_LOG_EVENTS, AUTOMOD_VELOCITY_MAX_MESSAGES, AUTOMOD_WINDOW_MAX_SECS, ActionDef,
    Behavior, CommandDef, EVENT_TYPES, GuildSettings, GuildSettingsOverride, PlanStep, RULE_IDS,
    RuleDef,
};
use jmodguard_updater::LauncherStatusState;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Collect every variant of a wire enum by stepping through an exhaustive
/// `match` chain. Adding a variant forces updating the `next` match, which
/// directly emits the new variant into the serialized contract fixture.
fn collect_chain<T>(first: T, mut next: impl FnMut(&T) -> Option<T>) -> Vec<T> {
    let mut items = Vec::new();
    let mut cursor = Some(first);
    while let Some(item) = cursor {
        let following = next(&item);
        items.push(item);
        cursor = following;
    }
    items
}

fn all_deletion_origins() -> Vec<DeletionOrigin> {
    collect_chain(DeletionOrigin::Guild, |origin| match origin {
        DeletionOrigin::Guild => Some(DeletionOrigin::Operator),
        DeletionOrigin::Operator => None,
    })
}

fn all_deletion_states() -> Vec<DeletionState> {
    collect_chain(DeletionState::Verifying, |state| match state {
        DeletionState::Verifying => Some(DeletionState::Verified),
        DeletionState::Verified => Some(DeletionState::Queued),
        DeletionState::Queued => Some(DeletionState::Attention),
        DeletionState::Attention => Some(DeletionState::Complete),
        DeletionState::Complete => None,
    })
}

fn all_verification_methods() -> Vec<VerificationMethod> {
    collect_chain(VerificationMethod::DiscordDm, |method| match method {
        VerificationMethod::DiscordDm => Some(VerificationMethod::ServerMessage),
        VerificationMethod::ServerMessage => Some(VerificationMethod::SignedInTicket),
        VerificationMethod::SignedInTicket => Some(VerificationMethod::OtherChannel),
        VerificationMethod::OtherChannel => None,
    })
}

fn all_member_sync_operations() -> Vec<MemberSyncOperation> {
    collect_chain(MemberSyncOperation::Pause, |op| match op {
        MemberSyncOperation::Pause => Some(MemberSyncOperation::Resume),
        MemberSyncOperation::Resume => Some(MemberSyncOperation::Retry),
        MemberSyncOperation::Retry => Some(MemberSyncOperation::Reconcile),
        MemberSyncOperation::Reconcile => None,
    })
}

fn all_sample_actions() -> Vec<Action> {
    collect_chain(
        Action::Ban {
            user_id: 234567890123456789,
            reason: "spam".to_owned(),
            delete_message_days: 1,
            duration_minutes: Some(60),
        },
        |action| match action {
            Action::Ban { .. } => Some(Action::Unban {
                user_id: 234567890123456789,
                reason: "appeal accepted".to_owned(),
            }),
            Action::Unban { .. } => Some(Action::SetLogChannel {
                event: "member_ban".to_owned(),
                channel_id: Some(345678901234567890),
            }),
            Action::SetLogChannel { .. } => Some(Action::MemberSync {
                operation: MemberSyncOperation::Reconcile,
            }),
            Action::MemberSync { .. } => Some(Action::LeaveGuild {}),
            Action::LeaveGuild {} => None,
        },
    )
}

fn all_save_errors() -> Vec<(&'static str, save::SaveError)> {
    collect_chain(
        ("pending", save::SaveError::Pending),
        |(_, err)| match err {
            save::SaveError::Pending => Some(("unknown", save::SaveError::Unknown)),
            save::SaveError::Unknown => Some(("expired", save::SaveError::Expired)),
            save::SaveError::Expired => None,
        },
    )
}

fn all_cpu_limits() -> Vec<CpuLimit> {
    collect_chain(CpuLimit::Millicores(1_500), |limit| match limit {
        CpuLimit::Millicores(_) => Some(CpuLimit::Unlimited),
        CpuLimit::Unlimited => None,
    })
}

fn all_memory_limits() -> Vec<MemoryLimit> {
    collect_chain(MemoryLimit::Bytes(536_870_912), |limit| match limit {
        MemoryLimit::Bytes(_) => Some(MemoryLimit::Unlimited),
        MemoryLimit::Unlimited => None,
    })
}

fn all_memory_sources() -> Vec<MemorySource> {
    collect_chain(MemorySource::CgroupStat, |source| match source {
        MemorySource::CgroupStat => Some(MemorySource::CgroupUsage),
        MemorySource::CgroupUsage => None,
    })
}

fn all_sort_directions() -> Vec<SortDirection> {
    collect_chain(SortDirection::Asc, |dir| match dir {
        SortDirection::Asc => Some(SortDirection::Desc),
        SortDirection::Desc => None,
    })
}

fn all_case_actions() -> Vec<CaseAction> {
    collect_chain(CaseAction::Ban, |action| match action {
        CaseAction::Ban => Some(CaseAction::Delete),
        CaseAction::Delete => Some(CaseAction::Kick),
        CaseAction::Kick => Some(CaseAction::Warning),
        CaseAction::Warning => Some(CaseAction::Timeout),
        CaseAction::Timeout => Some(CaseAction::Unban),
        CaseAction::Unban => Some(CaseAction::TimeoutRemoval),
        CaseAction::TimeoutRemoval => None,
    })
}

fn all_case_outcomes() -> Vec<CaseOutcome> {
    collect_chain(CaseOutcome::Attempted, |outcome| match outcome {
        CaseOutcome::Attempted => Some(CaseOutcome::Succeeded),
        CaseOutcome::Succeeded => Some(CaseOutcome::Failed),
        CaseOutcome::Failed => Some(CaseOutcome::Uncertain),
        CaseOutcome::Uncertain => None,
    })
}

fn all_case_source_kinds() -> Vec<CaseSourceKind> {
    collect_chain(CaseSourceKind::Application, |kind| match kind {
        CaseSourceKind::Application => Some(CaseSourceKind::GatewayObservation),
        CaseSourceKind::GatewayObservation => Some(CaseSourceKind::DiscordAudit),
        CaseSourceKind::DiscordAudit => None,
    })
}

fn all_case_sorts() -> Vec<CaseSort> {
    collect_chain(CaseSort::Date, |sort| match sort {
        CaseSort::Date => Some(CaseSort::Case),
        CaseSort::Case => Some(CaseSort::Action),
        CaseSort::Action => Some(CaseSort::Subject),
        CaseSort::Subject => Some(CaseSort::Actor),
        CaseSort::Actor => Some(CaseSort::Outcome),
        CaseSort::Outcome => None,
    })
}

fn all_sample_case_sources() -> Vec<CaseSource> {
    let op_id = CaseId::try_from("0123456789abcdef0123456789abcdef".to_owned())
        .expect("valid case operation id");
    let obs_id = CaseId::try_from("fedcba9876543210fedcba9876543210".to_owned())
        .expect("valid case observation id");
    collect_chain(
        CaseSource::Application {
            operation_id: op_id,
        },
        move |source| match source {
            CaseSource::Application { .. } => Some(CaseSource::GatewayObservation {
                observation_id: obs_id.clone(),
            }),
            CaseSource::GatewayObservation { .. } => Some(CaseSource::DiscordAudit {
                entry_id: 9007199254740993,
            }),
            CaseSource::DiscordAudit { .. } => None,
        },
    )
}

fn all_database_kinds() -> Vec<usage::DatabaseKind> {
    collect_chain(usage::DatabaseKind::Core, |kind| match kind {
        usage::DatabaseKind::Core => Some(usage::DatabaseKind::Guild),
        usage::DatabaseKind::Guild => None,
    })
}

fn all_usage_health_statuses() -> Vec<usage::UsageHealthStatus> {
    collect_chain(usage::UsageHealthStatus::Normal, |status| match status {
        usage::UsageHealthStatus::Normal => Some(usage::UsageHealthStatus::Pressure),
        usage::UsageHealthStatus::Pressure => Some(usage::UsageHealthStatus::CapturePaused),
        usage::UsageHealthStatus::CapturePaused => Some(usage::UsageHealthStatus::GrowthStopped),
        usage::UsageHealthStatus::GrowthStopped => {
            Some(usage::UsageHealthStatus::ApplicationPaused)
        }
        usage::UsageHealthStatus::ApplicationPaused => Some(usage::UsageHealthStatus::Stale),
        usage::UsageHealthStatus::Stale => Some(usage::UsageHealthStatus::Unavailable),
        usage::UsageHealthStatus::Unavailable => None,
    })
}

fn all_breakdown_qualities() -> Vec<BreakdownQuality> {
    collect_chain(BreakdownQuality::Measured, |quality| match quality {
        BreakdownQuality::Measured => Some(BreakdownQuality::Estimated),
        BreakdownQuality::Estimated => Some(BreakdownQuality::Unavailable),
        BreakdownQuality::Unavailable => None,
    })
}

fn all_store_policies() -> Vec<Value> {
    collect_chain(StorePolicy::Shared, |policy| match policy {
        StorePolicy::Shared => Some(StorePolicy::Dedicated {
            guild_id: 9007199254740993,
        }),
        StorePolicy::Dedicated { .. } => None,
    })
    .into_iter()
    .map(|p| serde_json::to_value(usage::policy(p)).expect("serialize StorePolicyWire"))
    .collect()
}

fn all_directory_coverages() -> Vec<DirectoryCoverage> {
    collect_chain(DirectoryCoverage::Complete, |coverage| match coverage {
        DirectoryCoverage::Complete => Some(DirectoryCoverage::NotStarted),
        DirectoryCoverage::NotStarted => Some(DirectoryCoverage::Importing),
        DirectoryCoverage::Importing => Some(DirectoryCoverage::Stalled),
        DirectoryCoverage::Stalled => Some(DirectoryCoverage::Reconciling),
        DirectoryCoverage::Reconciling => Some(DirectoryCoverage::Uncertain),
        DirectoryCoverage::Uncertain => None,
    })
}

fn all_launcher_status_states() -> Vec<LauncherStatusState> {
    collect_chain(LauncherStatusState::Unknown, |state| match state {
        LauncherStatusState::Unknown => Some(LauncherStatusState::Blocked),
        LauncherStatusState::Blocked => Some(LauncherStatusState::RequiredFirst),
        LauncherStatusState::RequiredFirst => Some(LauncherStatusState::Optional),
        LauncherStatusState::Optional => Some(LauncherStatusState::Satisfied),
        LauncherStatusState::Satisfied => None,
    })
}

fn all_upgrade_phases() -> Vec<UpgradePhase> {
    collect_chain(UpgradePhase::Preparing, |phase| match phase {
        UpgradePhase::Preparing => Some(UpgradePhase::StoppingApi),
        UpgradePhase::StoppingApi => Some(UpgradePhase::StoppingBot),
        UpgradePhase::StoppingBot => Some(UpgradePhase::StartingBot),
        UpgradePhase::StartingBot => Some(UpgradePhase::StartingApi),
        UpgradePhase::StartingApi => Some(UpgradePhase::Complete),
        UpgradePhase::Complete => Some(UpgradePhase::Aborted),
        UpgradePhase::Aborted => None,
    })
}

fn all_backup_audit_actions() -> Vec<BackupAuditAction> {
    collect_chain(BackupAuditAction::ExportCreated, |action| match action {
        BackupAuditAction::ExportCreated => Some(BackupAuditAction::ExportDownloaded),
        BackupAuditAction::ExportDownloaded => Some(BackupAuditAction::RestorePreviewed),
        BackupAuditAction::RestorePreviewed => Some(BackupAuditAction::RestoreStarted),
        BackupAuditAction::RestoreStarted => Some(BackupAuditAction::RestoreSucceeded),
        BackupAuditAction::RestoreSucceeded => Some(BackupAuditAction::RestoreFailed),
        BackupAuditAction::RestoreFailed => Some(BackupAuditAction::RestoreCancelled),
        BackupAuditAction::RestoreCancelled => None,
    })
}

fn all_backup_audit_outcomes() -> Vec<BackupAuditOutcome> {
    collect_chain(BackupAuditOutcome::Success, |outcome| match outcome {
        BackupAuditOutcome::Success => Some(BackupAuditOutcome::Failed),
        BackupAuditOutcome::Failed => Some(BackupAuditOutcome::Cancelled),
        BackupAuditOutcome::Cancelled => None,
    })
}

fn all_member_status_filters() -> Vec<MemberStatusFilter> {
    collect_chain(MemberStatusFilter::Current, |filter| match filter {
        MemberStatusFilter::Current => Some(MemberStatusFilter::Banned),
        MemberStatusFilter::Banned => Some(MemberStatusFilter::PreviouslyBanned),
        MemberStatusFilter::PreviouslyBanned => Some(MemberStatusFilter::All),
        MemberStatusFilter::All => None,
    })
}

fn all_member_sorts() -> Vec<MemberSort> {
    collect_chain(MemberSort::Name, |sort| match sort {
        MemberSort::Name => Some(MemberSort::UserId),
        MemberSort::UserId => Some(MemberSort::Joined),
        MemberSort::Joined => Some(MemberSort::Status),
        MemberSort::Status => None,
    })
}

fn all_member_sync_phases() -> Vec<MemberSyncPhase> {
    collect_chain(MemberSyncPhase::Members, |phase| match phase {
        MemberSyncPhase::Members => Some(MemberSyncPhase::Bans),
        MemberSyncPhase::Bans => Some(MemberSyncPhase::Verify),
        MemberSyncPhase::Verify => Some(MemberSyncPhase::Audit),
        MemberSyncPhase::Audit => Some(MemberSyncPhase::Complete),
        MemberSyncPhase::Complete => None,
    })
}

fn all_ban_list_sorts() -> Vec<BanListSort> {
    collect_chain(BanListSort::Subject, |sort| match sort {
        BanListSort::Subject => Some(BanListSort::Id),
        BanListSort::Id => Some(BanListSort::Reason),
        BanListSort::Reason => Some(BanListSort::Actor),
        BanListSort::Actor => Some(BanListSort::Date),
        BanListSort::Date => Some(BanListSort::Status),
        BanListSort::Status => None,
    })
}

fn all_ban_list_statuses() -> Vec<BanListStatus> {
    collect_chain(BanListStatus::Active, |status| match status {
        BanListStatus::Active => Some(BanListStatus::Unbanned),
        BanListStatus::Unbanned => None,
    })
}

fn all_event_list_sorts() -> Vec<EventListSort> {
    collect_chain(EventListSort::Date, |sort| match sort {
        EventListSort::Date => Some(EventListSort::Event),
        EventListSort::Event => Some(EventListSort::User),
        EventListSort::User => Some(EventListSort::Actor),
        EventListSort::Actor => None,
    })
}

fn all_bunny_services() -> Vec<BunnyService> {
    collect_chain(BunnyService::MagicContainers, |service| match service {
        BunnyService::MagicContainers => Some(BunnyService::CoreDatabase),
        BunnyService::CoreDatabase => Some(BunnyService::GuildDatabase),
        BunnyService::GuildDatabase => Some(BunnyService::Storage),
        BunnyService::Storage => Some(BunnyService::Cdn),
        BunnyService::Cdn => None,
    })
}

fn all_bunny_current_statuses() -> Vec<bunny_costs::CurrentStatus> {
    collect_chain(
        bunny_costs::CurrentStatus::Available,
        |status| match status {
            bunny_costs::CurrentStatus::Available => Some(bunny_costs::CurrentStatus::Partial),
            bunny_costs::CurrentStatus::Partial => Some(bunny_costs::CurrentStatus::Unavailable),
            bunny_costs::CurrentStatus::Unavailable => None,
        },
    )
}

fn all_me_guild_access() -> Vec<MeGuildAccess> {
    collect_chain(MeGuildAccess::None, |access| match access {
        MeGuildAccess::None => Some(MeGuildAccess::Dashboard),
        MeGuildAccess::Dashboard => Some(MeGuildAccess::Moderator),
        MeGuildAccess::Moderator => Some(MeGuildAccess::Settings),
        MeGuildAccess::Settings => Some(MeGuildAccess::Manage),
        MeGuildAccess::Manage => None,
    })
}

fn all_access_levels() -> Vec<AccessLevel> {
    collect_chain(AccessLevel::Dashboard, |level| match level {
        AccessLevel::Dashboard => Some(AccessLevel::Moderator),
        AccessLevel::Moderator => Some(AccessLevel::Settings),
        AccessLevel::Settings => None,
    })
}

fn all_preview_profiles() -> Vec<PreviewProfile> {
    collect_chain(PreviewProfile::Administrator, |profile| match profile {
        PreviewProfile::Administrator => Some(PreviewProfile::Moderator),
        PreviewProfile::Moderator => Some(PreviewProfile::Settings),
        PreviewProfile::Settings => Some(PreviewProfile::Member),
        PreviewProfile::Member => None,
    })
}

fn all_server_enrollment_statuses() -> Vec<ServerEnrollmentStatus> {
    collect_chain(ServerEnrollmentStatus::Pending, |status| match status {
        ServerEnrollmentStatus::Pending => Some(ServerEnrollmentStatus::Approved),
        ServerEnrollmentStatus::Approved => Some(ServerEnrollmentStatus::Active),
        ServerEnrollmentStatus::Active => Some(ServerEnrollmentStatus::Ended),
        ServerEnrollmentStatus::Ended => Some(ServerEnrollmentStatus::Denied),
        ServerEnrollmentStatus::Denied => None,
    })
}

fn all_managed_server_statuses() -> Vec<ManagedServerStatus> {
    collect_chain(ManagedServerStatus::SetUp, |status| match status {
        ManagedServerStatus::SetUp => Some(ManagedServerStatus::Pending),
        ManagedServerStatus::Pending => Some(ManagedServerStatus::BotNotInvited),
        ManagedServerStatus::BotNotInvited => Some(ManagedServerStatus::NotEnrolled),
        ManagedServerStatus::NotEnrolled => None,
    })
}

fn all_managed_guild_roles() -> Vec<ManagedGuildRole> {
    collect_chain(ManagedGuildRole::Owner, |role| match role {
        ManagedGuildRole::Owner => Some(ManagedGuildRole::Administrator),
        ManagedGuildRole::Administrator => Some(ManagedGuildRole::ManageServer),
        ManagedGuildRole::ManageServer => None,
    })
}

fn all_admin_reviews() -> Vec<AdminReview> {
    collect_chain(AdminReview::Approve, |decision| match decision {
        AdminReview::Approve => Some(AdminReview::Deny),
        AdminReview::Deny => None,
    })
}

fn all_server_admin_errors() -> Vec<ServerAdminError> {
    collect_chain(ServerAdminError::GrantRequired, |error| match error {
        ServerAdminError::GrantRequired => Some(ServerAdminError::Changed),
        ServerAdminError::Changed => Some(ServerAdminError::GuildInUse),
        ServerAdminError::GuildInUse => Some(ServerAdminError::Limit),
        ServerAdminError::Limit => Some(ServerAdminError::AwaitingMembership),
        ServerAdminError::AwaitingMembership => Some(ServerAdminError::ApprovalRequired),
        ServerAdminError::ApprovalRequired => Some(ServerAdminError::RateLimited),
        ServerAdminError::RateLimited => None,
    })
}

fn all_sample_plan_steps() -> Vec<PlanStep> {
    collect_chain(
        PlanStep::Reply {
            template: "Done {target}".to_owned(),
        },
        |step| match step {
            PlanStep::Reply { .. } => Some(PlanStep::Dm {
                template: "Heads up {target}".to_owned(),
            }),
            PlanStep::Dm { .. } => Some(PlanStep::Log {
                event: "plan_executed".to_owned(),
                template: "Logged {target}".to_owned(),
            }),
            PlanStep::Log { .. } => Some(PlanStep::AddRole {
                role_id: 9007199254740993,
            }),
            PlanStep::AddRole { .. } => Some(PlanStep::RemoveRole {
                role_id: 9007199254740993,
            }),
            PlanStep::RemoveRole { .. } => Some(PlanStep::Timeout { minutes: 15 }),
            PlanStep::Timeout { .. } => Some(PlanStep::Kick),
            PlanStep::Kick => Some(PlanStep::Ban { delete_days: 1 }),
            PlanStep::Ban { .. } => Some(PlanStep::DeleteCommandMessage),
            PlanStep::DeleteCommandMessage => Some(PlanStep::React {
                emoji: "ok".to_owned(),
            }),
            PlanStep::React { .. } => Some(PlanStep::Wait { secs: 5 }),
            PlanStep::Wait { .. } => None,
        },
    )
}

fn all_sample_behaviors() -> Vec<Behavior> {
    collect_chain(
        Behavior::Ban {
            default_reason: "Rule violation".to_owned(),
            delete_days: 1,
        },
        |behavior| match behavior {
            Behavior::Ban { .. } => Some(Behavior::Softban {
                default_reason: "Cleanup".to_owned(),
            }),
            Behavior::Softban { .. } => Some(Behavior::Unban {
                default_reason: "Appeal accepted".to_owned(),
            }),
            Behavior::Unban { .. } => Some(Behavior::Kick {
                default_reason: "Removed".to_owned(),
            }),
            Behavior::Kick { .. } => Some(Behavior::Timeout {
                default_minutes: 10,
            }),
            Behavior::Timeout { .. } => Some(Behavior::Warn {
                default_reason: "Please follow rules".to_owned(),
            }),
            Behavior::Warn { .. } => Some(Behavior::Warns),
            Behavior::Warns => Some(Behavior::WarnClear),
            Behavior::WarnClear => Some(Behavior::UserInfo),
            Behavior::UserInfo => Some(Behavior::Banlist),
            Behavior::Banlist => Some(Behavior::Voice),
            Behavior::Voice => Some(Behavior::Purge { default_count: 10 }),
            Behavior::Purge { .. } => Some(Behavior::Say),
            Behavior::Say => Some(Behavior::Slowmode { default_seconds: 5 }),
            Behavior::Slowmode { .. } => Some(Behavior::Setname),
            Behavior::Setname => Some(Behavior::SetPrefix),
            Behavior::SetPrefix => Some(Behavior::Help),
            Behavior::Help => Some(Behavior::About),
            Behavior::About => Some(Behavior::Stats),
            Behavior::Stats => Some(Behavior::Testregex),
            Behavior::Testregex => Some(Behavior::Rule {
                action: "list".to_owned(),
            }),
            Behavior::Rule { .. } => Some(Behavior::Template {
                action: "list".to_owned(),
            }),
            Behavior::Template { .. } => Some(Behavior::Logchannel {
                action: "list".to_owned(),
            }),
            Behavior::Logchannel { .. } => Some(Behavior::Plan {
                steps: vec![PlanStep::Reply {
                    template: "Done".to_owned(),
                }],
            }),
            Behavior::Plan { .. } => None,
        },
    )
}

fn all_platform_members_responses(now_ms: i64) -> Vec<PlatformMembersResponse> {
    let sample_complete_counted = PlatformMembersCounted {
        servers: 1,
        current: 120,
        banned: 3,
        known: 125,
        guilds_counted: 1,
        guilds_unavailable: 0,
        guilds_incomplete: 0,
        by_guild: BTreeMap::from([(
            "9007199254740993".to_owned(),
            PlatformGuildMembers {
                current: 120,
                coverage: DirectoryCoverage::Complete,
                reconciliation_reason: None,
                gap_at: None,
                status_reason: None,
                next_attempt_at: None,
            },
        )]),
        snapshot_guild_ids: None,
    };
    let sample_partial_counted = PlatformMembersCounted {
        servers: 2,
        current: 120,
        banned: 3,
        known: 125,
        guilds_counted: 1,
        guilds_unavailable: 1,
        guilds_incomplete: 1,
        by_guild: BTreeMap::from([(
            "9007199254740993".to_owned(),
            PlatformGuildMembers {
                current: 120,
                coverage: DirectoryCoverage::Uncertain,
                reconciliation_reason: Some("bot restarted".to_owned()),
                gap_at: Some(now_ms - 600_000),
                status_reason: Some("awaiting scheduled reconciliation".to_owned()),
                next_attempt_at: Some(now_ms + 600_000),
            },
        )]),
        snapshot_guild_ids: Some(vec!["9007199254740993".to_owned()]),
    };
    collect_chain(
        PlatformMembersResponse::Unavailable {
            servers: Some(2),
            guilds_unavailable: Some(2),
            snapshot_guild_ids: Some(vec!["9007199254740993".to_owned()]),
        },
        move |resp| match resp {
            PlatformMembersResponse::Unavailable { .. } => Some(PlatformMembersResponse::Complete(
                sample_complete_counted.clone(),
            )),
            PlatformMembersResponse::Complete(_) => Some(PlatformMembersResponse::Partial(
                sample_partial_counted.clone(),
            )),
            PlatformMembersResponse::Partial(_) => None,
        },
    )
}

fn all_backup_restore_preview_responses(
    sample_preview: &BackupPreview,
) -> Vec<BackupRestorePreviewResponse> {
    let plain_preview = BackupPreview {
        encrypted: false,
        ..sample_preview.clone()
    };
    collect_chain(
        BackupRestorePreviewResponse::Encrypted {
            preview_id: "prev_enc_01".to_owned(),
            encrypted: true,
            needs_password: true,
            archive_sha256: sample_preview.archive_sha256.clone(),
            archive_bytes: sample_preview.archive_bytes,
        },
        move |resp| match resp {
            BackupRestorePreviewResponse::Encrypted { .. } => {
                Some(BackupRestorePreviewResponse::Plain {
                    preview_id: "prev_plain_01".to_owned(),
                    encrypted: false,
                    needs_password: false,
                    preview: Box::new(plain_preview.clone()),
                })
            }
            BackupRestorePreviewResponse::Plain { .. } => None,
        },
    )
}

fn all_case_reason_corrections() -> Vec<CaseReasonCorrection> {
    collect_chain(CaseReasonCorrection::Clear, |correction| match correction {
        CaseReasonCorrection::Clear => Some(CaseReasonCorrection::Set(
            "Updated moderation reason".to_owned(),
        )),
        CaseReasonCorrection::Set(_) => None,
    })
}

fn all_case_history_bodies() -> Vec<CaseHistoryBody> {
    collect_chain(
        CaseHistoryBody::Note {
            text: "Reviewed evidence with moderation team.".to_owned(),
        },
        |body| match body {
            CaseHistoryBody::Note { .. } => Some(CaseHistoryBody::Correction {
                outcome: Some(CaseOutcome::Succeeded),
                reason: Some(CaseReasonCorrection::Set("Confirmed spam wave".to_owned())),
                explanation: "Clarified reason after review".to_owned(),
            }),
            CaseHistoryBody::Correction { .. } => Some(CaseHistoryBody::Policy {
                rule_id: "mention_spam".to_owned(),
                revision: "rev_01".to_owned(),
                description: "Limits mass mentions".to_owned(),
            }),
            CaseHistoryBody::Policy { .. } => Some(CaseHistoryBody::Removed {}),
            CaseHistoryBody::Removed {} => None,
        },
    )
}

fn all_owner_create_responses(active_request: &DeletionRequest) -> Vec<OwnerCreateResponse> {
    let ok_outcome = OwnerGuildOutcome::Ok {
        guild_id: "123456789012345678".to_owned(),
        ok: Box::new(active_request.clone()),
    };
    let err_with_code = OwnerGuildOutcome::Err {
        guild_id: "234567890123456789".to_owned(),
        error: "An active deletion request already exists for this account.".to_owned(),
        code: Some("deletion_request_active"),
        request_id: Some("0123456789abcdef0123456789abcdef".to_owned()),
    };
    let err_plain = OwnerGuildOutcome::Err {
        guild_id: "345678901234567890".to_owned(),
        error: "guild database unavailable".to_owned(),
        code: None,
        request_id: None,
    };
    let request_id = active_request.request_id.as_str().to_owned();
    collect_chain(
        OwnerCreateResponse::Created {
            request_id: request_id.clone(),
            guilds: vec![ok_outcome.clone(), err_with_code.clone(), err_plain.clone()],
        },
        move |resp| match resp {
            OwnerCreateResponse::Created { .. } => Some(OwnerCreateResponse::Unreadable {
                error: "Some guild databases could not be inspected.".to_owned(),
                code: "deletion_owner_stores_unreadable",
                request_id: request_id.clone(),
                written: false,
                existing_guilds: vec!["123456789012345678".to_owned()],
                guilds: vec![err_plain.clone()],
            }),
            OwnerCreateResponse::Unreadable { .. } => None,
        },
    )
}

fn all_nickname_reconcile_states() -> Vec<NicknameReconcileState> {
    collect_chain(NicknameReconcileState::Pending, |state| match state {
        NicknameReconcileState::Pending => Some(NicknameReconcileState::Dormant),
        NicknameReconcileState::Dormant => Some(NicknameReconcileState::Terminal),
        NicknameReconcileState::Terminal => Some(NicknameReconcileState::Unrecognized(
            "future_state".to_owned(),
        )),
        NicknameReconcileState::Unrecognized(_) => None,
    })
}

fn all_add_badword_responses(sample_badword: &BadwordView) -> Vec<AddBadwordResponse> {
    let single_badword = sample_badword.clone();
    collect_chain(
        AddBadwordResponse::Single {
            ok: true,
            id: single_badword.id,
            config_patch: BadwordAddConfigPatch {
                kind: "badword",
                operation: "add",
                value: single_badword,
            },
        },
        |resp| match resp {
            AddBadwordResponse::Single { .. } => Some(AddBadwordResponse::Many {
                ok: true,
                config_patch: BadwordAddManyConfigPatch {
                    kind: "badword",
                    operation: "add_many",
                    ids: vec![42, 43],
                },
            }),
            AddBadwordResponse::Many { .. } => None,
        },
    )
}

fn all_events_responses(
    sample_event: &EventRow,
    names: &BTreeMap<String, DirectoryNameEntry>,
) -> Vec<EventsResponse> {
    let event = sample_event.clone();
    let names = names.clone();
    collect_chain(
        EventsResponse::Legacy(vec![event.clone()]),
        move |resp| match resp {
            EventsResponse::Legacy(_) => Some(EventsResponse::Paged {
                events: vec![event.clone()],
                names: names.clone(),
                next_cursor: Some("cursor_events_02".to_owned()),
            }),
            EventsResponse::Paged { .. } => None,
        },
    )
}

async fn save_error_wire(error: save::SaveError) -> Value {
    let response = ApiError(error.into()).into_response();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024)
        .await
        .expect("read ApiError response body");
    let body: Value = serde_json::from_slice(&bytes).expect("parse ApiError JSON");
    json!({
        "status": status,
        "body": body,
    })
}

async fn build_live_contract_fixtures() -> Value {
    let complete_request = DeletionRequest {
        request_id: DeletionRequestId::try_from("0123456789abcdef0123456789abcdef".to_owned())
            .expect("valid request id"),
        origin: DeletionOrigin::Guild,
        state: DeletionState::Complete,
        subject_id: None,
        created_by: 9007199254740993,
        created_at_ms: 1_740_000_000_000,
        verified_by: Some(9007199254740993),
        verified_at_ms: Some(1_740_000_060_000),
        verification: Some(VerificationMethod::DiscordDm),
        confirmed_by: Some(9007199254740993),
        confirmed_at_ms: Some(1_740_000_120_000),
        attempts: 1,
        attention: None,
        result: ErasureCounts {
            directory_entries: 1,
            message_snapshots: 2,
            cases_redacted: 3,
            history_entries: 4,
            evidence_items: 5,
            audit_records: 6,
            core_records: 7,
            retained_active_bans: 1,
        },
        updated_at_ms: 1_740_000_180_000,
        completed_at_ms: Some(1_740_000_180_000),
        expires_at_ms: Some(1_747_776_180_000),
    };

    let active_request = DeletionRequest {
        request_id: DeletionRequestId::try_from("fedcba9876543210fedcba9876543210".to_owned())
            .expect("valid request id"),
        origin: DeletionOrigin::Operator,
        state: DeletionState::Attention,
        subject_id: Some(123456789012345678),
        created_by: 9007199254740993,
        created_at_ms: 1_740_000_000_000,
        verified_by: Some(9007199254740993),
        verified_at_ms: Some(1_740_000_060_000),
        verification: Some(VerificationMethod::SignedInTicket),
        confirmed_by: Some(9007199254740993),
        confirmed_at_ms: Some(1_740_000_120_000),
        attempts: 2,
        attention: Some("moderation_in_progress".to_owned()),
        result: ErasureCounts::default(),
        updated_at_ms: 1_740_000_240_000,
        completed_at_ms: None,
        expires_at_ms: None,
    };

    let sample_preview = ErasurePreview {
        directory_entries: 1,
        message_snapshots: 2,
        cases_about: 3,
        cases_mentioning: 4,
        history_entries: 5,
        evidence_items: 6,
        audit_records: 7,
        moderation_in_progress: true,
    };

    let sample_action_payloads = all_sample_actions();
    let sample_action: BotAction = serde_json::from_value(json!({
        "id": "act_01",
        "guild_id": "123456789012345678",
        "actor_id": "9007199254740993",
        "action": sample_action_payloads[0],
        "state": "running",
        "outcome": null,
        "enrollment_id": "enr_01",
        "joined_at_ns": "1740000000000000000",
        "created_at": 1_740_000_000,
        "expires_at": 1_740_000_600,
    }))
    .expect("valid BotAction wire fixture");

    let mut save_errors = serde_json::Map::new();
    for (key, err) in all_save_errors() {
        save_errors.insert(key.to_owned(), save_error_wire(err).await);
    }

    let now_ms = 1_740_000_010_000_i64;
    let available_status = ProcessStatus {
        sampled_at_ms: Some(now_ms - 4_000),
        interval_ms: 5_000,
        info: ProcessInfo {
            version: "0.2.5".to_owned(),
            commit: Some("abcdef1".to_owned()),
            started_at_ms: now_ms - 600_000,
            pod: Some("api-1".to_owned()),
            region: Some("us-east".to_owned()),
            ready: true,
            cpu_limit: Some(CpuLimit::Millicores(1_500)),
            schedulable_cpus: Some(2),
        },
        cpu_tenths: Some(300),
        memory: Some(MemoryUse {
            program_bytes: 134_217_728,
            limit: MemoryLimit::Bytes(536_870_912),
            source: MemorySource::CgroupStat,
        }),
        cgroup_scopes: CgroupScopes::default(),
        disk: vec![DiskUse {
            kind: "tmp".to_owned(),
            path: Some("/tmp".to_owned()),
            bytes: Some(4_096),
            limit_bytes: Some(1_073_741_824),
            complete: true,
            reason: None,
        }],
        gauges: BTreeMap::from([("active_sessions".to_owned(), 3)]),
    };

    let stale_status = ProcessStatus {
        sampled_at_ms: Some(now_ms - 60_000),
        interval_ms: 5_000,
        info: ProcessInfo {
            version: "0.2.5".to_owned(),
            commit: None,
            started_at_ms: now_ms - 600_000,
            pod: None,
            region: None,
            ready: true,
            cpu_limit: Some(CpuLimit::Unlimited),
            schedulable_cpus: Some(4),
        },
        cpu_tenths: Some(125),
        memory: Some(MemoryUse {
            program_bytes: 67_108_864,
            limit: MemoryLimit::Unlimited,
            source: MemorySource::CgroupUsage,
        }),
        cgroup_scopes: CgroupScopes::default(),
        disk: Vec::new(),
        gauges: BTreeMap::new(),
    };

    let sample_case_sources = all_sample_case_sources();
    let sample_case_summary = CaseSummary {
        action: CaseAction::Ban,
        outcome: CaseOutcome::Succeeded,
        subject_id: 234567890123456789,
        actor_id: Some(9007199254740993),
        source_kind: CaseSourceKind::Application,
        occurred_at_ms: 1_740_000_000_000,
        subject_redacted: false,
        actor_redacted: false,
    };
    let sample_redacted_summary = CaseSummary {
        action: CaseAction::Warning,
        outcome: CaseOutcome::Uncertain,
        subject_id: 0,
        actor_id: None,
        source_kind: CaseSourceKind::GatewayObservation,
        occurred_at_ms: 1_740_000_060_000,
        subject_redacted: true,
        actor_redacted: true,
    };
    let sample_case = CaseData {
        ban_attempt_tag: Some(
            BanAttemptTag::try_from("0123456789abcdef0123".to_owned()).expect("valid ban tag"),
        ),
        source: sample_case_sources[0].clone(),
        action: CaseAction::Ban,
        outcome: CaseOutcome::Succeeded,
        subject_id: 234567890123456789,
        actor_id: None,
        occurred_at_ms: 1_740_000_000_000,
        reason: Some("[automod:spam] repeated invite flood".to_owned()),
        evidence: CaseEvidence::Text(vec![TextEvidence {
            channel_id: 345678901234567890,
            message_id: 456789012345678901,
            author_id: 234567890123456789,
            occurred_at_ms: 1_739_999_995_000,
            text: "join discord.gg/example".to_owned(),
        }]),
        redacted: CaseRedaction::default(),
    };
    let sample_redacted_case = CaseData {
        ban_attempt_tag: None,
        source: sample_case_sources[2].clone(),
        action: CaseAction::Delete,
        outcome: CaseOutcome::Failed,
        subject_id: 0,
        actor_id: None,
        occurred_at_ms: 1_740_000_120_000,
        reason: None,
        evidence: CaseEvidence::Unavailable,
        redacted: CaseRedaction {
            subject: true,
            actor: true,
            reason: true,
            evidence: true,
            mentions: true,
        },
    };

    let sample_guild_usage = DatabaseUsage {
        sampled_at: 1_740_000_005,
        allocated_bytes: 120_000_000,
        page_count: 30_000,
        page_size: 4_000,
        freelist_count: 500,
        reusable_bytes: 2_000_000,
        snapshot_count: Some(42),
        snapshot_logical_bytes: Some(1_500_000),
        snapshot_health: Some(SnapshotHealth {
            epoch: 3,
            state: "capturing".to_owned(),
            reason: None,
            capacity_paused: false,
            last_observed_at_ms: Some(now_ms - 10_000),
            last_cleanup_at_ms: Some(now_ms - 60_000),
            lost_count: 1,
            expired_count: 2,
            evicted_count: 3,
            counters_reset_at_ms: Some(now_ms - 3_600_000),
            estimated_snapshot_bytes: 2_500_000,
            updated_at_ms: Some(now_ms - 15_000),
        }),
        oldest_snapshot_at_ms: Some(now_ms - 7_200_000),
        breakdown_quality: BreakdownQuality::Measured,
        breakdown_error_code: None,
        category_sampled_at: Some(1_740_000_000),
        categories: UsageCategories {
            snapshot_data_bytes: Some(40_000_000),
            moderation_evidence_data_bytes: Some(30_000_000),
            configuration_data_bytes: Some(10_000_000),
            operational_data_bytes: Some(15_000_000),
            index_bytes: Some(20_000_000),
            reusable_bytes: 2_000_000,
            system_unattributed_bytes: Some(3_000_000),
        },
    };
    let sample_measured_guild = usage::measured_at(
        usage::UsageTarget {
            id: "guild_01".to_owned(),
            kind: usage::DatabaseKind::Guild,
            policy: Some(usage::policy(StorePolicy::Dedicated {
                guild_id: 9007199254740993,
            })),
        },
        Some(sample_guild_usage),
        false,
        None,
        Some(CapacityRuntimeStatus {
            growth_paused: false,
            startup_deferred: false,
            reason: None,
        }),
        now_ms,
    );
    let sample_unavailable_core = usage::measured_at(
        usage::UsageTarget {
            id: "core".to_owned(),
            kind: usage::DatabaseKind::Core,
            policy: None,
        },
        None,
        false,
        Some("timeout"),
        Some(CapacityRuntimeStatus {
            growth_paused: false,
            startup_deferred: false,
            reason: None,
        }),
        now_ms,
    );

    let mut overview_databases = vec![
        sample_unavailable_core.clone(),
        sample_measured_guild.clone(),
    ];
    usage::merge_overview_samples(&mut overview_databases, &[]);

    let sample_platform_analytics = PlatformAnalytics {
        window_days: 30,
        series: vec![AnalyticsPoint {
            day: "2026-02-20".to_owned(),
            warns: 4,
            bans: 2,
            automod: 5,
            mod_actions: 3,
            timeouts: 1,
            joins: 12,
            leaves: 3,
        }],
        previous: PreviousTotals {
            warns: 2,
            bans: 1,
            automod: 3,
            mod_actions: 2,
            timeouts: 0,
            joins: Some(8),
            leaves: Some(2),
        },
        servers: 1,
        guilds: vec![
            GuildActivityTotals {
                guild_id: 9007199254740993,
                active: true,
                name: Some("Alpha".to_owned()),
                icon_hash: Some("a_1234567890abcdef".to_owned()),
                warns: 4,
                bans: 2,
                automod: 5,
                mod_actions: 3,
                timeouts: 1,
                joins: 12,
                leaves: 3,
                previous: PreviousTotals {
                    warns: 2,
                    bans: 1,
                    automod: 3,
                    mod_actions: 2,
                    timeouts: 0,
                    joins: Some(8),
                    leaves: Some(2),
                },
            },
            GuildActivityTotals {
                guild_id: 123456789012345678,
                active: false,
                name: None,
                icon_hash: None,
                warns: 0,
                bans: 0,
                automod: 0,
                mod_actions: 0,
                timeouts: 0,
                joins: 0,
                leaves: 0,
                previous: PreviousTotals {
                    warns: 0,
                    bans: 0,
                    automod: 0,
                    mod_actions: 0,
                    timeouts: 0,
                    joins: None,
                    leaves: None,
                },
            },
        ],
    };

    let sample_plan_steps = all_sample_plan_steps();
    let sample_behaviors = all_sample_behaviors();
    let sample_rule = RuleDef {
        name: "Mention spam".to_owned(),
        description: "Limits mass mentions".to_owned(),
        enabled: true,
        dry_run: false,
        params: json!({
            "max_mentions_in_window": 5,
            "window_secs": 10,
        }),
        actions: vec![
            ActionDef {
                at: 1,
                action: "warn".to_owned(),
                duration_minutes: 0,
                delete_days: 0,
                purge_last_hour: false,
                reason: "Too many mentions".to_owned(),
            },
            ActionDef {
                at: 3,
                action: "timeout".to_owned(),
                duration_minutes: 10,
                delete_days: 0,
                purge_last_hour: false,
                reason: "Repeated mention spam".to_owned(),
            },
        ],
        whitelist_roles: vec![9007199254740993],
        whitelist_channels: vec![123456789012345678],
        whitelist_users: vec![234567890123456789],
        skip_moderators: true,
        include_channels: vec![345678901234567890],
        log_automod: true,
        open_case: true,
    };
    let sample_builtin_command = CommandDef {
        name: "ban".to_owned(),
        aliases: vec!["b".to_owned()],
        category: "moderation".to_owned(),
        description: "Ban a user".to_owned(),
        usage: "!ban <user> [reason]".to_owned(),
        enabled: true,
        permission: "mod".to_owned(),
        roles: vec![123456789012345678],
        grant_roles: vec![9007199254740993],
        channels: vec![345678901234567890],
        cooldown_secs: 5,
        behavior: Behavior::Ban {
            default_reason: "Rule violation".to_owned(),
            delete_days: 1,
        },
        response: "Banned {target}".to_owned(),
        log_event: "member_ban".to_owned(),
        builtin_override: true,
    };
    let sample_plan_command = CommandDef {
        name: "welcome".to_owned(),
        aliases: Vec::new(),
        category: "custom".to_owned(),
        description: "Runs an action plan".to_owned(),
        usage: "!welcome <user>".to_owned(),
        enabled: true,
        permission: "everyone".to_owned(),
        roles: Vec::new(),
        grant_roles: Vec::new(),
        channels: Vec::new(),
        cooldown_secs: 0,
        behavior: Behavior::Plan {
            steps: sample_plan_steps.clone(),
        },
        response: String::new(),
        log_event: "plan_executed".to_owned(),
        builtin_override: false,
    };
    let sample_settings_override = GuildSettingsOverride {
        prefix: Some("?".to_owned()),
        bot_name: Some("Sentinel".to_owned()),
        retention_days: Some(14),
    };

    let sample_now_secs = 1_740_000_010_i64;
    let sample_release = ComponentRelease {
        component: "api".to_owned(),
        channel: "stable".to_owned(),
        release_id: "v1.4.2".to_owned(),
        source_sha: "1111111111111111111111111111111111111111".to_owned(),
        published_at: "2026-02-20T00:00:00Z".to_owned(),
        image: "ghcr.io/jatmn/jmodguard-api".to_owned(),
        digest: format!("sha256:{}", "a".repeat(64)),
        min_schema: 15,
        max_schema: 20,
        result_schema: 20,
        min_api: 1,
        max_api: 2,
        launcher_protocol: 1,
        launcher: Some(LauncherCompatibility {
            revision: 51,
            min_revision: 45,
        }),
        base_abi: "debian-bookworm-amd64".to_owned(),
        upgrade: Some(UpgradeCompatibility {
            control_protocol: UPDATE_CONTROL_PROTOCOL,
            min_core: 15,
            min_guild: 1,
            guild_schema: 10,
        }),
    };
    sample_release
        .validate()
        .expect("sample ComponentRelease must satisfy Rust validator");

    let sample_observation = ComponentObservation {
        source_sha: "2222222222222222222222222222222222222222".to_owned(),
        executable_sha256: "b".repeat(64),
        admin_sha256: Some("c".repeat(64)),
        base_image_sha: "3333333333333333333333333333333333333333".to_owned(),
        started_at: sample_now_secs - 3_600,
        min_schema: 15,
        max_schema: 20,
        api_capability: 2,
        self_update_enabled: true,
        base_abi: "debian-bookworm-amd64".to_owned(),
        guild_schema: Some(10),
        update_protocol: UPDATE_CONTROL_PROTOCOL,
        launcher_revision: 48,
        baked_launcher_revision: 48,
    };
    let sample_component_update = ComponentUpdate {
        component: "api".to_owned(),
        channel: "stable".to_owned(),
        cadence: "weekly".to_owned(),
        candidate: Some(sample_release.clone()),
        checked_at: Some(sample_now_secs - 120),
        check_error: None,
        desired: Some(sample_release.clone()),
        desired_launcher: None,
        installed: None,
        installed_launcher: None,
        launcher_sha256: Some("d".repeat(64)),
        launcher_installed_at: Some(sample_now_secs - 7_200),
        previous: None,
        observed: Some(sample_observation.clone()),
        observed_at: Some(sample_now_secs - 30),
        installed_at: None,
        state: "queued".to_owned(),
        last_error: None,
    };
    let launcher_row_with_rev = |rev: u32, with_candidate: bool| ComponentUpdate {
        candidate: with_candidate.then(|| sample_release.clone()),
        observed: Some(ComponentObservation {
            launcher_revision: rev,
            ..sample_observation.clone()
        }),
        ..sample_component_update.clone()
    };
    let sample_launcher_statuses = vec![
        jmodguard_updater::launcher_status(&launcher_row_with_rev(51, false), sample_now_secs),
        jmodguard_updater::launcher_status(&launcher_row_with_rev(18, true), sample_now_secs),
        jmodguard_updater::launcher_status(&launcher_row_with_rev(40, true), sample_now_secs),
        jmodguard_updater::launcher_status(&launcher_row_with_rev(48, true), sample_now_secs),
        jmodguard_updater::launcher_status(&launcher_row_with_rev(51, true), sample_now_secs),
    ];
    let sample_boot_mismatch = BootMismatchRecord {
        component: "api".to_owned(),
        running: "4444444444444444444444444444444444444444".to_owned(),
        expected: BootMismatchExpected {
            release_id: "v1.4.2".to_owned(),
            source_sha: "1111111111111111111111111111111111111111".to_owned(),
        },
        reason: "boot repair could not verify release signature".to_owned(),
    };
    let sample_service_upgrade = ServiceUpgrade {
        id: "upg_01".to_owned(),
        phase: UpgradePhase::StartingBot,
        bot: UpgradeService {
            release: ComponentRelease {
                component: "bot".to_owned(),
                image: "ghcr.io/jatmn/jmodguard-bot".to_owned(),
                ..sample_release.clone()
            },
            instance: "bot-1".to_owned(),
            prepared: UpgradeProof::Confirmed,
            stopped: UpgradeProof::Confirmed,
            ready: UpgradeProof::Missing,
        },
        api: UpgradeService {
            release: sample_release.clone(),
            instance: "api-1".to_owned(),
            prepared: UpgradeProof::Confirmed,
            stopped: UpgradeProof::Confirmed,
            ready: UpgradeProof::Missing,
        },
        from_core: 19,
        from_guild: 9,
        irreversible: true,
        error: None,
    };
    let upgrade_phases = all_upgrade_phases();
    let active_upgrade_phases: Vec<UpgradePhase> = upgrade_phases
        .iter()
        .copied()
        .filter(|phase| phase.active())
        .collect();

    let sample_backup_artifact = BackupArtifactRecord {
        id: "art_01".to_owned(),
        kind: "export".to_owned(),
        filename: "jmodguard-backup-2026-02-20.jmgbak".to_owned(),
        created_at: "2026-02-20T00:00:00Z".to_owned(),
        created_at_unix: sample_now_secs - 300,
        archive_bytes: 524_288,
        archive_sha256: "e".repeat(64),
        encrypted: true,
        core_schema_version: 20,
        guild_schema_versions: BTreeMap::from([("guild_01".to_owned(), 10)]),
        evidence_included: true,
        evidence_objects: 12,
    };
    let sample_backup_job = BackupJobSnapshot {
        id: "job_01".to_owned(),
        kind: "export".to_owned(),
        state: "succeeded".to_owned(),
        phase: "complete".to_owned(),
        message: "Backup export completed.".to_owned(),
        started_at: sample_now_secs - 320,
        finished_at: Some(sample_now_secs - 300),
        error: None,
        artifact: Some(sample_backup_artifact.clone()),
        pre_restore_artifact: None,
    };
    let sample_backup_audit = BackupAuditEntry {
        id: 7,
        created_at: sample_now_secs - 300,
        actor_user_id: 9_007_199_254_740_993,
        action: BackupAuditAction::ExportCreated,
        core_schema_version: Some(20),
        guild_schema_versions: BTreeMap::from([("guild_01".to_owned(), 10)]),
        archive_checksum: Some("e".repeat(64)),
        outcome: BackupAuditOutcome::Success,
        detail: Some("encrypted export".to_owned()),
    };
    let sample_backup_preview = BackupPreview {
        archive_sha256: "e".repeat(64),
        content_sha256: "f".repeat(64),
        archive_bytes: 524_288,
        encrypted: true,
        product: "jModGuard".to_owned(),
        release_version: "1.4.2".to_owned(),
        created_at: "2026-02-20T00:00:00Z".to_owned(),
        created_at_unix: sample_now_secs - 300,
        compatible: true,
        refusal_reason: None,
        confirmation_phrase: confirmation_phrase_for_checksum(&"e".repeat(64)),
        core: PreviewDbSummary {
            archive_family: "core".to_owned(),
            archive_version: 19,
            live_version: 20,
            will_migrate: true,
            tables: 18,
            indexes: 24,
            triggers: 0,
            views: 0,
            archive_rows: 1_200,
            live_rows: 1_250,
            part_sha256: "1".repeat(64),
        },
        guild_stores: vec![PreviewStoreSummary {
            store_id: "guild_01".to_owned(),
            policy: StorePolicyWire::Dedicated {
                guild_id: 9_007_199_254_740_993,
            },
            archive_family: "guild".to_owned(),
            archive_version: 10,
            live_version: Some(10),
            will_migrate: false,
            matched_live_store: true,
            tables: 12,
            indexes: 16,
            triggers: 0,
            views: 0,
            archive_rows: 4_500,
            live_rows: Some(4_600),
            part_sha256: "2".repeat(64),
        }],
        evidence: PreviewEvidenceSummary {
            included: true,
            object_count: 12,
            total_bytes: 65_536,
            live_backend: "bunny".to_owned(),
            part_sha256: "3".repeat(64),
        },
        warnings: vec!["Core database will migrate from v19 to v20.".to_owned()],
    };
    let sample_updates_snapshot = UpdatesSnapshot {
        components: vec![sample_component_update.clone()],
        boot_mismatches: BTreeMap::from([("api".to_owned(), sample_boot_mismatch.clone())]),
        webui_purge_pending: None,
        alert_channel: Some("123456789012345678".to_owned()),
        coordinated_upgrade_path: "/api/service-upgrade/recovery",
        service_upgrade: Some(sample_service_upgrade.clone()),
        compatibility: BTreeMap::from([
            (
                "api".to_owned(),
                CompatibilityCheck {
                    installable: true,
                    reason: None,
                },
            ),
            (
                "bot".to_owned(),
                CompatibilityCheck {
                    installable: false,
                    reason: Some("schema migration required".to_owned()),
                },
            ),
        ]),
        launchers: BTreeMap::from([("api".to_owned(), sample_launcher_statuses[3].clone())]),
        unattended_enabled: true,
        apply_enabled: true,
        webui_storage_configured: true,
        base_image_sha: "3333333333333333333333333333333333333333".to_owned(),
    };
    let sample_backups_overview = BackupsOverview {
        deployment: BackupDeploymentInfo {
            core_schema_family: "core",
            core_schema_version: 20,
            guild_schema_family: "guild",
            guild_schema_version: 10,
            remote_database: false,
            evidence_backend: "bunny",
            evidence_enabled: true,
            configured_stores: vec![
                BackupConfiguredStore {
                    store_id: "shared".to_owned(),
                    policy: StorePolicyWire::Shared,
                    schema_version: 10,
                },
                BackupConfiguredStore {
                    store_id: "guild_01".to_owned(),
                    policy: StorePolicyWire::Dedicated {
                        guild_id: 9_007_199_254_740_993,
                    },
                    schema_version: 10,
                },
            ],
            size_cap_bytes: 4_294_967_296,
            maintenance_active: false,
        },
        active_job: None,
        jobs: vec![sample_backup_job.clone()],
        artifacts: vec![sample_backup_artifact.clone()],
        audit: vec![sample_backup_audit.clone()],
    };

    let sample_member_profile = MemberProfile {
        user_id: "123456789012345678".to_owned(),
        display_name: "Alice".to_owned(),
        username: Some("alice".to_owned()),
        global_name: Some("Alice".to_owned()),
        nickname: Some("Mod Alice".to_owned()),
        is_current: true,
        is_banned: false,
        ever_banned: true,
        current_ban_reason: None,
        joined_at_ms: Some(1_739_000_000_000),
        departed_at_ms: None,
        observed_at_ms: now_ms,
        revision: 4,
    };
    let sample_directory_totals = DirectoryTotals {
        current: 120,
        banned: 3,
        known: 125,
        coverage: DirectoryCoverage::Uncertain,
        reconciliation_reason: Some("bot restarted".to_owned()),
        gap_at: Some(1_739_999_400_000),
        status_reason: Some("awaiting scheduled reconciliation".to_owned()),
        next_attempt_at: Some(1_740_000_600_000),
    };
    let sample_clean_directory_totals = DirectoryTotals {
        current: 120,
        banned: 3,
        known: 125,
        coverage: DirectoryCoverage::Complete,
        reconciliation_reason: None,
        gap_at: None,
        status_reason: None,
        next_attempt_at: None,
    };
    let sample_member_history_page = MemberHistoryPage {
        entries: vec![MemberHistoryEntry {
            kind: "ban".to_owned(),
            occurred_at_ms: Some(1_739_900_000_000),
            observed_at_ms: Some(1_739_900_001_000),
            stay_id: Some("stay_01".to_owned()),
            observation_id: Some("obs_01".to_owned()),
            case_id: Some("case_01".to_owned()),
            joined_at_ms: Some(1_739_000_000_000),
            departed_at_ms: Some(1_739_900_000_000),
            moderator_id: Some("9007199254740993".to_owned()),
            reason: Some("Repeated spam".to_owned()),
            outcome: Some("succeeded".to_owned()),
            source_kind: Some("application".to_owned()),
        }],
        next_cursor: Some("cursor_hist_1".to_owned()),
    };
    let sample_member_sync_status = MemberSyncStatus {
        coverage: DirectoryCoverage::Importing,
        automatic_reconcile_at: None,
        initial_completed_at: None,
        reconciliation_needed: false,
        reconciliation_reason: None,
        gap_at: None,
        gap_auto_clear: false,
        audit_recovery_pending: false,
        audit_recovery_status: None,
        audit_recovery_reason: None,
        audit_recovery_phase: None,
        audit_recovery_processed: 0,
        audit_recovery_next_attempt_at: None,
        audit_recovery_last_progress_at: None,
        run_id: Some("run_01".to_owned()),
        run_kind: Some("initial".to_owned()),
        phase: Some("members".to_owned()),
        status: "running".to_owned(),
        status_reason: None,
        progress_revision: 5,
        processed: 60,
        member_processed: Some(60),
        ban_processed: Some(0),
        verify_processed: None,
        audit_processed: Some(0),
        local_history_complete: false,
        inserted: 58,
        updated: 2,
        unchanged: 0,
        total_estimate: Some(120),
        total_is_estimated: false,
        percent: Some(50.0),
        started_at: Some(1_739_999_950_000),
        last_progress_at: Some(1_740_000_005_000),
        as_of: now_ms,
        next_attempt_at: None,
        phase_remaining_seconds: Some(30),
        phase_finish_at: Some(1_740_000_040_000),
        overall_remaining_seconds: Some(60),
        overall_finish_at: Some(1_740_000_070_000),
        estimate_reason: None,
        last_success_at: None,
        last_success_processed: None,
        last_success_inserted: None,
        last_success_updated: None,
        last_success_unchanged: None,
        unseen_candidate_count: 0,
    };

    let sample_ban_row = BanRow {
        id: 42,
        guild_id: 9_007_199_254_740_993,
        user_id: 123_456_789_012_345_678,
        user_name: Some("spammer".to_owned()),
        user_display_name: Some("Spammer".to_owned()),
        moderator_id: Some(234_567_890_123_456_789),
        moderator_name: Some("Moderator".to_owned()),
        reason: Some("Spam links".to_owned()),
        created_at: "2026-02-20T00:00:00Z".to_owned(),
        active: true,
        edited_reason: Some("Phishing links in #general".to_owned()),
        reason_edited_by: Some(345_678_901_234_567_890),
        reason_edited_at: Some("2026-02-20T00:05:00Z".to_owned()),
    };
    let sample_ban_moderator = BanListModerator {
        id: 234_567_890_123_456_789,
        name: Some("Moderator".to_owned()),
    };
    let sample_ban_reason_edit = BanReasonEdit {
        changed: true,
        reason: "Phishing links in #general".to_owned(),
    };

    let sample_audit_event = EventRow {
        id: 101,
        guild_id: 9_007_199_254_740_993,
        event_type: BAN_REASON_EDIT_EVENT.to_owned(),
        user_id: Some(123_456_789_012_345_678),
        actor_id: Some(234_567_890_123_456_789),
        data: Some(
            json!({
                "ban_id": 42,
                "previous_reason": "Spam links",
                "reason": "Phishing links in #general",
            })
            .to_string(),
        ),
        created_at: "2026-02-20T00:05:00Z".to_owned(),
    };

    let day_2026_02_19 = NaiveDate::from_ymd_opt(2026, 2, 19).expect("valid date");
    let sampled_at = DateTime::<Utc>::from_timestamp(sample_now_secs - 600, 0).expect("valid ts");
    let sample_bunny_cdn_usage = BunnyCdnUsage {
        bandwidth_bytes: 1_048_576,
        requests: 4_200,
        cache_hit_rate: 94.5,
        origin_bytes: 65_536,
        origin_response_ms: 48,
        errors: [Some(12.0), Some(3.0), None],
        top_countries: vec![("US".to_owned(), 700_000), ("DE".to_owned(), 348_576)],
        bandwidth: BTreeMap::from([(day_2026_02_19, 1_048_576.0)]),
        requests_served: BTreeMap::from([(day_2026_02_19, 4_200.0)]),
        cache_hit: BTreeMap::from([(day_2026_02_19, 94.5)]),
        origin_traffic: BTreeMap::from([(day_2026_02_19, 65_536.0)]),
        origin_response: BTreeMap::from([(day_2026_02_19, 48.0)]),
        error_charts: [
            BTreeMap::from([(day_2026_02_19, 12.0)]),
            BTreeMap::from([(day_2026_02_19, 3.0)]),
            BTreeMap::new(),
        ],
    };
    let sample_bunny_configured =
        bunny_costs::Provider::Configured(Box::new(bunny_costs::Report {
            month: "2026-02".to_owned(),
            magic_containers: bunny_costs::Current {
                status: bunny_costs::CurrentStatus::Available,
                configured_resources: 1,
                month_to_date_usd: Some(8.42),
                projected_usd: Some(12.5),
                projection_partial: false,
                last_updated_secs: Some(sample_now_secs - 600),
                partial: true,
            },
            magic_breakdown: Some(bunny_costs::MagicBreakdown {
                cpu: Some(4.1),
                ram: Some(3.2),
                egress: Some(0.12),
                egress_rate_unknown: false,
                volume: Some(1.0),
            }),
            magic_cpu_hourly_averages: Some(BunnyCpuAverages {
                sampled_at,
                min: 0.15,
                max: 0.42,
            }),
            database: bunny_costs::Current {
                status: bunny_costs::CurrentStatus::Partial,
                configured_resources: 2,
                month_to_date_usd: Some(2.5),
                projected_usd: Some(3.8),
                projection_partial: true,
                last_updated_secs: Some(sample_now_secs - 600),
                partial: true,
            },
            storage: bunny_costs::Current {
                status: bunny_costs::CurrentStatus::Available,
                configured_resources: 1,
                month_to_date_usd: Some(0.005),
                projected_usd: Some(0.02),
                projection_partial: false,
                last_updated_secs: Some(sample_now_secs - 600),
                partial: false,
            },
            cdn: bunny_costs::Current {
                status: bunny_costs::CurrentStatus::Available,
                configured_resources: 1,
                month_to_date_usd: Some(0.25),
                projected_usd: Some(0.4),
                projection_partial: false,
                last_updated_secs: Some(sample_now_secs - 600),
                partial: false,
            },
            cdn_usage: Some(sample_bunny_cdn_usage),
            history: vec![
                bunny_costs::HistoryMonth {
                    month: "2026-01".to_owned(),
                    magic_containers: Some(bunny_costs::HistoricalCost {
                        usd: Some(11.2),
                        partial: true,
                        egress_rate_unknown: false,
                        resource_changed: false,
                    }),
                    database: Some(bunny_costs::HistoricalCost {
                        usd: Some(3.1),
                        partial: false,
                        egress_rate_unknown: false,
                        resource_changed: true,
                    }),
                    storage: Some(bunny_costs::HistoricalCost {
                        usd: Some(0.02),
                        partial: false,
                        egress_rate_unknown: true,
                        resource_changed: false,
                    }),
                    cdn: Some(bunny_costs::HistoricalCost {
                        usd: Some(0.35),
                        partial: false,
                        egress_rate_unknown: false,
                        resource_changed: false,
                    }),
                },
                bunny_costs::HistoryMonth {
                    month: "2025-12".to_owned(),
                    magic_containers: None,
                    database: None,
                    storage: None,
                    cdn: None,
                },
            ],
        }));

    let sample_me = MeResponse {
        user: MeUserWire {
            id: "9007199254740993".to_owned(),
            username: "admin_user".to_owned(),
            global_name: Some("Admin User".to_owned()),
            avatar_url: "https://cdn.discordapp.com/avatars/9007199254740993/abcdef0123456789.png"
                .to_owned(),
        },
        guilds: vec![MeGuildWire {
            id: "123456789012345678".to_owned(),
            name: "Example Server".to_owned(),
            icon: Some("icon_hash_1".to_owned()),
            manage: true,
            access: MeGuildAccess::Manage,
            can_ban_members: true,
            can_delete_cases: true,
            can_handle_deletions: true,
            enrolled: true,
        }],
        enrollment_guilds: vec![MeEnrollmentGuildWire {
            id: "234567890123456789".to_owned(),
            name: "Pending Server".to_owned(),
            icon: None,
            enrolled: false,
            enrollment_status: ManagedServerStatus::Pending,
        }],
        enrollment_statuses: BTreeMap::from([(
            "123456789012345678".to_owned(),
            ManagedServerStatus::SetUp,
        )]),
        role_scope_missing: false,
        role_discovery_incomplete: false,
        is_bot_owner: false,
        is_system_admin: true,
        install_url: Some("https://discord.com/oauth2/authorize?client_id=1234567890".to_owned()),
        can_enroll_server: true,
        can_request_server_enrollment: true,
        needs_server_approval: false,
        preview: Some(MePreviewWire {
            guild_id: "123456789012345678".to_owned(),
            profile: PreviewProfile::Moderator,
        }),
    };
    let sample_access_roles = AccessRolesResponse {
        roles: vec![
            AccessRoleWire {
                role_id: "345678901234567890".to_owned(),
                level: AccessLevel::Moderator,
            },
            AccessRoleWire {
                role_id: "456789012345678901".to_owned(),
                level: AccessLevel::Settings,
            },
        ],
        revision: "rev_access_01".to_owned(),
        ttl_secs: super::MEMBER_ROLES_TTL.as_secs(),
        case_delete_roles: Some(vec!["567890123456789012".to_owned()]),
    };
    let sample_access_roles_without_delete = AccessRolesResponse {
        roles: vec![AccessRoleWire {
            role_id: "345678901234567890".to_owned(),
            level: AccessLevel::Dashboard,
        }],
        revision: "rev_access_02".to_owned(),
        ttl_secs: super::MEMBER_ROLES_TTL.as_secs(),
        case_delete_roles: None,
    };
    let sample_access_roles_save = AccessRolesSaveResponse {
        revision: "rev_access_03".to_owned(),
        roles: vec![AccessRoleWire {
            role_id: "345678901234567890".to_owned(),
            level: AccessLevel::Settings,
        }],
    };

    let sample_grant = ServerAdminGrant {
        user_id: 9_007_199_254_740_993,
        grant_id: "0123456789abcdef0123456789abcdef".to_owned(),
        server_limit: 5,
    };
    let sample_admin_request = ServerAdminRequest {
        user_id: 234_567_890_123_456_789,
        request_id: "fedcba9876543210fedcba9876543210".to_owned(),
        origin_guild_id: 123_456_789_012_345_678,
        denied: false,
    };
    let sample_pending_request = ServerEnrollmentRequest {
        guild_id: 234_567_890_123_456_789,
        user_id: 9_007_199_254_740_993,
        request_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
        guild_name: "Pending Server".to_owned(),
        status: ServerEnrollmentStatus::Pending,
        needs_install: false,
        needs_admin_approval: false,
    };
    let sample_approved_request = ServerEnrollmentRequest {
        guild_id: 345_678_901_234_567_890,
        user_id: 9_007_199_254_740_993,
        request_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
        guild_name: "Approved Server".to_owned(),
        status: ServerEnrollmentStatus::Approved,
        needs_install: true,
        needs_admin_approval: false,
    };
    let sample_enrollments = EnrollmentsResponse {
        grant: Some(sample_grant.clone()),
        admin_request: Some(AdminRequestSummaryWire { denied: false }),
        requests: vec![
            ServerEnrollmentRequest {
                guild_id: sample_pending_request.guild_id,
                user_id: sample_pending_request.user_id,
                request_id: sample_pending_request.request_id.clone(),
                guild_name: sample_pending_request.guild_name.clone(),
                status: sample_pending_request.status,
                needs_install: sample_pending_request.needs_install,
                needs_admin_approval: sample_pending_request.needs_admin_approval,
            },
            ServerEnrollmentRequest {
                guild_id: sample_approved_request.guild_id,
                user_id: sample_approved_request.user_id,
                request_id: sample_approved_request.request_id.clone(),
                guild_name: sample_approved_request.guild_name.clone(),
                status: sample_approved_request.status,
                needs_install: sample_approved_request.needs_install,
                needs_admin_approval: sample_approved_request.needs_admin_approval,
            },
        ],
        unavailable_reservations: 1,
        guilds: vec![EnrollmentCandidateWire {
            id: "456789012345678901".to_owned(),
            name: "Candidate Server".to_owned(),
        }],
        managed_servers: vec![
            ManagedServerWire {
                id: "123456789012345678".to_owned(),
                name: "Example Server".to_owned(),
                icon: Some("icon_hash_1".to_owned()),
                status: ManagedServerStatus::SetUp,
                role: ManagedGuildRole::Owner,
                member_count: Some(1420),
                can_request: false,
                removal: Some(ServerEnrollmentRemoval {
                    enrollment_id: "cccccccccccccccccccccccccccccccc".to_owned(),
                    request_id: Some("dddddddddddddddddddddddddddddddd".to_owned()),
                }),
            },
            ManagedServerWire {
                id: "345678901234567890".to_owned(),
                name: "Approved Server".to_owned(),
                icon: None,
                status: ManagedServerStatus::Pending,
                role: ManagedGuildRole::Administrator,
                member_count: None,
                can_request: false,
                removal: None,
            },
            ManagedServerWire {
                id: "456789012345678901".to_owned(),
                name: "Candidate Server".to_owned(),
                icon: None,
                status: ManagedServerStatus::NotEnrolled,
                role: ManagedGuildRole::ManageServer,
                member_count: Some(250),
                can_request: true,
                removal: None,
            },
        ],
    };
    let sample_review_queue = ServerEnrollmentReviewQueue {
        admin_requests: vec![sample_admin_request],
        requests: vec![sample_pending_request],
    };
    let sample_admins_list = ServerAdminsListResponse {
        admins: vec![ManagedServerAdmin {
            grant: sample_grant,
            guilds: vec![sample_approved_request],
        }],
    };
    let error_codes: Vec<&'static str> = all_server_admin_errors()
        .into_iter()
        .map(|error| error.code())
        .collect();

    let sample_case_names = BTreeMap::from([
        (
            "123456789012345678".to_owned(),
            DirectoryNameEntry {
                display_name: "Alice".to_owned(),
                username: Some("alice".to_owned()),
            },
        ),
        (
            "9007199254740993".to_owned(),
            DirectoryNameEntry {
                display_name: "Moderator".to_owned(),
                username: None,
            },
        ),
    ]);
    let sample_case_history_items: Vec<CaseHistoryItem> = all_case_history_bodies()
        .into_iter()
        .enumerate()
        .map(|(idx, body)| {
            let removed = matches!(body, CaseHistoryBody::Removed {});
            CaseHistoryItem {
                id: format!("hist_{:02}", idx + 1),
                sequence: (idx + 1).to_string(),
                entry: CaseHistoryData {
                    actor_id: (!removed).then_some(9_007_199_254_740_993),
                    recorded_at_ms: now_ms + (idx as i64) * 1_000,
                    body,
                    actor_removed: removed,
                },
            }
        })
        .collect();
    let sample_deletion_preview_response = DeletionPreviewResponse {
        subject_id: "123456789012345678".to_owned(),
        guild: sample_preview.clone(),
        core: CoreErasurePreview {
            warnings: 2,
            bans: 1,
            audit_log_entries: 4,
            active_bans: 1,
        },
    };
    let sample_deletion_retention = deletions::retention();

    let sample_valid_badword = BadwordView {
        id: 41,
        guild_id: 9_007_199_254_740_993,
        pattern: "(?i)\\bscam\\b".to_owned(),
        note: Some("Phishing keyword".to_owned()),
        word: Some("scam".to_owned()),
        valid: true,
        error: None,
    };
    let sample_invalid_badword = BadwordView {
        id: 42,
        guild_id: 9_007_199_254_740_993,
        pattern: "[unclosed".to_owned(),
        note: None,
        word: None,
        valid: false,
        error: Some("invalid regex".to_owned()),
    };
    let sample_known_bad_image = KnownBadImage {
        hash: "a".repeat(64),
        added_at: "2026-02-20T00:00:00Z".to_owned(),
        added_via: "dashboard".to_owned(),
        actor: "9007199254740993".to_owned(),
        note: Some("Known spam banner".to_owned()),
    };
    let sample_known_spam_entry = jmodguard::known_spam::Entry {
        id: 9_007_199_254_740_995,
        guild_id: 9_007_199_254_740_993,
        kind: "domain".to_owned(),
        value: "spam.example".to_owned(),
        note: Some("Phishing domain".to_owned()),
    };
    let sample_rule_row = RuleConfigRow {
        rule_id: "mention_spam".to_owned(),
        name: sample_rule.name.clone(),
        description: sample_rule.description.clone(),
        effective: sample_rule.clone(),
        guild_override: Some(sample_rule.clone()),
        global: Some(sample_rule.clone()),
    };
    let sample_command_row = CommandConfigRow {
        name: sample_builtin_command.name.clone(),
        scope: "guild",
        effective: sample_builtin_command.clone(),
        guild_override: Some(sample_builtin_command.clone()),
        global: None,
        default: Some(sample_builtin_command.clone()),
        builtin: true,
        system_admin_only: false,
        min_permission: Some("mod".to_owned()),
    };
    let sample_template_row = template_wire(
        "automod_delete",
        "AutoMod deleted {user} in {channel}",
        Some("Custom AutoMod alert for {user}".to_owned()),
        None,
    );
    let sample_log_filter = LogFilter {
        users: vec!["123456789012345678".to_owned()],
        channels: vec!["345678901234567890".to_owned()],
    };
    let sample_log_channel_row = LogChannelConfigRow {
        event: "member_ban",
        effective: "345678901234567890".to_owned(),
        guild_override: Some("345678901234567890".to_owned()),
        global: None,
        ignore: sample_log_filter.clone(),
    };
    let sample_settings_wire = SettingsWire::from(&GuildSettings::default());
    let sample_guild_config = GuildConfigResponse {
        enrollment_id: Some("enr_01".to_owned()),
        config_revision: "rev_cfg_01".to_owned(),
        settings: sample_settings_wire.clone(),
        settings_override: Some(SettingsOverrideWire {
            prefix: Some("?".to_owned()),
            bot_name: None,
        }),
        global_settings: sample_settings_wire.clone(),
        global_settings_override: None,
        nickname_reconcile: Some(NicknameReconcileStatus {
            state: NicknameReconcileState::Pending,
            attempt_count: 1,
            next_attempt_at: sample_now_secs + 60,
            last_error_code: None,
            last_error: None,
            last_error_at: None,
        }),
        rules: vec![sample_rule_row],
        badwords: vec![sample_valid_badword.clone(), sample_invalid_badword],
        known_bad_images: vec![sample_known_bad_image],
        known_spam: vec![sample_known_spam_entry],
        commands: vec![sample_command_row.clone()],
        templates: vec![sample_template_row],
        log_channels: vec![sample_log_channel_row],
        event_types: &EVENT_TYPES,
        rule_ids: &RULE_IDS,
    };
    let sample_update_settings_response = UpdateSettingsResponse {
        ok: true,
        unchanged: false,
        settings: SettingsWire {
            prefix: "?".to_owned(),
            bot_name: "Sentinel".to_owned(),
        },
        nickname_applied: Some(true),
        nickname_queued: false,
        nickname_error: None,
        config_patch: SettingsConfigPatch {
            kind: "settings",
            scope: "guild",
            settings: SettingsWire {
                prefix: "?".to_owned(),
                bot_name: "Sentinel".to_owned(),
            },
            prefix_present: true,
            prefix: Some(Some("?".to_owned())),
            bot_name_present: true,
            bot_name: Some(Some("Sentinel".to_owned())),
            sync_nickname: true,
            nickname_reconcile: Some(NicknameReconcilePatch {
                state: "pending",
                attempt_count: 1,
                next_attempt_at: sample_now_secs + 60,
                last_error_code: None,
                last_error: None,
                last_error_at: None,
            }),
        },
    };
    let sample_guild_stats = Stats {
        events: 120,
        warns: 14,
        bans: 3,
    };
    let config_fixtures = json!({
        "rule_ids": RULE_IDS,
        "automod_window_max_secs": AUTOMOD_WINDOW_MAX_SECS,
        "automod_velocity_max_messages": AUTOMOD_VELOCITY_MAX_MESSAGES,
        "event_types": EVENT_TYPES,
        "activity_log_events": ACTIVITY_LOG_EVENTS,
        "nickname_reconcile_states": all_nickname_reconcile_states(),
        "default_settings": GuildSettings::default(),
        "sample_settings_override": sample_settings_override,
        "sample_rule": sample_rule,
        "sample_behaviors": sample_behaviors,
        "sample_plan_steps": sample_plan_steps,
        "sample_builtin_command": sample_builtin_command,
        "sample_plan_command": sample_plan_command,
        "sample_ok_response": OkResponse { ok: true },
        "sample_guild_config": sample_guild_config,
        "sample_update_settings_response": sample_update_settings_response,
        "sample_rule_detail_response": RuleDetailResponse {
            effective: sample_rule.clone(),
            guild_override: Some(sample_rule.clone()),
            global: Some(sample_rule.clone()),
        },
        "sample_rule_mutation_responses": vec![
            RuleMutationResponse {
                ok: true,
                config_patch: Some(RuleConfigPatch {
                    kind: "rule",
                    id: "mention_spam".to_owned(),
                    scope: "guild",
                    value: Some(sample_rule.clone()),
                    cleared_guild_override: Some(true),
                }),
            },
            RuleMutationResponse {
                ok: true,
                config_patch: None,
            },
        ],
        "sample_add_badword_responses": all_add_badword_responses(&sample_valid_badword),
        "sample_delete_badword_response": DeleteBadwordResponse {
            ok: true,
            config_patch: BadwordDeleteConfigPatch {
                kind: "badword",
                operation: "delete",
                id: sample_valid_badword.id,
            },
        },
        "sample_command_list_response": CommandListResponse {
            guild: vec![("ban".to_owned(), sample_builtin_command.clone())],
            global: vec![("welcome".to_owned(), sample_plan_command.clone())],
            commands: vec![sample_command_row],
        },
        "sample_command_detail_response": CommandDetailResponse {
            effective: Some(sample_builtin_command.clone()),
            guild_override: Some(sample_builtin_command.clone()),
            global: None,
        },
        "sample_create_command_response": CreateCommandResponse {
            ok: true,
            name: "welcome".to_owned(),
        },
        "sample_template_list_response": TemplateListResponse {
            guild: vec![(
                "automod_delete".to_owned(),
                "Custom AutoMod alert for {user}".to_owned(),
            )],
            global: vec![("member_ban".to_owned(), "Banned {user}".to_owned())],
        },
        "sample_template_detail_response": TemplateDetailResponse {
            effective: Some("Custom AutoMod alert for {user}".to_owned()),
            guild_override: Some("Custom AutoMod alert for {user}".to_owned()),
            global: Some("Banned {user}".to_owned()),
        },
        "sample_template_mutation_response": TemplateMutationResponse {
            ok: true,
            config_patch: TemplateConfigPatch {
                kind: "template",
                event: "automod_delete".to_owned(),
                scope: "guild",
                value: Some("Updated AutoMod alert for {user}".to_owned()),
            },
        },
        "sample_log_filter_response": LogFilterResponse {
            ignore: sample_log_filter,
        },
        "sample_log_channel_list_response": LogChannelListResponse {
            guild: vec![LogChannelEntry {
                event: "member_ban".to_owned(),
                channel_id: "345678901234567890".to_owned(),
            }],
            global: Vec::new(),
        },
        "sample_log_channel_detail_response": LogChannelDetailResponse {
            effective: Some("345678901234567890".to_owned()),
            guild_override: Some("345678901234567890".to_owned()),
            global: None,
        },
        "sample_copy_config_response": CopyConfigResponse {
            ok: true,
            copied: vec!["settings".to_owned(), "rules".to_owned()],
            skipped_badwords: 1,
            skipped_logchannels: false,
            nickname_applied: Some(true),
            nickname_queued: false,
            nickname_error: None,
        },
        "sample_test_badwords_response": TestBadwordsResponse {
            matched: true,
            matches: vec![BadwordMatchItem {
                label: "scam".to_owned(),
                source: "guild",
            }],
            invalid_patterns: 1,
        },
        "sample_test_regex_response": TestRegexResponse {
            raw_match: false,
            normalized_match: true,
            normalized_sample: "scam".to_owned(),
        },
        "sample_guild_stats_responses": vec![
            GuildStatsResponse {
                stats: sample_guild_stats.clone(),
                cases: Some(15),
            },
            GuildStatsResponse {
                stats: sample_guild_stats,
                cases: None,
            },
        ],
        "sample_guild_analytics_response": GuildAnalyticsResponse {
            window_days: 30,
            series: sample_platform_analytics.series.clone(),
            previous: sample_platform_analytics.previous.clone(),
            top_rules: vec![RankedCount {
                key: "mention_spam".to_owned(),
                count: 5,
            }],
            mod_action_kinds: vec![RankedCount {
                key: "ban".to_owned(),
                count: 2,
            }],
            moderators: vec![
                GuildAnalyticsModerator {
                    moderator_id: 9_007_199_254_740_993,
                    count: 3,
                    name: Some("Moderator".to_owned()),
                },
                GuildAnalyticsModerator {
                    moderator_id: 234_567_890_123_456_789,
                    count: 1,
                    name: None,
                },
            ],
            heatmap: vec![[1, 14, 5]],
            members: Some(sample_directory_totals.clone()),
        },
    });

    let sample_members_responses = all_platform_members_responses(now_ms);
    let sample_complete_members = sample_members_responses
        .iter()
        .find(|resp| matches!(resp, PlatformMembersResponse::Complete(_)))
        .expect("complete platform members response")
        .clone();

    json!({
        "deletions": {
            "origins": all_deletion_origins(),
            "states": all_deletion_states(),
            "verification_methods": all_verification_methods(),
            "sample_complete_request": complete_request,
            "sample_active_request": active_request,
            "sample_preview": sample_preview,
            "sample_guild_list_response": GuildDeletionListResponse {
                enrollment_id: "enr_01".to_owned(),
                requests: vec![complete_request.clone(), active_request.clone()],
                retention: sample_deletion_retention.clone(),
            },
            "sample_request_response": DeletionRequestResponse {
                request: active_request.clone(),
            },
            "sample_step_responses": vec![
                DeletionStepResponse {
                    request: Some(active_request.clone()),
                },
                DeletionStepResponse { request: None },
            ],
            "sample_preview_response": sample_deletion_preview_response.clone(),
            "sample_owner_list_response": OwnerDeletionListResponse {
                requests: vec![OwnerGroupedDeletionRequest {
                    request_id: active_request.request_id.as_str().to_owned(),
                    guilds: vec![OwnerGuildDeletionRequest {
                        guild_id: "123456789012345678".to_owned(),
                        request: active_request.clone(),
                    }],
                    recovery_open: true,
                }],
                hosted_guilds: vec![HostedGuildInfo {
                    guild_id: "123456789012345678".to_owned(),
                    joined_at_ms: 1_739_000_000_000,
                }],
                unavailable_guilds: vec!["234567890123456789".to_owned()],
                retention: sample_deletion_retention,
            },
            "sample_owner_create_responses": all_owner_create_responses(&active_request),
            "sample_owner_step_response": OwnerGuildsResponse {
                request_id: active_request.request_id.as_str().to_owned(),
                guilds: vec![
                    OwnerGuildOutcome::Ok {
                        guild_id: "123456789012345678".to_owned(),
                        ok: Box::new(Some(active_request.clone())),
                    },
                    OwnerGuildOutcome::Ok {
                        guild_id: "234567890123456789".to_owned(),
                        ok: Box::new(None),
                    },
                    OwnerGuildOutcome::Err {
                        guild_id: "345678901234567890".to_owned(),
                        error: "guild database unavailable".to_owned(),
                        code: None,
                        request_id: None,
                    },
                ],
            },
            "sample_owner_preview_response": OwnerGuildsResponse {
                request_id: active_request.request_id.as_str().to_owned(),
                guilds: vec![
                    OwnerGuildOutcome::Ok {
                        guild_id: "123456789012345678".to_owned(),
                        ok: Box::new(sample_deletion_preview_response.clone()),
                    },
                    OwnerGuildOutcome::Err {
                        guild_id: "345678901234567890".to_owned(),
                        error: "guild database unavailable".to_owned(),
                        code: Some("deletion_store_unavailable"),
                        request_id: None,
                    },
                ],
            },
        },
        "bot_actions": {
            "states": BOT_ACTION_STATES,
            "member_sync_operations": all_member_sync_operations(),
            "sample_action_payloads": sample_action_payloads,
            "sample_action": sample_action,
        },
        "save_errors": Value::Object(save_errors),
        "resources": {
            "now_ms": now_ms,
            "cpu_limits": all_cpu_limits(),
            "memory_limits": all_memory_limits(),
            "memory_sources": all_memory_sources(),
            "current_available": resources::current(Some(&available_status), now_ms),
            "current_stale": resources::current(Some(&stale_status), now_ms),
            "current_unavailable": resources::current(None, now_ms),
        },
        "list_controls": {
            "sort_directions": all_sort_directions(),
        },
        "cases": {
            "actions": all_case_actions(),
            "outcomes": all_case_outcomes(),
            "source_kinds": all_case_source_kinds(),
            "sorts": all_case_sorts(),
            "reason_corrections": all_case_reason_corrections(),
            "sample_sources": sample_case_sources,
            "sample_summary": sample_case_summary,
            "sample_redacted_summary": sample_redacted_summary,
            "sample_case": sample_case,
            "sample_redacted_case": sample_redacted_case,
            "sample_list_response": CaseListResponse {
                cases: vec!["0123456789abcdef0123456789abcdef".to_owned()],
                summaries: BTreeMap::from([(
                    "0123456789abcdef0123456789abcdef".to_owned(),
                    sample_case_summary.clone(),
                )]),
                names: sample_case_names.clone(),
                can_delete: true,
                next_cursor: Some("cursor_cases_02".to_owned()),
                total: Some(42),
            },
            "sample_detail_response": CaseDetailResponse {
                id: "0123456789abcdef0123456789abcdef".to_owned(),
                case: sample_case.clone(),
                names: sample_case_names.clone(),
                can_delete: true,
            },
            "sample_history_response": CaseHistoryResponse {
                history: sample_case_history_items,
                names: sample_case_names.clone(),
            },
            "sample_note_response": CaseNoteResponse {
                result: "created".to_owned(),
            },
            "sample_remove_response": RemoveCaseResponse {
                removed: true,
                cleanup_pending: true,
                discord_action_reversed: false,
            },
            "sample_evidence_list_response": CaseEvidenceListResponse {
                evidence: vec![CaseEvidenceItem {
                    id: "ev_01".to_owned(),
                    bytes: 4_096,
                    sha256: "a".repeat(64),
                    channel_id: "345678901234567890".to_owned(),
                    message_id: "456789012345678901".to_owned(),
                    attachment_id: "567890123456789012".to_owned(),
                }],
            },
            "sample_delete_roles_response": CaseDeleteRolesResponse {
                roles: vec!["678901234567890123".to_owned()],
                revision: "rev_case_del_01".to_owned(),
                can_delete: true,
                delegated_roles_require_member_scope: false,
            },
            "sample_delete_roles_revision_response": CaseDeleteRolesRevisionResponse {
                revision: "rev_case_del_02".to_owned(),
            },
        },
        "database_usage": {
            "now_ms": now_ms,
            "database_kinds": all_database_kinds(),
            "health_statuses": all_usage_health_statuses(),
            "breakdown_qualities": all_breakdown_qualities(),
            "policies": all_store_policies(),
            "sample_measured_guild": sample_measured_guild,
            "sample_unavailable_core": sample_unavailable_core,
            "sample_overview": UsageOverviewResponse {
                databases: overview_databases,
                catalog_status: "complete",
                generated_at: now_ms,
            },
        },
        "platform_analytics": {
            "ranges": ANALYTICS_RANGES,
            "directory_coverages": all_directory_coverages(),
            "sample_analytics": sample_platform_analytics.clone(),
            "sample_members_responses": sample_members_responses,
            "sample_analytics_with_members": PlatformAnalyticsResponse {
                core: sample_platform_analytics.clone(),
                members: Some(sample_complete_members),
            },
            "sample_analytics_without_members": PlatformAnalyticsResponse {
                core: sample_platform_analytics.clone(),
                members: None,
            },
        },
        "config": config_fixtures,
        "administration": {
            "now_secs": sample_now_secs,
            "update_components": UPDATE_COMPONENTS,
            "update_channels": UPDATE_CHANNELS,
            "update_cadences": UPDATE_CADENCES,
            "upgrade_phases": upgrade_phases,
            "active_upgrade_phases": active_upgrade_phases,
            "launcher_states": all_launcher_status_states(),
            "sample_launcher_statuses": sample_launcher_statuses,
            "sample_component_update": sample_component_update,
            "sample_boot_mismatch": sample_boot_mismatch,
            "sample_service_upgrade": sample_service_upgrade,
            "sample_updates_snapshot": sample_updates_snapshot,
            "sample_update_install_queued": UpdateInstallQueuedResponse {
                queued: true,
                component: "bot".to_owned(),
                digest: format!("sha256:{}", "a".repeat(64)),
            },
            "sample_recovery_status": RecoveryStatusResponse {
                operation: Some(sample_service_upgrade.clone()),
                boot_mismatches: BTreeMap::from([("api".to_owned(), sample_boot_mismatch.clone())]),
                launchers: BTreeMap::from([("api".to_owned(), sample_launcher_statuses[3].clone())]),
                components: vec![sample_component_update.clone()],
                core_schema: 20,
                apply_enabled: true,
            },
            "sample_recovery_operation": RecoveryOperationResponse {
                operation: sample_service_upgrade.clone(),
            },
            "backup_audit_actions": all_backup_audit_actions(),
            "backup_audit_outcomes": all_backup_audit_outcomes(),
            "sample_backup_artifact": sample_backup_artifact,
            "sample_backup_job": sample_backup_job,
            "sample_backup_job_response": BackupJobResponse {
                job: sample_backup_job.clone(),
            },
            "sample_backup_audit": sample_backup_audit,
            "sample_backup_preview": sample_backup_preview,
            "sample_backup_restore_previews": all_backup_restore_preview_responses(&sample_backup_preview),
            "sample_backup_restore_unlock": BackupRestoreUnlockResponse {
                preview_id: "prev_enc_01".to_owned(),
                encrypted: true,
                needs_password: false,
                preview: sample_backup_preview.clone(),
            },
            "sample_backup_restore_cancel": BackupRestoreCancelResponse { cancelled: true },
            "sample_backups_overview": sample_backups_overview,
        },
        "members": {
            "now_ms": now_ms,
            "status_filters": all_member_status_filters(),
            "sorts": all_member_sorts(),
            "sync_phases": all_member_sync_phases(),
            "sync_states": MEMBER_SYNC_STATES,
            "sample_profile": sample_member_profile,
            "sample_list_response": MemberListResponse {
                members: vec![sample_member_profile.clone()],
                next_cursor: Some("cursor_members_02".to_owned()),
                total: Some(125),
            },
            "sample_directory_totals": sample_directory_totals,
            "sample_clean_directory_totals": sample_clean_directory_totals,
            "sample_history_page": sample_member_history_page,
            "sample_sync_status": sample_member_sync_status,
        },
        "bans": {
            "sorts": all_ban_list_sorts(),
            "statuses": all_ban_list_statuses(),
            "event_sorts": all_event_list_sorts(),
            "sample_ban": sample_ban_row,
            "sample_moderator": sample_ban_moderator,
            "sample_reason_edit": sample_ban_reason_edit,
            "sample_bans_response": BansResponse {
                bans: vec![sample_ban_row.clone()],
                names: sample_case_names.clone(),
                total: Some(1),
                next_cursor: Some("cursor_bans_02".to_owned()),
                moderators: vec![sample_ban_moderator.clone()],
            },
        },
        "audit": {
            "extra_event_types": AUDIT_EXTRA_EVENT_TYPES,
            "sample_event": sample_audit_event,
            "sample_events_responses": all_events_responses(&sample_audit_event, &sample_case_names),
        },
        "bunny_costs": {
            "services": all_bunny_services(),
            "current_statuses": all_bunny_current_statuses(),
            "sample_not_configured": bunny_costs::Provider::default(),
            "sample_unavailable": bunny_costs::Provider::Unavailable {
                reason: "invalid_collector_configuration",
            },
            "sample_configured": sample_bunny_configured,
        },
        "session": {
            "guild_access_levels": all_me_guild_access(),
            "access_levels": all_access_levels(),
            "preview_profiles": all_preview_profiles(),
            "sample_me": sample_me,
            "sample_logout": LogoutResponse {
                return_to: "/dashboard".to_owned(),
            },
            "sample_access_roles": sample_access_roles,
            "sample_access_roles_without_delete": sample_access_roles_without_delete,
            "sample_access_roles_save": sample_access_roles_save,
            "sample_access_roles_body": AccessRolesBody {
                roles: vec![AccessRoleWire {
                    role_id: "345678901234567890".to_owned(),
                    level: AccessLevel::Settings,
                }],
                revision: "rev_access_01".to_owned(),
            },
        },
        "enrollments": {
            "enrollment_statuses": all_server_enrollment_statuses(),
            "managed_server_statuses": all_managed_server_statuses(),
            "managed_guild_roles": all_managed_guild_roles(),
            "admin_reviews": all_admin_reviews(),
            "error_codes": error_codes,
            "sample_enrollments": sample_enrollments,
            "sample_review_queue": sample_review_queue,
            "sample_admins_list": sample_admins_list,
            "sample_request_bodies": {
                "grant": GrantBody {
                    user_id: "9007199254740993".to_owned(),
                },
                "grant_revision": GrantRevision {
                    grant_id: "0123456789abcdef0123456789abcdef".to_owned(),
                },
                "request_revision": RequestRevision {
                    request_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
                },
                "submission": EnrollmentSubmission {
                    grant_id: Some("0123456789abcdef0123456789abcdef".to_owned()),
                },
                "remove": RemoveEnrollmentBody {
                    enrollment_id: "cccccccccccccccccccccccccccccccc".to_owned(),
                    request_id: Some("dddddddddddddddddddddddddddddddd".to_owned()),
                },
                "set_limit": SetLimitBody {
                    grant_id: "0123456789abcdef0123456789abcdef".to_owned(),
                    server_limit: 5,
                },
                "revoke_guild": RevokeGuildBody {
                    grant_id: "0123456789abcdef0123456789abcdef".to_owned(),
                    request_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
                },
            },
        },
        "system_ops": {
            "sample_changed": ChangedResponse { changed: true },
            "sample_install_url": InstallUrlResponse {
                install_url: "https://discord.com/oauth2/authorize?client_id=1234567890&guild_id=123456789012345678&disable_guild_select=true".to_owned(),
            },
            "sample_system_admins": SystemAdminsListResponse {
                admins: vec![SystemAdminGrant {
                    user_id: 9_007_199_254_740_993,
                    grant_id: "0123456789abcdef0123456789abcdef".to_owned(),
                }],
            },
            "sample_system_admin_bodies": {
                "grant": SystemAdminGrantBody {
                    user_id: "9007199254740993".to_owned(),
                },
                "revoke": SystemAdminRevokeBody {
                    grant_id: "0123456789abcdef0123456789abcdef".to_owned(),
                },
            },
            "sample_system_log_destinations": Destinations {
                destinations: vec![
                    SystemLogDestinationRow {
                        guild_id: 9_007_199_254_740_993,
                        guild_name: Some("Example Server".to_owned()),
                        enrollment: Some(GuildEnrollment {
                            guild_id: 9_007_199_254_740_993,
                            id: "enr_01".to_owned(),
                            joined_at_ns: 1_740_000_000_000_000_000,
                        }),
                        channel_id: Some("345678901234567890".to_owned()),
                        approved: true,
                    },
                    SystemLogDestinationRow {
                        guild_id: 234_567_890_123_456_789,
                        guild_name: None,
                        enrollment: None,
                        channel_id: None,
                        approved: false,
                    },
                ],
            },
            "sample_system_log_bodies": {
                "set": SaveDestination {
                    enrollment_id: "enr_01".to_owned(),
                    channel_id: Value::String("345678901234567890".to_owned()),
                },
                "clear": SaveDestination {
                    enrollment_id: "enr_01".to_owned(),
                    channel_id: Value::Null,
                },
            },
            "sample_preview_launch_body": LaunchBody {
                guild_id: "123456789012345678".to_owned(),
                profile: Some("moderator".to_owned()),
            },
            "sample_preview_launch": PreviewLaunchResponse {
                token: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned(),
                guild_id: "123456789012345678".to_owned(),
                profile: PreviewProfile::Moderator,
                expires_in: 3600,
            },
            "sample_preview_exit": PreviewExitResponse { ok: true },
            "sample_legal": PublicDetails::from(&LegalConfig {
                operator_name: "  Example Ops  ".to_owned(),
                privacy_contact: "privacy@example.invalid".to_owned(),
                deletion_instructions: "   ".to_owned(),
                subprocessors: vec![
                    "Discord".to_owned(),
                    "   ".to_owned(),
                    "Bunny.net".to_owned(),
                ],
                jurisdiction: "US-CA".to_owned(),
                effective_date: "2026-02-20".to_owned(),
            }),
            "sample_directory_overview": DirectoryOverviewResponse {
                servers: vec![
                    OwnerServerRow {
                        guild_id: 9_007_199_254_740_993,
                        enrollment_id: "enr_01".to_owned(),
                        joined_at_ns: 1_740_000_000_000_000_000,
                        active: true,
                        name: Some("Alpha".to_owned()),
                        icon_hash: Some("a_1234567890abcdef".to_owned()),
                        member_count: Some(120),
                        added_by: Some("123456789012345678".to_owned()),
                        added_by_name: Some("alice".to_owned()),
                    },
                    OwnerServerRow {
                        guild_id: 234_567_890_123_456_789,
                        enrollment_id: "enr_02".to_owned(),
                        joined_at_ns: 1_739_000_000_000_000_000,
                        active: false,
                        name: None,
                        icon_hash: None,
                        member_count: None,
                        added_by: None,
                        added_by_name: None,
                    },
                ],
            },
        },
        "server_names": {
            "channel_kinds": SERVER_CHANNEL_KINDS,
            "media_preset_channel_kinds": MEDIA_PRESET_CHANNEL_KINDS,
            "sample_names": ServerNamesResponse {
                names: ServerNames {
                    roles: vec![ServerRoleName {
                        id: "345678901234567890".to_owned(),
                        name: "Moderators".to_owned(),
                        color: 0x3B82F6,
                        position: 10,
                        managed: false,
                    }],
                    channels: vec![ServerChannelName {
                        id: "456789012345678901".to_owned(),
                        name: "general".to_owned(),
                        kind: "text".to_owned(),
                        parent_id: Some("567890123456789012".to_owned()),
                        position: 1,
                    }],
                    onboarding_trap: Some(OnboardingTrapSetup {
                        bot_can_kick: Some(true),
                        roles_at_or_above_bot: vec!["678901234567890123".to_owned()],
                        roles_with_grants: vec!["789012345678901234".to_owned()],
                        roles_with_member_grants: vec!["890123456789012345".to_owned()],
                    }),
                    observed_at_ms: Some(now_ms),
                },
                media_preset_channel_kinds: MEDIA_PRESET_CHANNEL_KINDS,
            },
            "sample_empty_names": ServerNamesResponse {
                names: ServerNames::default(),
                media_preset_channel_kinds: MEDIA_PRESET_CHANNEL_KINDS,
            },
        },
    })
}

#[tokio::test]
async fn api_contract_fixtures_match_live_rust_serializers() {
    let expected: Value =
        serde_json::from_str(include_str!("api_contract_fixtures.json")).expect("valid fixture");
    let actual = build_live_contract_fixtures().await;
    assert_eq!(
        actual, expected,
        "api_contract_fixtures.json drifted from live Rust API serialization; update api_contract_fixtures.json and frontend/api-types.d.ts together"
    );

    // Private DB fields must never leak onto the wire.
    assert!(
        actual["bot_actions"]["sample_action"]
            .get("claim")
            .is_none()
    );
    assert!(
        actual["bot_actions"]["sample_action"]
            .get("server_admin_request_id")
            .is_none()
    );

    // Verify request-body deserializers accept every enum value in the contract fixture.
    for method in expected["deletions"]["verification_methods"]
        .as_array()
        .expect("verification_methods array")
    {
        let parsed: VerifyBody =
            serde_json::from_value(json!({ "method": method })).expect("VerifyBody accepts method");
        assert_eq!(
            serde_json::to_value(parsed.method).expect("re-serialize VerificationMethod"),
            *method
        );
    }

    for payload in expected["bot_actions"]["sample_action_payloads"]
        .as_array()
        .expect("sample_action_payloads array")
    {
        let parsed: Action = serde_json::from_value(payload.clone())
            .expect("Action deserializes every sample payload");
        assert_eq!(
            serde_json::to_value(parsed).expect("re-serialize Action"),
            *payload
        );
    }

    for dir in expected["list_controls"]["sort_directions"]
        .as_array()
        .expect("sort_directions array")
    {
        let canonical: ListQuery<String, String> = serde_json::from_value(json!({
            "after": "cursor_1",
            "subject": "123456789012345678",
            "actor": "9007199254740993",
            "outcome": "open",
            "q": "spam",
            "from": "2026-01-01",
            "to": "2026-01-31",
            "sort": "created",
            "dir": dir,
        }))
        .expect("ListQuery accepts canonical query keys");
        assert_eq!(canonical.outcome.as_deref(), Some("open"));

        let legacy: ListQuery<String, String> = serde_json::from_value(json!({
            "status": "resolved",
            "dir": dir,
        }))
        .expect("ListQuery accepts legacy status alias");
        assert_eq!(legacy.outcome.as_deref(), Some("resolved"));
    }

    // Private CaseData ban_attempt_tag must never leak onto the wire.
    assert!(
        actual["cases"]["sample_case"]
            .get("ban_attempt_tag")
            .is_none()
    );

    for source in expected["cases"]["sample_sources"]
        .as_array()
        .expect("sample_sources array")
    {
        let parsed: CaseSource =
            serde_json::from_value(source.clone()).expect("CaseSource deserializes");
        assert_eq!(
            serde_json::to_value(parsed).expect("re-serialize CaseSource"),
            *source
        );
    }

    for action in expected["cases"]["actions"]
        .as_array()
        .expect("case actions array")
    {
        let action_str = action.as_str().expect("case action string");
        let uri: Uri = format!("/api/guilds/1/cases?action={action_str}")
            .parse()
            .expect("valid case action URI");
        let _: Query<CasePage> =
            Query::try_from_uri(&uri).expect("Query<CasePage> accepts CaseAction");
    }
    for outcome in expected["cases"]["outcomes"]
        .as_array()
        .expect("case outcomes array")
    {
        let outcome_str = outcome.as_str().expect("case outcome string");
        let uri: Uri = format!("/api/guilds/1/cases?outcome={outcome_str}")
            .parse()
            .expect("valid case outcome URI");
        let _: Query<CasePage> =
            Query::try_from_uri(&uri).expect("Query<CasePage> accepts CaseOutcome");
    }
    for sort in expected["cases"]["sorts"]
        .as_array()
        .expect("case sorts array")
    {
        let sort_str = sort.as_str().expect("case sort string");
        for dir in expected["list_controls"]["sort_directions"]
            .as_array()
            .expect("sort directions array")
        {
            let dir_str = dir.as_str().expect("sort dir string");
            let uri: Uri = format!("/api/guilds/1/cases?sort={sort_str}&dir={dir_str}")
                .parse()
                .expect("valid case sort URI");
            let _: Query<CasePage> =
                Query::try_from_uri(&uri).expect("Query<CasePage> accepts CaseSort and dir");
        }
    }

    // Verify usage::measured_at emits every UsageHealthStatus variant under its matching condition.
    let base_usage = |allocated_bytes: u64| DatabaseUsage {
        sampled_at: 1_740_000_005,
        allocated_bytes,
        page_count: 100,
        page_size: 4_000,
        freelist_count: 0,
        reusable_bytes: 0,
        snapshot_count: None,
        snapshot_logical_bytes: None,
        snapshot_health: None,
        oldest_snapshot_at_ms: None,
        breakdown_quality: BreakdownQuality::Unavailable,
        breakdown_error_code: None,
        category_sampled_at: None,
        categories: UsageCategories {
            snapshot_data_bytes: None,
            moderation_evidence_data_bytes: None,
            configuration_data_bytes: None,
            operational_data_bytes: None,
            index_bytes: None,
            reusable_bytes: 0,
            system_unattributed_bytes: None,
        },
    };
    let status_for = |usage_sample: Option<DatabaseUsage>, stale: bool, growth_paused: bool| {
        let record = usage::measured_at(
            usage::UsageTarget {
                id: "core".to_owned(),
                kind: usage::DatabaseKind::Core,
                policy: None,
            },
            usage_sample,
            stale,
            None,
            Some(CapacityRuntimeStatus {
                growth_paused,
                startup_deferred: false,
                reason: None,
            }),
            1_740_000_010_000,
        );
        serde_json::to_value(record.status)
            .expect("serialize UsageHealthStatus")
            .as_str()
            .expect("status string")
            .to_owned()
    };
    let observed_statuses: Vec<Value> = vec![
        Value::String(status_for(
            Some(base_usage(PRESSURE_BYTES - 1)),
            false,
            false,
        )),
        Value::String(status_for(Some(base_usage(PRESSURE_BYTES)), false, false)),
        Value::String(status_for(
            Some(base_usage(SNAPSHOT_PAUSE_BYTES)),
            false,
            false,
        )),
        Value::String(status_for(
            Some(base_usage(GROWTH_STOP_BYTES)),
            false,
            false,
        )),
        Value::String(status_for(Some(base_usage(1)), false, true)),
        Value::String(status_for(Some(base_usage(1)), true, false)),
        Value::String(status_for(None, false, false)),
    ];
    assert_eq!(
        Value::Array(observed_statuses),
        actual["database_usage"]["health_statuses"],
        "usage::measured_at must emit every UsageHealthStatus variant"
    );

    // Roundtrip config wire types through serde_json deserializers.
    for behavior in expected["config"]["sample_behaviors"]
        .as_array()
        .expect("sample_behaviors array")
    {
        let parsed: Behavior =
            serde_json::from_value(behavior.clone()).expect("Behavior deserializes");
        assert_eq!(
            serde_json::to_value(parsed).expect("re-serialize Behavior"),
            *behavior
        );
    }
    for step in expected["config"]["sample_plan_steps"]
        .as_array()
        .expect("sample_plan_steps array")
    {
        let parsed: PlanStep = serde_json::from_value(step.clone()).expect("PlanStep deserializes");
        assert_eq!(
            serde_json::to_value(parsed).expect("re-serialize PlanStep"),
            *step
        );
    }
    let parsed_rule: RuleDef = serde_json::from_value(expected["config"]["sample_rule"].clone())
        .expect("RuleDef deserializes");
    assert_eq!(
        serde_json::to_value(parsed_rule).expect("re-serialize RuleDef"),
        expected["config"]["sample_rule"]
    );
    for key in ["sample_builtin_command", "sample_plan_command"] {
        let parsed_cmd: CommandDef = serde_json::from_value(expected["config"][key].clone())
            .expect("CommandDef deserializes");
        assert_eq!(
            serde_json::to_value(parsed_cmd).expect("re-serialize CommandDef"),
            expected["config"][key]
        );
    }
    // Empty grant_roles and false builtin_override stay omitted by skip_serializing_if.
    assert!(
        actual["config"]["sample_plan_command"]
            .get("grant_roles")
            .is_none()
    );
    assert!(
        actual["config"]["sample_plan_command"]
            .get("builtin_override")
            .is_none()
    );
    let parsed_settings: GuildSettings =
        serde_json::from_value(expected["config"]["default_settings"].clone())
            .expect("GuildSettings deserializes");
    assert_eq!(parsed_settings, GuildSettings::default());

    // Roundtrip administration wire types and verify request deserializers.
    let parsed_component: ComponentUpdate =
        serde_json::from_value(expected["administration"]["sample_component_update"].clone())
            .expect("ComponentUpdate deserializes");
    assert_eq!(
        serde_json::to_value(parsed_component).expect("re-serialize ComponentUpdate"),
        expected["administration"]["sample_component_update"]
    );
    let parsed_mismatch: BootMismatchRecord =
        serde_json::from_value(expected["administration"]["sample_boot_mismatch"].clone())
            .expect("BootMismatchRecord deserializes");
    assert_eq!(
        serde_json::to_value(parsed_mismatch).expect("re-serialize BootMismatchRecord"),
        expected["administration"]["sample_boot_mismatch"]
    );
    let parsed_upgrade: ServiceUpgrade =
        serde_json::from_value(expected["administration"]["sample_service_upgrade"].clone())
            .expect("ServiceUpgrade deserializes");
    assert_eq!(
        serde_json::to_value(parsed_upgrade).expect("re-serialize ServiceUpgrade"),
        expected["administration"]["sample_service_upgrade"]
    );
    let observed_launcher_states: Vec<Value> = actual["administration"]["sample_launcher_statuses"]
        .as_array()
        .expect("sample_launcher_statuses array")
        .iter()
        .map(|entry| entry["state"].clone())
        .collect();
    assert_eq!(
        Value::Array(observed_launcher_states),
        actual["administration"]["launcher_states"],
        "launcher_status must emit every LauncherStatusState variant"
    );
    for action in expected["administration"]["backup_audit_actions"]
        .as_array()
        .expect("backup_audit_actions array")
    {
        let raw = action.as_str().expect("backup audit action string");
        let parsed: BackupAuditAction =
            serde_json::from_value(action.clone()).expect("BackupAuditAction deserializes");
        assert_eq!(parsed.as_str(), raw);
        assert_eq!(
            BackupAuditAction::parse(raw).expect("BackupAuditAction::parse"),
            parsed
        );
    }
    for outcome in expected["administration"]["backup_audit_outcomes"]
        .as_array()
        .expect("backup_audit_outcomes array")
    {
        let raw = outcome.as_str().expect("backup audit outcome string");
        let parsed: BackupAuditOutcome =
            serde_json::from_value(outcome.clone()).expect("BackupAuditOutcome deserializes");
        assert_eq!(parsed.as_str(), raw);
        assert_eq!(
            BackupAuditOutcome::parse(raw).expect("BackupAuditOutcome::parse"),
            parsed
        );
    }
    let parsed_audit: BackupAuditEntry =
        serde_json::from_value(expected["administration"]["sample_backup_audit"].clone())
            .expect("BackupAuditEntry deserializes");
    assert_eq!(
        serde_json::to_value(parsed_audit).expect("re-serialize BackupAuditEntry"),
        expected["administration"]["sample_backup_audit"]
    );
    assert_eq!(
        actual["administration"]["sample_backup_audit"]["actor_user_id"],
        Value::String("9007199254740993".to_owned()),
        "BackupAuditEntry.actor_user_id must serialize as a string snowflake"
    );
    let parsed_preview: BackupPreview =
        serde_json::from_value(expected["administration"]["sample_backup_preview"].clone())
            .expect("BackupPreview deserializes");
    assert_eq!(
        serde_json::to_value(parsed_preview).expect("re-serialize BackupPreview"),
        expected["administration"]["sample_backup_preview"]
    );

    // Verify Administration POST request bodies match frontend/administration.js payloads.
    let check_req: CheckRequest =
        serde_json::from_value(json!({ "component": "api" })).expect("CheckRequest");
    assert_eq!(check_req.component, "api");

    let policy_req: PolicyRequest = serde_json::from_value(json!({
        "component": "api",
        "channel": "stable",
        "cadence": "weekly",
    }))
    .expect("PolicyRequest");
    assert_eq!(policy_req.component, "api");
    assert_eq!(policy_req.channel, "stable");
    assert_eq!(policy_req.cadence, "weekly");

    let alert_req: AlertChannelRequest =
        serde_json::from_value(json!({ "channel_id": "123456789012345678" }))
            .expect("AlertChannelRequest");
    assert_eq!(alert_req.channel_id, "123456789012345678");

    let sample_digest = format!("sha256:{}", "a".repeat(64));
    let install_launcher: InstallRequest = serde_json::from_value(json!({
        "component": "api",
        "digest": sample_digest,
        "launcher": true,
    }))
    .expect("InstallRequest with launcher");
    assert_eq!(install_launcher.component, "api");
    assert_eq!(install_launcher.digest, sample_digest);
    assert!(install_launcher.launcher);

    let install_app: InstallRequest = serde_json::from_value(json!({
        "component": "api",
        "digest": sample_digest,
    }))
    .expect("InstallRequest default launcher");
    assert!(!install_app.launcher);

    let export_req: ExportRequest = serde_json::from_value(json!({
        "include_evidence": false,
        "password": "secret",
    }))
    .expect("ExportRequest");
    assert!(!export_req.include_evidence);
    assert_eq!(export_req.password.as_deref(), Some("secret"));

    let unlock_req: UnlockRequest = serde_json::from_value(json!({
        "preview_id": "prev_01",
        "password": "secret",
    }))
    .expect("UnlockRequest");
    assert_eq!(unlock_req.preview_id, "prev_01");
    assert_eq!(unlock_req.password, "secret");

    let cancel_req: CancelRestoreRequest = serde_json::from_value(json!({
        "preview_id": "prev_01",
    }))
    .expect("CancelRestoreRequest");
    assert_eq!(cancel_req.preview_id, "prev_01");

    let phrase = confirmation_phrase_for_checksum(&"e".repeat(64));
    let apply_req: ApplyRestoreRequest = serde_json::from_value(json!({
        "preview_id": "prev_01",
        "confirmation": phrase,
    }))
    .expect("ApplyRestoreRequest");
    assert_eq!(apply_req.preview_id, "prev_01");
    assert_eq!(apply_req.confirmation, phrase);

    // Compatible API compatibility check must omit reason (never emit null).
    assert!(
        actual["administration"]["sample_updates_snapshot"]["compatibility"]["api"]
            .get("reason")
            .is_none()
    );

    // Clean DirectoryTotals must omit absent gap/reconciliation fields (skip_serializing_if).
    for field in [
        "reconciliation_reason",
        "gap_at",
        "status_reason",
        "next_attempt_at",
    ] {
        assert!(
            actual["members"]["sample_clean_directory_totals"]
                .get(field)
                .is_none(),
            "clean DirectoryTotals must omit {field}"
        );
    }

    // Verify Members query & request deserializers across every filter, sort, and direction.
    for expected_status in all_member_status_filters() {
        let status_json = serde_json::to_value(expected_status).expect("serialize status filter");
        let status_str = status_json.as_str().expect("member status string");
        for expected_sort in all_member_sorts() {
            let sort_json = serde_json::to_value(expected_sort).expect("serialize member sort");
            let sort_str = sort_json.as_str().expect("member sort string");
            for expected_dir in all_sort_directions() {
                let dir_json = serde_json::to_value(expected_dir).expect("serialize sort dir");
                let dir_str = dir_json.as_str().expect("sort dir string");
                let uri: Uri = format!(
                    "/api/guilds/1/members?q=alice&after=cursor_m1&status={status_str}&sort={sort_str}&dir={dir_str}&include_total=true&from=2026-01-01&to=2026-01-31&limit=25"
                )
                .parse()
                .expect("valid members URI");
                let Query(parsed): Query<MembersQuery> =
                    Query::try_from_uri(&uri).expect("Query<MembersQuery> accepts contract params");
                assert_eq!(parsed.q.as_deref(), Some("alice"));
                assert_eq!(parsed.after.as_deref(), Some("cursor_m1"));
                assert_eq!(parsed.status, Some(expected_status));
                assert_eq!(parsed.sort.as_deref(), Some(sort_str));
                assert_eq!(parsed.dir, Some(expected_dir));
                assert!(parsed.include_total);
                assert_eq!(parsed.joined_from.as_deref(), Some("2026-01-01"));
                assert_eq!(parsed.joined_to.as_deref(), Some("2026-01-31"));
                assert_eq!(parsed.limit, Some(25));
            }
        }
    }
    let hist_uri: Uri = "/api/guilds/1/members/123456789012345678/history?after=cursor_1&limit=20"
        .parse()
        .expect("valid history URI");
    let Query(hist_query): Query<HistoryQuery> =
        Query::try_from_uri(&hist_uri).expect("Query<HistoryQuery>");
    assert_eq!(hist_query.after.as_deref(), Some("cursor_1"));
    assert_eq!(hist_query.limit, Some(20));

    let names_body: MemberNamesBody = serde_json::from_value(json!({
        "user_ids": ["123456789012345678", "9007199254740993"],
    }))
    .expect("MemberNamesBody");
    assert_eq!(
        names_body.user_ids,
        vec![
            "123456789012345678".to_owned(),
            "9007199254740993".to_owned(),
        ]
    );

    let sync_body: SyncActionBody = serde_json::from_value(json!({
        "request_id": "req_sync_1",
        "operation": "reconcile",
    }))
    .expect("SyncActionBody");
    assert_eq!(sync_body.request_id, "req_sync_1");
    assert_eq!(sync_body.operation, MemberSyncOperation::Reconcile);

    // Roundtrip BanRow & BanReasonEdit and verify string snowflakes + query/body deserializers.
    let parsed_ban: BanRow = serde_json::from_value(expected["bans"]["sample_ban"].clone())
        .expect("BanRow deserializes");
    assert_eq!(
        serde_json::to_value(parsed_ban).expect("re-serialize BanRow"),
        expected["bans"]["sample_ban"]
    );
    assert_eq!(
        actual["bans"]["sample_ban"]["guild_id"],
        Value::String("9007199254740993".to_owned())
    );
    assert_eq!(
        actual["bans"]["sample_ban"]["user_id"],
        Value::String("123456789012345678".to_owned())
    );
    assert_eq!(
        actual["bans"]["sample_moderator"]["id"],
        Value::String("234567890123456789".to_owned())
    );
    let parsed_reason_edit: BanReasonEdit =
        serde_json::from_value(expected["bans"]["sample_reason_edit"].clone())
            .expect("BanReasonEdit deserializes");
    assert_eq!(
        serde_json::to_value(parsed_reason_edit).expect("re-serialize BanReasonEdit"),
        expected["bans"]["sample_reason_edit"]
    );

    for expected_sort in all_ban_list_sorts() {
        let sort_json = serde_json::to_value(expected_sort).expect("serialize ban sort");
        let sort_str = sort_json.as_str().expect("ban sort string");
        for expected_status in all_ban_list_statuses() {
            let status_json = serde_json::to_value(expected_status).expect("serialize ban status");
            let status_str = status_json.as_str().expect("ban status string");
            for expected_dir in all_sort_directions() {
                let dir_json = serde_json::to_value(expected_dir).expect("serialize sort dir");
                let dir_str = dir_json.as_str().expect("sort dir string");
                let uri: Uri = format!(
                    "/api/guilds/1/bans?sort={sort_str}&status={status_str}&dir={dir_str}&skip_metadata=true&reason=spam&limit=50"
                )
                .parse()
                .expect("valid bans URI");
                let Query(parsed): Query<BansQuery> =
                    Query::try_from_uri(&uri).expect("Query<BansQuery> accepts contract params");
                assert_eq!(parsed.list.sort, Some(expected_sort));
                assert_eq!(parsed.list.outcome, Some(expected_status));
                assert_eq!(parsed.list.dir, Some(expected_dir));
                assert!(parsed.skip_metadata);
                assert_eq!(parsed.reason.as_deref(), Some("spam"));
                assert_eq!(parsed.limit, Some(50));
            }
        }
    }
    for expected_sort in all_event_list_sorts() {
        let sort_json = serde_json::to_value(expected_sort).expect("serialize event sort");
        let sort_str = sort_json.as_str().expect("event sort string");
        for expected_dir in all_sort_directions() {
            let dir_json = serde_json::to_value(expected_dir).expect("serialize sort dir");
            let dir_str = dir_json.as_str().expect("sort dir string");
            let uri: Uri = format!(
                "/api/guilds/1/events?sort={sort_str}&dir={dir_str}&event=member_ban&user=123456789012345678&limit=25"
            )
            .parse()
            .expect("valid events URI");
            let Query(parsed): Query<EventsQuery> =
                Query::try_from_uri(&uri).expect("Query<EventsQuery> accepts contract params");
            assert_eq!(parsed.list.sort, Some(expected_sort));
            assert_eq!(parsed.list.dir, Some(expected_dir));
            assert_eq!(parsed.event.as_deref(), Some("member_ban"));
            assert_eq!(parsed.user, Some(123_456_789_012_345_678));
            assert_eq!(parsed.limit, Some(25));
        }
    }

    let ban_body: BanBody = serde_json::from_value(json!({
        "request_id": "req_ban_1",
        "user_id": "123456789012345678",
        "reason": "Repeated spam",
        "delete_message_days": 3,
        "duration_minutes": 1440,
    }))
    .expect("BanBody");
    assert_eq!(ban_body.request_id, "req_ban_1");
    assert_eq!(ban_body.user_id, 123_456_789_012_345_678);
    assert_eq!(ban_body.reason.as_deref(), Some("Repeated spam"));
    assert_eq!(ban_body.delete_message_days, 3);
    assert_eq!(ban_body.duration_minutes, Some(1440));

    let ban_reason_body: BanReasonBody = serde_json::from_value(json!({
        "reason": "Updated moderation reason",
    }))
    .expect("BanReasonBody");
    assert_eq!(ban_reason_body.reason, "Updated moderation reason");

    // Roundtrip EventRow and verify string snowflakes.
    let parsed_event: EventRow = serde_json::from_value(expected["audit"]["sample_event"].clone())
        .expect("EventRow deserializes");
    assert_eq!(
        serde_json::to_value(parsed_event).expect("re-serialize EventRow"),
        expected["audit"]["sample_event"]
    );
    assert_eq!(
        actual["audit"]["sample_event"]["guild_id"],
        Value::String("9007199254740993".to_owned())
    );
    assert_eq!(
        actual["audit"]["sample_event"]["user_id"],
        Value::String("123456789012345678".to_owned())
    );
    assert_eq!(
        actual["audit"]["sample_event"]["actor_id"],
        Value::String("234567890123456789".to_owned())
    );

    // Roundtrip BunnyCdnUsage & BunnyCpuAverages and verify skip_serializing_if omissions.
    let parsed_cdn_usage: BunnyCdnUsage =
        serde_json::from_value(expected["bunny_costs"]["sample_configured"]["cdn_usage"].clone())
            .expect("BunnyCdnUsage deserializes");
    assert_eq!(
        serde_json::to_value(parsed_cdn_usage).expect("re-serialize BunnyCdnUsage"),
        expected["bunny_costs"]["sample_configured"]["cdn_usage"]
    );
    let parsed_cpu_avg: BunnyCpuAverages = serde_json::from_value(
        expected["bunny_costs"]["sample_configured"]["magic_cpu_hourly_averages"].clone(),
    )
    .expect("BunnyCpuAverages deserializes");
    assert_eq!(
        serde_json::to_value(parsed_cpu_avg).expect("re-serialize BunnyCpuAverages"),
        expected["bunny_costs"]["sample_configured"]["magic_cpu_hourly_averages"]
    );
    assert!(
        actual["bunny_costs"]["sample_configured"]["magic_containers"]
            .get("projection_partial")
            .is_none(),
        "false projection_partial must stay omitted"
    );
    assert_eq!(
        actual["bunny_costs"]["sample_configured"]["database"]["projection_partial"],
        Value::Bool(true)
    );
    assert!(
        actual["bunny_costs"]["sample_configured"]["history"][0]["magic_containers"]
            .get("resource_changed")
            .is_none(),
        "false resource_changed must stay omitted"
    );
    assert!(
        actual["bunny_costs"]["sample_configured"]["history"][1]
            .get("cdn")
            .is_none(),
        "None historical cdn must stay omitted"
    );

    // Session & access-role request/query deserialization and omission checks.
    assert!(
        actual["session"]["sample_access_roles"]
            .get("case_delete_roles")
            .is_some()
    );
    assert!(
        actual["session"]["sample_access_roles_without_delete"]
            .get("case_delete_roles")
            .is_none(),
        "None case_delete_roles must stay omitted"
    );
    let fixture_access_body: AccessRolesBody =
        serde_json::from_value(expected["session"]["sample_access_roles_body"].clone())
            .expect("fixture AccessRolesBody");
    assert_eq!(fixture_access_body.revision, "rev_access_01");
    assert_eq!(
        fixture_access_body.roles,
        vec![AccessRoleWire {
            role_id: "345678901234567890".to_owned(),
            level: AccessLevel::Settings,
        }]
    );
    for expected_level in all_access_levels() {
        let level_json = serde_json::to_value(expected_level).expect("serialize AccessLevel");
        let parsed_body: AccessRolesBody = serde_json::from_value(json!({
            "roles": [{ "role_id": "345678901234567890", "level": level_json }],
            "revision": "rev_access_01",
        }))
        .expect("AccessRolesBody accepts every AccessLevel");
        assert_eq!(parsed_body.revision, "rev_access_01");
        assert_eq!(
            parsed_body.roles,
            vec![AccessRoleWire {
                role_id: "345678901234567890".to_owned(),
                level: expected_level,
            }]
        );
    }
    let access_uri: Uri = "/api/guilds/1/access-roles?include_case_delete_roles=true"
        .parse()
        .expect("valid access-roles URI");
    let Query(parsed_access_read): Query<AccessRolesRead> =
        Query::try_from_uri(&access_uri).expect("AccessRolesRead");
    assert!(parsed_access_read.include_case_delete_roles);
    let default_access_uri: Uri = "/api/guilds/1/access-roles"
        .parse()
        .expect("valid default access-roles URI");
    let Query(default_access_read): Query<AccessRolesRead> =
        Query::try_from_uri(&default_access_uri).expect("default AccessRolesRead");
    assert!(!default_access_read.include_case_delete_roles);

    // Enrollment & server-admin request deserializers, error-code roundtrips, and string snowflakes.
    for expected_decision in all_admin_reviews() {
        let decision_json = serde_json::to_value(expected_decision).expect("serialize AdminReview");
        let parsed: AdminReview =
            serde_json::from_value(decision_json).expect("AdminReview deserializes");
        assert_eq!(parsed, expected_decision);
    }
    for error in all_server_admin_errors() {
        assert_eq!(ServerAdminError::from_code(error.code()), Some(error));
    }
    let req_bodies = &expected["enrollments"]["sample_request_bodies"];
    let grant_body: GrantBody =
        serde_json::from_value(req_bodies["grant"].clone()).expect("GrantBody");
    assert_eq!(grant_body.user_id, "9007199254740993");
    let grant_rev: GrantRevision =
        serde_json::from_value(req_bodies["grant_revision"].clone()).expect("GrantRevision");
    assert_eq!(grant_rev.grant_id, "0123456789abcdef0123456789abcdef");
    let req_rev: RequestRevision =
        serde_json::from_value(req_bodies["request_revision"].clone()).expect("RequestRevision");
    assert_eq!(req_rev.request_id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let submission: EnrollmentSubmission =
        serde_json::from_value(req_bodies["submission"].clone()).expect("EnrollmentSubmission");
    assert_eq!(
        submission.grant_id.as_deref(),
        Some("0123456789abcdef0123456789abcdef")
    );
    let empty_submission: EnrollmentSubmission =
        serde_json::from_value(json!({})).expect("empty EnrollmentSubmission");
    assert_eq!(empty_submission.grant_id, None);
    let remove_body: RemoveEnrollmentBody =
        serde_json::from_value(req_bodies["remove"].clone()).expect("RemoveEnrollmentBody");
    assert_eq!(
        remove_body.enrollment_id,
        "cccccccccccccccccccccccccccccccc"
    );
    assert_eq!(
        remove_body.request_id.as_deref(),
        Some("dddddddddddddddddddddddddddddddd")
    );
    let limit_body: SetLimitBody =
        serde_json::from_value(req_bodies["set_limit"].clone()).expect("SetLimitBody");
    assert_eq!(limit_body.grant_id, "0123456789abcdef0123456789abcdef");
    assert_eq!(limit_body.server_limit, 5);
    let revoke_guild_body: RevokeGuildBody =
        serde_json::from_value(req_bodies["revoke_guild"].clone()).expect("RevokeGuildBody");
    assert_eq!(
        revoke_guild_body.grant_id,
        "0123456789abcdef0123456789abcdef"
    );
    assert_eq!(
        revoke_guild_body.request_id,
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    );
    assert_eq!(
        actual["enrollments"]["sample_admins_list"]["admins"][0]["user_id"],
        Value::String("9007199254740993".to_owned())
    );
    assert_eq!(
        actual["enrollments"]["sample_admins_list"]["admins"][0]["grant_id"],
        Value::String("0123456789abcdef0123456789abcdef".to_owned())
    );
    assert_eq!(
        actual["enrollments"]["sample_review_queue"]["admin_requests"][0]["origin_guild_id"],
        Value::String("123456789012345678".to_owned())
    );

    // System ops request-body deserializers, string snowflakes, and server_names omissions/roundtrips.
    let sys_bodies = &expected["system_ops"]["sample_system_admin_bodies"];
    let sys_grant: SystemAdminGrantBody =
        serde_json::from_value(sys_bodies["grant"].clone()).expect("SystemAdminGrantBody");
    assert_eq!(sys_grant.user_id, "9007199254740993");
    let sys_revoke: SystemAdminRevokeBody =
        serde_json::from_value(sys_bodies["revoke"].clone()).expect("SystemAdminRevokeBody");
    assert_eq!(sys_revoke.grant_id, "0123456789abcdef0123456789abcdef");

    let log_bodies = &expected["system_ops"]["sample_system_log_bodies"];
    let log_set: SaveDestination =
        serde_json::from_value(log_bodies["set"].clone()).expect("SaveDestination set");
    assert_eq!(log_set.enrollment_id, "enr_01");
    assert_eq!(
        parse_channel_id(log_set.channel_id)
            .map_err(|e| e.0)
            .expect("valid string channel_id"),
        Some(345_678_901_234_567_890)
    );
    let log_clear: SaveDestination =
        serde_json::from_value(log_bodies["clear"].clone()).expect("SaveDestination clear");
    assert_eq!(log_clear.enrollment_id, "enr_01");
    assert_eq!(
        parse_channel_id(log_clear.channel_id)
            .map_err(|e| e.0)
            .expect("null channel_id clears destination"),
        None
    );
    assert!(
        parse_channel_id(json!(345_678_901_234_567_890_i64)).is_err(),
        "SaveDestination handler must reject non-string channel_id"
    );
    assert!(
        parse_channel_id(json!(true)).is_err(),
        "SaveDestination handler must reject boolean channel_id"
    );
    assert!(
        serde_json::from_value::<SaveDestination>(json!({ "enrollment_id": "enr_01" })).is_err(),
        "SaveDestination must require an explicit channel_id"
    );

    let launch_body: LaunchBody =
        serde_json::from_value(expected["system_ops"]["sample_preview_launch_body"].clone())
            .expect("LaunchBody");
    assert_eq!(launch_body.guild_id, "123456789012345678");
    assert_eq!(launch_body.profile.as_deref(), Some("moderator"));
    for expected_profile in all_preview_profiles() {
        let profile_json =
            serde_json::to_value(expected_profile).expect("serialize PreviewProfile");
        let profile_str = profile_json.as_str().expect("PreviewProfile string");
        assert_eq!(
            PreviewProfile::parse(profile_str)
                .map(|p| serde_json::to_value(p).expect("re-serialize PreviewProfile")),
            Some(profile_json)
        );
    }
    assert!(
        PreviewProfile::parse("unknown_profile").is_none(),
        "PreviewProfile::parse must reject unsupported profiles"
    );

    assert_eq!(
        actual["system_ops"]["sample_system_admins"]["admins"][0]["user_id"],
        Value::String("9007199254740993".to_owned())
    );
    assert_eq!(
        actual["system_ops"]["sample_system_log_destinations"]["destinations"][0]["guild_id"],
        Value::String("9007199254740993".to_owned())
    );
    assert_eq!(
        actual["system_ops"]["sample_system_log_destinations"]["destinations"][0]["enrollment"]["joined_at_ns"],
        Value::String("1740000000000000000".to_owned())
    );

    assert!(
        actual["server_names"]["sample_empty_names"]
            .get("onboarding_trap")
            .is_none(),
        "None onboarding_trap must stay omitted"
    );
    assert!(
        actual["server_names"]["sample_empty_names"]
            .get("observed_at_ms")
            .is_none(),
        "None observed_at_ms must stay omitted"
    );
    let empty_trap_json = serde_json::to_value(OnboardingTrapSetup {
        bot_can_kick: None,
        roles_at_or_above_bot: Vec::new(),
        roles_with_grants: Vec::new(),
        roles_with_member_grants: Vec::new(),
    })
    .expect("serialize empty OnboardingTrapSetup");
    assert!(
        empty_trap_json.get("roles_with_member_grants").is_none(),
        "empty roles_with_member_grants must stay omitted"
    );
    let mut sample_names_obj = expected["server_names"]["sample_names"]
        .as_object()
        .expect("sample_names object")
        .clone();
    sample_names_obj.remove("media_preset_channel_kinds");
    let roundtripped_names: ServerNames =
        serde_json::from_value(Value::Object(sample_names_obj)).expect("ServerNames roundtrip");
    assert_eq!(roundtripped_names.roles.len(), 1);
    assert_eq!(roundtripped_names.channels.len(), 1);

    assert!(
        actual["platform_analytics"]["sample_analytics_without_members"]
            .get("members")
            .is_none(),
        "None members on PlatformAnalyticsResponse must stay omitted"
    );
    assert!(
        actual["platform_analytics"]["sample_analytics_with_members"]
            .get("members")
            .is_some(),
        "Some members on PlatformAnalyticsResponse must be serialized"
    );
    let platform_uri: Uri = "/api/platform/analytics?days=30&include_members=false"
        .parse()
        .expect("valid platform analytics URI");
    let Query(platform_query): Query<PlatformQuery> = Query::try_from_uri(&platform_uri)
        .expect("Query<PlatformQuery> accepts days and include_members");
    assert_eq!(platform_query.days, Some(30));
    assert_eq!(platform_query.include_members, Some(false));
    let leave_body: LeaveBody = serde_json::from_value(json!({ "request_id": "req_leave_01" }))
        .expect("LeaveBody deserializes");
    assert_eq!(leave_body.request_id, "req_leave_01");
    assert!(
        serde_json::from_value::<LeaveBody>(json!({ "request_id": "req_leave_01", "extra": 1 }))
            .is_err(),
        "LeaveBody must reject unknown fields"
    );
    assert_eq!(
        actual["system_ops"]["sample_directory_overview"]["servers"][0]["guild_id"],
        Value::String("9007199254740993".to_owned())
    );
    assert_eq!(
        actual["system_ops"]["sample_directory_overview"]["servers"][0]["joined_at_ns"],
        Value::String("1740000000000000000".to_owned())
    );
    assert_eq!(
        actual["system_ops"]["sample_legal"]["operator_name"],
        Value::String("Example Ops".to_owned())
    );
    assert_eq!(
        actual["system_ops"]["sample_legal"]["deletion_instructions"],
        Value::Null
    );

    // Cases & deletions response invariants and request-body deserializers.
    assert!(
        actual["cases"]["sample_history_response"]["history"][0]["entry"]
            .get("actor_removed")
            .is_none(),
        "false actor_removed must stay omitted"
    );
    assert_eq!(
        actual["cases"]["sample_history_response"]["history"][3]["entry"]["actor_removed"],
        Value::Bool(true)
    );
    let remove_case: RemoveCaseResponse =
        serde_json::from_value(expected["cases"]["sample_remove_response"].clone())
            .expect("RemoveCaseResponse deserializes");
    assert!(remove_case.removed);
    assert!(remove_case.cleanup_pending);
    assert!(!remove_case.discord_action_reversed);

    let note_body: NoteBody = serde_json::from_value(json!({
        "entry_id": "entry_01",
        "text": "Investigated by moderator",
    }))
    .expect("NoteBody deserializes");
    assert_eq!(note_body.entry_id, "entry_01");
    assert_eq!(note_body.text, "Investigated by moderator");

    let delete_roles_body: CaseDeleteRolesBody = serde_json::from_value(json!({
        "roles": ["678901234567890123"],
        "revision": "rev_case_del_01",
    }))
    .expect("CaseDeleteRolesBody deserializes");
    assert_eq!(
        delete_roles_body.roles,
        vec!["678901234567890123".to_owned()]
    );
    assert_eq!(delete_roles_body.revision, "rev_case_del_01");

    let case_detail_uri: Uri = "/api/guilds/1/cases/c1/history?after=seq_1&limit=25"
        .parse()
        .expect("valid case detail URI");
    let Query(case_detail_page): Query<CaseDetailPage> =
        Query::try_from_uri(&case_detail_uri).expect("Query<CaseDetailPage> parses");
    assert_eq!(case_detail_page.after.as_deref(), Some("seq_1"));
    assert_eq!(case_detail_page.limit, Some(25));

    let create_body: CreateBody = serde_json::from_value(json!({
        "subject_id": "123456789012345678",
    }))
    .expect("CreateBody deserializes");
    assert_eq!(create_body.subject_id, "123456789012345678");
    assert!(
        serde_json::from_value::<CreateBody>(json!({
            "subject_id": "123456789012345678",
            "extra": true,
        }))
        .is_err(),
        "CreateBody must reject unknown fields"
    );

    let owner_confirm: OwnerConfirmBody = serde_json::from_value(json!({
        "guilds": ["123456789012345678"],
        "subject_id": "9007199254740993",
    }))
    .expect("OwnerConfirmBody deserializes");
    assert_eq!(owner_confirm.guilds, vec!["123456789012345678".to_owned()]);
    assert_eq!(owner_confirm.subject_id, "9007199254740993");
    assert!(
        serde_json::from_value::<OwnerConfirmBody>(json!({
            "guilds": ["123456789012345678"],
            "subject_id": "9007199254740993",
            "extra": 1,
        }))
        .is_err(),
        "OwnerConfirmBody must reject unknown fields"
    );

    assert!(
        actual["deletions"]["sample_owner_create_responses"][0]["guilds"][2]
            .get("code")
            .is_none(),
        "None code on OwnerGuildOutcome::Err must stay omitted"
    );
    assert!(
        actual["deletions"]["sample_owner_create_responses"][0]["guilds"][2]
            .get("request_id")
            .is_none(),
        "None request_id on OwnerGuildOutcome::Err must stay omitted"
    );

    // Core guild api.rs wire invariants (skip_serializing_if + string snowflakes).
    assert!(
        actual["config"]["sample_guild_config"]["settings_override"]
            .get("bot_name")
            .is_none(),
        "None bot_name on SettingsOverrideWire must stay omitted"
    );
    assert!(
        actual["config"]["sample_guild_config"]["badwords"][0]
            .get("error")
            .is_none(),
        "None error on valid BadwordView must stay omitted"
    );
    assert_eq!(
        actual["config"]["sample_guild_config"]["badwords"][0]["guild_id"],
        Value::String("9007199254740993".to_owned())
    );
    assert_eq!(
        actual["config"]["sample_guild_config"]["known_spam"][0]["id"],
        Value::String("9007199254740995".to_owned())
    );
    assert_eq!(
        actual["config"]["sample_guild_config"]["known_spam"][0]["guild_id"],
        Value::String("9007199254740993".to_owned())
    );
    assert!(
        actual["config"]["sample_rule_mutation_responses"][1]
            .get("config_patch")
            .is_none(),
        "None config_patch on RuleMutationResponse must stay omitted"
    );
    assert!(
        actual["config"]["sample_guild_stats_responses"][1]
            .get("cases")
            .is_none(),
        "None cases on GuildStatsResponse must stay omitted"
    );
    assert_eq!(
        actual["config"]["sample_guild_analytics_response"]["moderators"][0]["moderator_id"],
        Value::String("9007199254740993".to_owned())
    );
    assert!(
        actual["config"]["sample_guild_analytics_response"]["moderators"][1]
            .get("name")
            .is_none(),
        "None name on GuildAnalyticsModerator must stay omitted"
    );
}
