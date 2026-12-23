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
use super::discovery::{DiscoveryCheck, DiscoveryFailureReason, MeDiscoveryFailureWire};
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
    EnrollmentReviewResponse, EnrollmentSubmission, EnrollmentsResponse, GrantBody, GrantRevision,
    InstallUrlResponse, ManagedGuildRole, ManagedServerWire, RemoveEnrollmentBody, RequestRevision,
    RevokeGuildBody, ServerAdminsListResponse, SetLimitBody,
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
    CaseSummary, DeletionOrigin, DeletionRequest, DeletionState, DirectoryCoverage,
    DirectoryTotals, ErasureCounts, ErasurePreview, MEMBER_SYNC_STATES, MemberHistoryEntry,
    MemberHistoryPage, MemberProfile, MemberSort, MemberStatusFilter, MemberSyncPhase,
    MemberSyncStatus, OnboardingTrapSetup, SERVER_CHANNEL_KINDS, ServerChannelName, ServerNames,
    ServerRoleName, TextEvidence, VerificationMethod,
};
use crate::db::{
    ANALYTICS_RANGES, AUDIT_EXTRA_EVENT_TYPES, AnalyticsPoint, BOT_ACTION_STATES,
    BackupAuditAction, BackupAuditEntry, BackupAuditOutcome, BadwordView, BanListModerator,
    BanListSort, BanListStatus, BanReasonEdit, BanRow, BootMismatchExpected, BootMismatchRecord,
    BotAction, CapacityRuntimeStatus, ComponentObservation, ComponentRelease, ComponentUpdate,
    CoreErasurePreview, EventListSort, EventRow, GuildActivityTotals, GuildEnrollment,
    KnownBadImage, LauncherCompatibility, LogFilter, ManagedServerAdmin, ManagedServerStatus,
    NicknameReconcileState, NicknameReconcileStatus, OwnerServerRow, PlatformAnalytics,
    PreviousTotals, RankedCount, ServerAdminError, ServerAdminGrant, ServerAdminRequest,
    ServerEnrollmentRemoval, ServerEnrollmentRequest, ServerEnrollmentReviewQueue,
    ServerEnrollmentStatus, ServiceUpgrade, Stats, SystemAdminGrant, SystemLogDestinationRow,
    UPDATE_CADENCES, UPDATE_CHANNELS, UPDATE_COMPONENTS, UpgradeCompatibility, UpgradePhase,
    UpgradeService,
};
use axum::extract::Query;
use axum::http::Uri;
use axum::response::IntoResponse;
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
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::BTreeMap;

const ID_ADMIN: i64 = 9_007_199_254_740_993;
const ID_GUILD: i64 = 123_456_789_012_345_678;
const ID_USER: i64 = 234_567_890_123_456_789;
const ID_CHAN: i64 = 345_678_901_234_567_890;
const ID_ADMIN_U64: u64 = 9_007_199_254_740_993;
const ID_GUILD_U64: u64 = 123_456_789_012_345_678;
const ID_ADMIN_S: &str = "9007199254740993";
const ID_GUILD_S: &str = "123456789012345678";
const ID_USER_S: &str = "234567890123456789";
const ID_CHAN_S: &str = "345678901234567890";
const ID_MSG_S: &str = "456789012345678901";
const ID_ATT_S: &str = "567890123456789012";
const ID_ROLE_S: &str = "678901234567890123";
const HEX_01: &str = "0123456789abcdef0123456789abcdef";
const HEX_FE: &str = "fedcba9876543210fedcba9876543210";
const NOW_MS: i64 = 1_740_000_010_000;
const NOW_SECS: i64 = 1_740_000_010;
const TS_DAY: &str = "2026-02-20T00:00:00Z";

fn rep(ch: &str, n: usize) -> String {
    ch.repeat(n)
}

fn sha256(ch: &str) -> String {
    format!("sha256:{}", ch.repeat(64))
}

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

/// Exhaustively enumerate unit variants of a wire enum (no wildcard arm).
macro_rules! enum_chain {
    (@step $ty:path, $first:ident, [$($arms:tt)*], $cur:ident, $next:ident $(, $rest:ident)*) => {
        enum_chain!(
            @step $ty, $first,
            [$($arms)* <$ty>::$cur => Some(<$ty>::$next),],
            $next $(, $rest)*
        )
    };
    (@step $ty:path, $first:ident, [$($arms:tt)*], $last:ident) => {
        collect_chain(<$ty>::$first, |v| match v {
            $($arms)*
            <$ty>::$last => None,
        })
    };
    ($ty:path: $first:ident $(, $rest:ident)* $(,)?) => {
        enum_chain!(@step $ty, $first, [], $first $(, $rest)*)
    };
}

/// Exhaustively enumerate payload-carrying variants of a wire enum (no wildcard arm).
macro_rules! variant_chain {
    (@step $first:expr, [$($arms:tt)*], $cur:pat, $next_pat:pat => $next_val:expr $(, $rest_pat:pat => $rest_val:expr)*) => {
        variant_chain!(
            @step $first,
            [$($arms)* $cur => Some($next_val),],
            $next_pat $(, $rest_pat => $rest_val)*
        )
    };
    (@step $first:expr, [$($arms:tt)*], $last:pat) => {
        collect_chain($first, |v| match v {
            $($arms)*
            $last => None,
        })
    };
    ($first_pat:pat => $first_val:expr $(, $rest_pat:pat => $rest_val:expr)* $(,)?) => {
        variant_chain!(@step $first_val, [], $first_pat $(, $rest_pat => $rest_val)*)
    };
}

/// Compile-time struct field exhaustiveness guard (no `..` wildcard): adding or
/// removing any field on `$ty` fails compilation even when `#[serde(default)]`
/// and `skip_serializing_if` are present.
macro_rules! assert_fields {
    ($val:expr, $ty:path: $($field:ident),+ $(,)?) => {{
        let $ty { $($field: _,)+ } = $val;
    }};
}

/// Deserialize a checked-in contract fixture value into `$ty` and enforce
/// compile-time field exhaustiveness in one step.
macro_rules! fixture_checked {
    ($expected:expr, $path:expr, $ty:path: $($field:ident),+ $(,)?) => {{
        let val: $ty = from_fixture($expected, $path);
        assert_fields!(&val, $ty: $($field),+);
        val
    }};
}

fn ptr<'a>(root: &'a Value, path: &str) -> &'a Value {
    root.pointer(path)
        .unwrap_or_else(|| panic!("missing contract fixture path {path}"))
}

fn ptr_arr<'a>(root: &'a Value, path: &str) -> &'a [Value] {
    ptr(root, path)
        .as_array()
        .unwrap_or_else(|| panic!("expected array at {path}"))
}

fn parse_json<T: DeserializeOwned>(val: Value) -> T {
    serde_json::from_value(val)
        .unwrap_or_else(|e| panic!("deserialize {} failed: {e}", std::any::type_name::<T>()))
}

fn from_fixture<T: DeserializeOwned>(expected: &Value, path: &str) -> T {
    parse_json(ptr(expected, path).clone())
}

fn parse_query<T: DeserializeOwned>(uri: &str) -> T {
    let parsed: Uri = uri
        .parse()
        .unwrap_or_else(|e| panic!("invalid URI {uri}: {e}"));
    Query::<T>::try_from_uri(&parsed)
        .unwrap_or_else(|e| panic!("Query<{}> rejected {uri}: {e}", std::any::type_name::<T>()))
        .0
}

fn assert_array_roundtrip<T: Serialize + DeserializeOwned>(root: &Value, path: &str) {
    for (idx, item) in ptr_arr(root, path).iter().enumerate() {
        let parsed: T = parse_json(item.clone());
        assert_eq!(
            serde_json::to_value(parsed).expect("re-serialize"),
            *item,
            "roundtrip mismatch at {path}[{idx}]"
        );
    }
}

fn assert_rejects_json<T: DeserializeOwned>(val: Value, label: &str) {
    assert!(
        serde_json::from_value::<T>(val).is_err(),
        "{} must reject {label}",
        std::any::type_name::<T>()
    );
}

fn enum_str<T: Serialize>(value: T) -> String {
    serde_json::to_value(value)
        .expect("serialize enum")
        .as_str()
        .expect("enum string")
        .to_owned()
}

fn sort_directions() -> Vec<SortDirection> {
    enum_chain!(SortDirection: Asc, Desc)
}

fn member_status_filters() -> Vec<MemberStatusFilter> {
    enum_chain!(MemberStatusFilter: Current, Banned, PreviouslyBanned, All)
}

fn member_sorts() -> Vec<MemberSort> {
    enum_chain!(MemberSort: Name, UserId, Joined, Status)
}

fn ban_list_sorts() -> Vec<BanListSort> {
    enum_chain!(BanListSort: Subject, Id, Reason, Actor, Date, Status)
}

fn ban_list_statuses() -> Vec<BanListStatus> {
    enum_chain!(BanListStatus: Active, Unbanned)
}

fn event_list_sorts() -> Vec<EventListSort> {
    enum_chain!(EventListSort: Date, Event, User, Actor)
}

fn access_levels() -> Vec<AccessLevel> {
    enum_chain!(AccessLevel: Dashboard, Moderator, Settings)
}

fn preview_profiles() -> Vec<PreviewProfile> {
    enum_chain!(PreviewProfile: Administrator, Moderator, Settings, Member)
}

fn admin_reviews() -> Vec<AdminReview> {
    enum_chain!(AdminReview: Approve, Deny)
}

fn server_admin_errors() -> Vec<ServerAdminError> {
    enum_chain!(
        ServerAdminError: GrantRequired, Changed, GuildInUse, Limit,
        AwaitingMembership, ApprovalRequired, RateLimited
    )
}

fn owner_ok<T>(guild_id: &str, ok: T) -> OwnerGuildOutcome<T> {
    OwnerGuildOutcome::Ok {
        guild_id: guild_id.into(),
        ok: Box::new(ok),
    }
}

fn owner_err<T>(
    guild_id: &str,
    error: &str,
    code: Option<&'static str>,
    request_id: Option<&str>,
) -> OwnerGuildOutcome<T> {
    OwnerGuildOutcome::Err {
        guild_id: guild_id.into(),
        error: error.into(),
        code,
        request_id: request_id.map(str::to_owned),
    }
}

fn enrollment_req(
    guild_id: i64,
    request_id: String,
    guild_name: &str,
    status: ServerEnrollmentStatus,
    needs_install: bool,
) -> ServerEnrollmentRequest {
    ServerEnrollmentRequest {
        guild_id,
        user_id: ID_ADMIN,
        request_id,
        guild_name: guild_name.into(),
        status,
        needs_install,
        needs_admin_approval: false,
    }
}

fn bunny_current(
    status: bunny_costs::CurrentStatus,
    configured_resources: usize,
    month_to_date_usd: f64,
    projected_usd: f64,
    projection_partial: bool,
    partial: bool,
) -> bunny_costs::Current {
    bunny_costs::Current {
        status,
        configured_resources,
        month_to_date_usd: Some(month_to_date_usd),
        projected_usd: Some(projected_usd),
        projection_partial,
        last_updated_secs: Some(NOW_SECS - 600),
        partial,
    }
}

fn bunny_hist(
    usd: f64,
    partial: bool,
    egress_rate_unknown: bool,
    resource_changed: bool,
) -> Option<bunny_costs::HistoricalCost> {
    Some(bunny_costs::HistoricalCost {
        usd: Some(usd),
        partial,
        egress_rate_unknown,
        resource_changed,
    })
}

fn dir_totals(
    coverage: DirectoryCoverage,
    reconciliation_reason: Option<&str>,
    gap_at: Option<i64>,
    status_reason: Option<&str>,
    next_attempt_at: Option<i64>,
) -> DirectoryTotals {
    DirectoryTotals {
        current: 120,
        banned: 3,
        known: 125,
        coverage,
        reconciliation_reason: reconciliation_reason.map(str::to_owned),
        gap_at,
        status_reason: status_reason.map(str::to_owned),
        next_attempt_at,
    }
}

fn minimal_db_usage(allocated_bytes: u64) -> DatabaseUsage {
    DatabaseUsage {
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
    }
}

fn measured_usage(
    id: &str,
    kind: usage::DatabaseKind,
    policy: Option<StorePolicy>,
    sample: Option<DatabaseUsage>,
    stale: bool,
    err: Option<&'static str>,
    growth_paused: bool,
) -> usage::UsageRecord {
    usage::measured_at(
        usage::UsageTarget {
            id: id.into(),
            kind,
            policy: policy.map(usage::policy),
        },
        sample,
        stale,
        err,
        Some(CapacityRuntimeStatus {
            growth_paused,
            startup_deferred: false,
            reason: None,
        }),
        NOW_MS,
    )
}

fn sample_names_map() -> BTreeMap<String, DirectoryNameEntry> {
    BTreeMap::from([
        (
            ID_GUILD_S.into(),
            DirectoryNameEntry {
                display_name: "Alice".into(),
                username: Some("alice".into()),
            },
        ),
        (
            ID_ADMIN_S.into(),
            DirectoryNameEntry {
                display_name: "Moderator".into(),
                username: None,
            },
        ),
    ])
}

async fn save_error_wire(error: save::SaveError) -> Value {
    let response = ApiError(error.into()).into_response();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024)
        .await
        .expect("read ApiError response body");
    let body: Value = serde_json::from_slice(&bytes).expect("parse ApiError JSON");
    json!({ "status": status, "body": body })
}

fn build_deletions_fixture(expected: &Value) -> Value {
    let complete_request = fixture_checked!(
        expected, "/deletions/sample_complete_request",
        DeletionRequest: request_id, origin, state, subject_id, created_by, created_at_ms,
        verified_by, verified_at_ms, verification, confirmed_by, confirmed_at_ms, attempts,
        attention, result, updated_at_ms, completed_at_ms, expires_at_ms
    );
    let active_request: DeletionRequest =
        from_fixture(expected, "/deletions/sample_active_request");
    assert_fields!(
        &complete_request.result,
        ErasureCounts: directory_entries, message_snapshots, cases_redacted, history_entries,
        evidence_items, audit_records, core_records, retained_active_bans
    );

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
    let preview_response = DeletionPreviewResponse {
        subject_id: ID_GUILD_S.into(),
        guild: sample_preview.clone(),
        core: CoreErasurePreview {
            warnings: 2,
            bans: 1,
            audit_log_entries: 4,
            active_bans: 1,
        },
    };
    let retention = deletions::retention();
    let req_id = active_request.request_id.as_str();
    let err_plain = owner_err(ID_CHAN_S, "guild database unavailable", None, None);
    let owner_create_responses = variant_chain!(
        OwnerCreateResponse::Created { .. } => OwnerCreateResponse::Created {
            request_id: req_id.into(),
            guilds: vec![
                owner_ok(ID_GUILD_S, active_request.clone()),
                owner_err(
                    ID_USER_S,
                    "An active deletion request already exists for this account.",
                    Some("deletion_request_active"),
                    Some(HEX_01),
                ),
                err_plain.clone(),
            ],
        },
        OwnerCreateResponse::Unreadable { .. } => OwnerCreateResponse::Unreadable {
            error: "Some guild databases could not be inspected.".into(),
            code: "deletion_owner_stores_unreadable",
            request_id: req_id.into(),
            written: false,
            existing_guilds: vec![ID_GUILD_S.into()],
            guilds: vec![err_plain.clone()],
        },
    );

    json!({
        "origins": enum_chain!(DeletionOrigin: Guild, Operator),
        "states": enum_chain!(DeletionState: Verifying, Verified, Queued, Attention, Complete),
        "verification_methods": enum_chain!(
            VerificationMethod: DiscordDm, ServerMessage, SignedInTicket, OtherChannel
        ),
        "sample_complete_request": complete_request,
        "sample_active_request": active_request,
        "sample_preview": sample_preview,
        "sample_guild_list_response": GuildDeletionListResponse {
            enrollment_id: "enr_01".into(),
            requests: vec![complete_request.clone(), active_request.clone()],
            retention: retention.clone(),
        },
        "sample_request_response": DeletionRequestResponse {
            request: active_request.clone(),
        },
        "sample_step_responses": vec![
            DeletionStepResponse { request: Some(active_request.clone()) },
            DeletionStepResponse { request: None },
        ],
        "sample_preview_response": preview_response,
        "sample_owner_list_response": OwnerDeletionListResponse {
            requests: vec![OwnerGroupedDeletionRequest {
                request_id: req_id.into(),
                guilds: vec![OwnerGuildDeletionRequest {
                    guild_id: ID_GUILD_S.into(),
                    request: active_request.clone(),
                }],
                recovery_open: true,
            }],
            hosted_guilds: vec![HostedGuildInfo {
                guild_id: ID_GUILD_S.into(),
                joined_at_ms: 1_739_000_000_000,
            }],
            unavailable_guilds: vec![ID_USER_S.into()],
            retention,
        },
        "sample_owner_create_responses": owner_create_responses,
        "sample_owner_step_response": OwnerGuildsResponse {
            request_id: req_id.into(),
            guilds: vec![
                owner_ok(ID_GUILD_S, Some(active_request.clone())),
                owner_ok(ID_USER_S, None),
                owner_err(ID_CHAN_S, "guild database unavailable", None, None),
            ],
        },
        "sample_owner_preview_response": OwnerGuildsResponse {
            request_id: req_id.into(),
            guilds: vec![
                owner_ok(ID_GUILD_S, preview_response),
                owner_err(
                    ID_CHAN_S,
                    "guild database unavailable",
                    Some("deletion_store_unavailable"),
                    None,
                ),
            ],
        },
    })
}

fn build_resources_fixture() -> Value {
    let available = ProcessStatus {
        sampled_at_ms: Some(NOW_MS - 4_000),
        interval_ms: 5_000,
        info: ProcessInfo {
            version: "0.2.5".into(),
            commit: Some("abcdef1".into()),
            started_at_ms: NOW_MS - 600_000,
            pod: Some("api-1".into()),
            region: Some("us-east".into()),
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
            kind: "tmp".into(),
            path: Some("/tmp".into()),
            bytes: Some(4_096),
            limit_bytes: Some(1_073_741_824),
            complete: true,
            reason: None,
        }],
        gauges: BTreeMap::from([("active_sessions".into(), 3)]),
    };
    let stale = ProcessStatus {
        sampled_at_ms: Some(NOW_MS - 60_000),
        info: ProcessInfo {
            commit: None,
            pod: None,
            region: None,
            cpu_limit: Some(CpuLimit::Unlimited),
            schedulable_cpus: Some(4),
            ..available.info.clone()
        },
        cpu_tenths: Some(125),
        memory: Some(MemoryUse {
            program_bytes: 67_108_864,
            limit: MemoryLimit::Unlimited,
            source: MemorySource::CgroupUsage,
        }),
        disk: Vec::new(),
        gauges: BTreeMap::new(),
        ..available.clone()
    };
    json!({
        "now_ms": NOW_MS,
        "cpu_limits": variant_chain!(
            CpuLimit::Millicores(_) => CpuLimit::Millicores(1_500),
            CpuLimit::Unlimited => CpuLimit::Unlimited,
        ),
        "memory_limits": variant_chain!(
            MemoryLimit::Bytes(_) => MemoryLimit::Bytes(536_870_912),
            MemoryLimit::Unlimited => MemoryLimit::Unlimited,
        ),
        "memory_sources": enum_chain!(MemorySource: CgroupStat, CgroupUsage),
        "current_available": resources::current(Some(&available), NOW_MS),
        "current_stale": resources::current(Some(&stale), NOW_MS),
        "current_unavailable": resources::current(None, NOW_MS),
    })
}

fn build_cases_fixture(expected: &Value, names: &BTreeMap<String, DirectoryNameEntry>) -> Value {
    let op_id = CaseId::try_from(HEX_01.to_owned()).expect("valid case operation id");
    let obs_id = CaseId::try_from(HEX_FE.to_owned()).expect("valid case observation id");
    let sources = variant_chain!(
        CaseSource::Application { .. } => CaseSource::Application { operation_id: op_id },
        CaseSource::GatewayObservation { .. } => CaseSource::GatewayObservation {
            observation_id: obs_id.clone(),
        },
        CaseSource::DiscordAudit { .. } => CaseSource::DiscordAudit { entry_id: ID_ADMIN },
    );
    let summary = fixture_checked!(
        expected, "/cases/sample_summary",
        CaseSummary: action, outcome, subject_id, actor_id, source_kind, occurred_at_ms,
        subject_redacted, actor_redacted
    );
    let redacted_summary: CaseSummary = from_fixture(expected, "/cases/sample_redacted_summary");

    let mut sample_case = fixture_checked!(
        expected, "/cases/sample_case",
        CaseData: ban_attempt_tag, source, action, outcome, subject_id, actor_id,
        occurred_at_ms, reason, evidence, redacted
    );
    // Explicitly populate #[serde(skip)] field to verify it never leaks onto the wire.
    sample_case.ban_attempt_tag =
        Some(BanAttemptTag::try_from("0123456789abcdef0123".to_owned()).expect("valid ban tag"));
    let redacted_case: CaseData = from_fixture(expected, "/cases/sample_redacted_case");
    assert_fields!(&sample_case.redacted, CaseRedaction: subject, actor, reason, evidence, mentions);
    match &sample_case.evidence {
        CaseEvidence::Text(items) => {
            assert_eq!(items.len(), 1);
            assert_fields!(
                &items[0],
                TextEvidence: channel_id, message_id, author_id, occurred_at_ms, text
            );
        }
        other => panic!("expected CaseEvidence::Text in sample_case, got {other:?}"),
    }

    let remove_response = fixture_checked!(
        expected, "/cases/sample_remove_response",
        RemoveCaseResponse: removed, cleanup_pending, discord_action_reversed
    );

    let history_bodies = variant_chain!(
        CaseHistoryBody::Note { .. } => CaseHistoryBody::Note {
            text: "Reviewed evidence with moderation team.".into(),
        },
        CaseHistoryBody::Correction { .. } => CaseHistoryBody::Correction {
            outcome: Some(CaseOutcome::Succeeded),
            reason: Some(CaseReasonCorrection::Set("Confirmed spam wave".into())),
            explanation: "Clarified reason after review".into(),
        },
        CaseHistoryBody::Policy { .. } => CaseHistoryBody::Policy {
            rule_id: "mention_spam".into(),
            revision: "rev_01".into(),
            description: "Limits mass mentions".into(),
        },
        CaseHistoryBody::Removed {} => CaseHistoryBody::Removed {},
    );
    let history: Vec<CaseHistoryItem> = history_bodies
        .into_iter()
        .enumerate()
        .map(|(idx, body)| {
            let removed = matches!(body, CaseHistoryBody::Removed {});
            CaseHistoryItem {
                id: format!("hist_{:02}", idx + 1),
                sequence: (idx + 1).to_string(),
                entry: CaseHistoryData {
                    actor_id: (!removed).then_some(ID_ADMIN),
                    recorded_at_ms: NOW_MS + (idx as i64) * 1_000,
                    body,
                    actor_removed: removed,
                },
            }
        })
        .collect();

    json!({
        "actions": enum_chain!(CaseAction: Ban, Delete, Kick, Warning, Timeout, Unban, TimeoutRemoval),
        "outcomes": enum_chain!(CaseOutcome: Attempted, Succeeded, Failed, Uncertain),
        "source_kinds": enum_chain!(CaseSourceKind: Application, GatewayObservation, DiscordAudit),
        "sorts": enum_chain!(CaseSort: Date, Case, Action, Subject, Actor, Outcome),
        "reason_corrections": variant_chain!(
            CaseReasonCorrection::Clear => CaseReasonCorrection::Clear,
            CaseReasonCorrection::Set(_) => CaseReasonCorrection::Set("Updated moderation reason".into()),
        ),
        "sample_sources": sources,
        "sample_summary": summary,
        "sample_redacted_summary": redacted_summary,
        "sample_case": sample_case,
        "sample_redacted_case": redacted_case,
        "sample_list_response": CaseListResponse {
            cases: vec![HEX_01.into()],
            summaries: BTreeMap::from([(HEX_01.into(), summary)]),
            names: names.clone(),
            can_delete: true,
            next_cursor: Some("cursor_cases_02".into()),
            total: Some(42),
        },
        "sample_detail_response": CaseDetailResponse {
            id: HEX_01.into(),
            case: sample_case,
            names: names.clone(),
            can_delete: true,
        },
        "sample_history_response": CaseHistoryResponse { history, names: names.clone() },
        "sample_note_response": CaseNoteResponse { result: "created".into() },
        "sample_remove_response": remove_response,
        "sample_evidence_list_response": CaseEvidenceListResponse {
            evidence: vec![CaseEvidenceItem {
                id: "ev_01".into(),
                bytes: 4_096,
                sha256: rep("a", 64),
                channel_id: ID_CHAN_S.into(),
                message_id: ID_MSG_S.into(),
                attachment_id: ID_ATT_S.into(),
            }],
        },
        "sample_delete_roles_response": CaseDeleteRolesResponse {
            roles: vec![ID_ROLE_S.into()],
            revision: "rev_case_del_01".into(),
            can_delete: true,
            delegated_roles_require_member_scope: false,
        },
        "sample_delete_roles_revision_response": CaseDeleteRolesRevisionResponse {
            revision: "rev_case_del_02".into(),
        },
    })
}

fn build_database_usage_fixture() -> Value {
    let guild_usage = DatabaseUsage {
        allocated_bytes: 120_000_000,
        page_count: 30_000,
        freelist_count: 500,
        reusable_bytes: 2_000_000,
        snapshot_count: Some(42),
        snapshot_logical_bytes: Some(1_500_000),
        snapshot_health: Some(SnapshotHealth {
            epoch: 3,
            state: "capturing".into(),
            reason: None,
            capacity_paused: false,
            last_observed_at_ms: Some(NOW_MS - 10_000),
            last_cleanup_at_ms: Some(NOW_MS - 60_000),
            lost_count: 1,
            expired_count: 2,
            evicted_count: 3,
            counters_reset_at_ms: Some(NOW_MS - 3_600_000),
            estimated_snapshot_bytes: 2_500_000,
            updated_at_ms: Some(NOW_MS - 15_000),
        }),
        oldest_snapshot_at_ms: Some(NOW_MS - 7_200_000),
        breakdown_quality: BreakdownQuality::Measured,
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
        ..minimal_db_usage(120_000_000)
    };
    let measured_guild = measured_usage(
        "guild_01",
        usage::DatabaseKind::Guild,
        Some(StorePolicy::Dedicated { guild_id: ID_ADMIN }),
        Some(guild_usage),
        false,
        None,
        false,
    );
    let unavailable_core = measured_usage(
        "core",
        usage::DatabaseKind::Core,
        None,
        None,
        false,
        Some("timeout"),
        false,
    );
    let mut overview_databases = vec![unavailable_core.clone(), measured_guild.clone()];
    usage::merge_overview_samples(&mut overview_databases, &[]);
    let policies: Vec<Value> = variant_chain!(
        StorePolicy::Shared => StorePolicy::Shared,
        StorePolicy::Dedicated { .. } => StorePolicy::Dedicated { guild_id: ID_ADMIN },
    )
    .into_iter()
    .map(|p| serde_json::to_value(usage::policy(p)).expect("serialize StorePolicyWire"))
    .collect();

    json!({
        "now_ms": NOW_MS,
        "database_kinds": enum_chain!(usage::DatabaseKind: Core, Guild),
        "health_statuses": enum_chain!(
            usage::UsageHealthStatus: Normal, Pressure, CapturePaused, GrowthStopped,
            ApplicationPaused, Stale, Unavailable
        ),
        "breakdown_qualities": enum_chain!(BreakdownQuality: Measured, Estimated, Unavailable),
        "policies": policies,
        "sample_measured_guild": measured_guild,
        "sample_unavailable_core": unavailable_core,
        "sample_overview": UsageOverviewResponse {
            databases: overview_databases,
            catalog_status: "complete",
            generated_at: NOW_MS,
        },
    })
}

fn build_platform_analytics() -> PlatformAnalytics {
    let previous = PreviousTotals {
        warns: 2,
        bans: 1,
        automod: 3,
        mod_actions: 2,
        timeouts: 0,
        joins: Some(8),
        leaves: Some(2),
    };
    PlatformAnalytics {
        window_days: 30,
        series: vec![AnalyticsPoint {
            day: "2026-02-20".into(),
            warns: 4,
            bans: 2,
            automod: 5,
            mod_actions: 3,
            timeouts: 1,
            joins: 12,
            leaves: 3,
        }],
        previous: previous.clone(),
        servers: 1,
        guilds: vec![
            GuildActivityTotals {
                guild_id: ID_ADMIN,
                active: true,
                name: Some("Alpha".into()),
                icon_hash: Some("a_1234567890abcdef".into()),
                warns: 4,
                bans: 2,
                automod: 5,
                mod_actions: 3,
                timeouts: 1,
                joins: 12,
                leaves: 3,
                previous,
            },
            GuildActivityTotals {
                guild_id: ID_GUILD,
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
                previous: PreviousTotals::default(),
            },
        ],
    }
}

fn build_platform_fixture(analytics: &PlatformAnalytics) -> Value {
    let complete_counted = PlatformMembersCounted {
        servers: 1,
        current: 120,
        banned: 3,
        known: 125,
        guilds_counted: 1,
        guilds_unavailable: 0,
        guilds_incomplete: 0,
        by_guild: BTreeMap::from([(
            ID_ADMIN_S.into(),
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
    let partial_counted = PlatformMembersCounted {
        servers: 2,
        guilds_unavailable: 1,
        guilds_incomplete: 1,
        by_guild: BTreeMap::from([(
            ID_ADMIN_S.into(),
            PlatformGuildMembers {
                current: 120,
                coverage: DirectoryCoverage::Uncertain,
                reconciliation_reason: Some("bot restarted".into()),
                gap_at: Some(NOW_MS - 600_000),
                status_reason: Some("awaiting scheduled reconciliation".into()),
                next_attempt_at: Some(NOW_MS + 600_000),
            },
        )]),
        snapshot_guild_ids: Some(vec![ID_ADMIN_S.into()]),
        ..complete_counted.clone()
    };
    let members_responses = variant_chain!(
        PlatformMembersResponse::Unavailable { .. } => PlatformMembersResponse::Unavailable {
            servers: Some(2),
            guilds_unavailable: Some(2),
            snapshot_guild_ids: Some(vec![ID_ADMIN_S.into()]),
        },
        PlatformMembersResponse::Complete(_) => PlatformMembersResponse::Complete(complete_counted.clone()),
        PlatformMembersResponse::Partial(_) => PlatformMembersResponse::Partial(partial_counted.clone()),
    );
    let complete_members = members_responses
        .iter()
        .find(|resp| matches!(resp, PlatformMembersResponse::Complete(_)))
        .expect("complete platform members response")
        .clone();

    json!({
        "ranges": ANALYTICS_RANGES,
        "directory_coverages": enum_chain!(
            DirectoryCoverage: Complete, NotStarted, Importing, Stalled, Reconciling, Uncertain
        ),
        "sample_analytics": analytics,
        "sample_members_responses": members_responses,
        "sample_analytics_with_members": PlatformAnalyticsResponse {
            core: analytics.clone(),
            members: Some(complete_members),
        },
        "sample_analytics_without_members": PlatformAnalyticsResponse {
            core: analytics.clone(),
            members: None,
        },
    })
}

fn build_config_fixture(
    expected: &Value,
    platform_analytics: &PlatformAnalytics,
    sample_directory_totals: &DirectoryTotals,
) -> Value {
    let plan_steps = variant_chain!(
        PlanStep::Reply { .. } => PlanStep::Reply { template: "Done {target}".into() },
        PlanStep::Dm { .. } => PlanStep::Dm { template: "Heads up {target}".into() },
        PlanStep::Log { .. } => PlanStep::Log {
            event: "plan_executed".into(),
            template: "Logged {target}".into(),
        },
        PlanStep::AddRole { .. } => PlanStep::AddRole { role_id: ID_ADMIN_U64 },
        PlanStep::RemoveRole { .. } => PlanStep::RemoveRole { role_id: ID_ADMIN_U64 },
        PlanStep::Timeout { .. } => PlanStep::Timeout { minutes: 15 },
        PlanStep::Kick => PlanStep::Kick,
        PlanStep::Ban { .. } => PlanStep::Ban { delete_days: 1 },
        PlanStep::DeleteCommandMessage => PlanStep::DeleteCommandMessage,
        PlanStep::React { .. } => PlanStep::React { emoji: "ok".into() },
        PlanStep::Wait { .. } => PlanStep::Wait { secs: 5 },
    );
    let behaviors = variant_chain!(
        Behavior::Ban { .. } => Behavior::Ban {
            default_reason: "Rule violation".into(),
            delete_days: 1,
        },
        Behavior::Softban { .. } => Behavior::Softban { default_reason: "Cleanup".into() },
        Behavior::Unban { .. } => Behavior::Unban { default_reason: "Appeal accepted".into() },
        Behavior::Kick { .. } => Behavior::Kick { default_reason: "Removed".into() },
        Behavior::Timeout { .. } => Behavior::Timeout { default_minutes: 10 },
        Behavior::Warn { .. } => Behavior::Warn { default_reason: "Please follow rules".into() },
        Behavior::Warns => Behavior::Warns,
        Behavior::WarnClear => Behavior::WarnClear,
        Behavior::UserInfo => Behavior::UserInfo,
        Behavior::Banlist => Behavior::Banlist,
        Behavior::Voice => Behavior::Voice,
        Behavior::Purge { .. } => Behavior::Purge { default_count: 10 },
        Behavior::Say => Behavior::Say,
        Behavior::Slowmode { .. } => Behavior::Slowmode { default_seconds: 5 },
        Behavior::Setname => Behavior::Setname,
        Behavior::SetPrefix => Behavior::SetPrefix,
        Behavior::Help => Behavior::Help,
        Behavior::About => Behavior::About,
        Behavior::Stats => Behavior::Stats,
        Behavior::Testregex => Behavior::Testregex,
        Behavior::Rule { .. } => Behavior::Rule { action: "list".into() },
        Behavior::Template { .. } => Behavior::Template { action: "list".into() },
        Behavior::Logchannel { .. } => Behavior::Logchannel { action: "list".into() },
        Behavior::Plan { .. } => Behavior::Plan {
            steps: vec![PlanStep::Reply { template: "Done".into() }],
        },
    );

    let rule = fixture_checked!(
        expected, "/config/sample_rule",
        RuleDef: name, description, enabled, dry_run, params, actions, whitelist_roles,
        whitelist_channels, whitelist_users, skip_moderators, include_channels, log_automod, open_case
    );
    assert_fields!(
        &rule.actions[0],
        ActionDef: at, action, duration_minutes, delete_days, purge_last_hour, reason
    );

    let builtin_cmd = fixture_checked!(
        expected, "/config/sample_builtin_command",
        CommandDef: name, aliases, category, description, usage, enabled, permission, roles,
        grant_roles, channels, cooldown_secs, behavior, response, log_event, builtin_override
    );
    let plan_cmd: CommandDef = from_fixture(expected, "/config/sample_plan_command");
    let settings_override = fixture_checked!(
        expected, "/config/sample_settings_override",
        GuildSettingsOverride: prefix, bot_name, retention_days
    );
    let known_bad_image = fixture_checked!(
        expected, "/config/sample_guild_config/known_bad_images/0",
        KnownBadImage: hash, added_at, added_via, actor, note
    );
    let known_spam_entry = fixture_checked!(
        expected, "/config/sample_guild_config/known_spam/0",
        jmodguard::known_spam::Entry: id, guild_id, kind, value, note
    );
    let log_filter = fixture_checked!(
        expected, "/config/sample_log_filter_response/ignore",
        LogFilter: users, channels
    );
    let guild_stats = fixture_checked!(
        expected, "/config/sample_guild_stats_responses/1",
        Stats: events, warns, bans
    );

    let valid_badword = BadwordView {
        id: 41,
        guild_id: ID_ADMIN,
        pattern: "(?i)\\bscam\\b".into(),
        note: Some("Phishing keyword".into()),
        word: Some("scam".into()),
        valid: true,
        error: None,
    };
    let invalid_badword = BadwordView {
        id: 42,
        pattern: "[unclosed".into(),
        note: None,
        word: None,
        valid: false,
        error: Some("invalid regex".into()),
        ..valid_badword.clone()
    };
    let cmd_row = CommandConfigRow {
        name: builtin_cmd.name.clone(),
        scope: "guild",
        effective: builtin_cmd.clone(),
        guild_override: Some(builtin_cmd.clone()),
        global: None,
        default: Some(builtin_cmd.clone()),
        builtin: true,
        system_admin_only: false,
        min_permission: Some("mod".into()),
    };
    let settings_wire = SettingsWire::from(&GuildSettings::default());
    let updated_settings = SettingsWire {
        prefix: "?".into(),
        bot_name: "Sentinel".into(),
    };
    let add_badword_responses = variant_chain!(
        AddBadwordResponse::Single { .. } => AddBadwordResponse::Single {
            ok: true,
            id: valid_badword.id,
            config_patch: BadwordAddConfigPatch {
                kind: "badword",
                operation: "add",
                value: valid_badword.clone(),
            },
        },
        AddBadwordResponse::Many { .. } => AddBadwordResponse::Many {
            ok: true,
            config_patch: BadwordAddManyConfigPatch {
                kind: "badword",
                operation: "add_many",
                ids: vec![42, 43],
            },
        },
    );

    json!({
        "rule_ids": RULE_IDS,
        "automod_window_max_secs": AUTOMOD_WINDOW_MAX_SECS,
        "automod_velocity_max_messages": AUTOMOD_VELOCITY_MAX_MESSAGES,
        "event_types": EVENT_TYPES,
        "activity_log_events": ACTIVITY_LOG_EVENTS,
        "nickname_reconcile_states": variant_chain!(
            NicknameReconcileState::Pending => NicknameReconcileState::Pending,
            NicknameReconcileState::Dormant => NicknameReconcileState::Dormant,
            NicknameReconcileState::Terminal => NicknameReconcileState::Terminal,
            NicknameReconcileState::Unrecognized(_) => NicknameReconcileState::Unrecognized("future_state".into()),
        ),
        "default_settings": GuildSettings::default(),
        "sample_settings_override": settings_override,
        "sample_rule": rule,
        "sample_behaviors": behaviors,
        "sample_plan_steps": plan_steps,
        "sample_builtin_command": builtin_cmd,
        "sample_plan_command": plan_cmd,
        "sample_ok_response": OkResponse { ok: true },
        "sample_guild_config": GuildConfigResponse {
            enrollment_id: Some("enr_01".into()),
            config_revision: "rev_cfg_01".into(),
            settings: settings_wire.clone(),
            settings_override: Some(SettingsOverrideWire { prefix: Some("?".into()), bot_name: None }),
            global_settings: settings_wire,
            global_settings_override: None,
            nickname_reconcile: Some(NicknameReconcileStatus {
                state: NicknameReconcileState::Pending,
                attempt_count: 1,
                next_attempt_at: NOW_SECS + 60,
                last_error_code: None,
                last_error: None,
                last_error_at: None,
            }),
            rules: vec![RuleConfigRow {
                rule_id: "mention_spam".into(),
                name: rule.name.clone(),
                description: rule.description.clone(),
                effective: rule.clone(),
                guild_override: Some(rule.clone()),
                global: Some(rule.clone()),
            }],
            badwords: vec![valid_badword.clone(), invalid_badword],
            known_bad_images: vec![known_bad_image],
            known_spam: vec![known_spam_entry],
            commands: vec![cmd_row.clone()],
            templates: vec![template_wire(
                "automod_delete",
                "AutoMod deleted {user} in {channel}",
                Some("Custom AutoMod alert for {user}".into()),
                None,
            )],
            log_channels: vec![LogChannelConfigRow {
                event: "member_ban",
                effective: ID_CHAN_S.into(),
                guild_override: Some(ID_CHAN_S.into()),
                global: None,
                ignore: log_filter.clone(),
            }],
            event_types: &EVENT_TYPES,
            rule_ids: &RULE_IDS,
        },
        "sample_update_settings_response": UpdateSettingsResponse {
            ok: true,
            unchanged: false,
            settings: updated_settings.clone(),
            nickname_applied: Some(true),
            nickname_queued: false,
            nickname_error: None,
            config_patch: SettingsConfigPatch {
                kind: "settings",
                scope: "guild",
                settings: updated_settings,
                prefix_present: true,
                prefix: Some(Some("?".into())),
                bot_name_present: true,
                bot_name: Some(Some("Sentinel".into())),
                sync_nickname: true,
                nickname_reconcile: Some(NicknameReconcilePatch {
                    state: "pending",
                    attempt_count: 1,
                    next_attempt_at: NOW_SECS + 60,
                    last_error_code: None,
                    last_error: None,
                    last_error_at: None,
                }),
            },
        },
        "sample_rule_detail_response": RuleDetailResponse {
            effective: rule.clone(),
            guild_override: Some(rule.clone()),
            global: Some(rule.clone()),
        },
        "sample_rule_mutation_responses": vec![
            RuleMutationResponse {
                ok: true,
                config_patch: Some(RuleConfigPatch {
                    kind: "rule",
                    id: "mention_spam".into(),
                    scope: "guild",
                    value: Some(rule),
                    cleared_guild_override: Some(true),
                }),
            },
            RuleMutationResponse { ok: true, config_patch: None },
        ],
        "sample_add_badword_responses": add_badword_responses,
        "sample_delete_badword_response": DeleteBadwordResponse {
            ok: true,
            config_patch: BadwordDeleteConfigPatch {
                kind: "badword",
                operation: "delete",
                id: valid_badword.id,
            },
        },
        "sample_command_list_response": CommandListResponse {
            guild: vec![("ban".into(), builtin_cmd.clone())],
            global: vec![("welcome".into(), plan_cmd)],
            commands: vec![cmd_row],
        },
        "sample_command_detail_response": CommandDetailResponse {
            effective: Some(builtin_cmd.clone()),
            guild_override: Some(builtin_cmd),
            global: None,
        },
        "sample_create_command_response": CreateCommandResponse { ok: true, name: "welcome".into() },
        "sample_template_list_response": TemplateListResponse {
            guild: vec![("automod_delete".into(), "Custom AutoMod alert for {user}".into())],
            global: vec![("member_ban".into(), "Banned {user}".into())],
        },
        "sample_template_detail_response": TemplateDetailResponse {
            effective: Some("Custom AutoMod alert for {user}".into()),
            guild_override: Some("Custom AutoMod alert for {user}".into()),
            global: Some("Banned {user}".into()),
        },
        "sample_template_mutation_response": TemplateMutationResponse {
            ok: true,
            config_patch: TemplateConfigPatch {
                kind: "template",
                event: "automod_delete".into(),
                scope: "guild",
                value: Some("Updated AutoMod alert for {user}".into()),
            },
        },
        "sample_log_filter_response": LogFilterResponse { ignore: log_filter },
        "sample_log_channel_list_response": LogChannelListResponse {
            guild: vec![LogChannelEntry { event: "member_ban".into(), channel_id: ID_CHAN_S.into() }],
            global: Vec::new(),
        },
        "sample_log_channel_detail_response": LogChannelDetailResponse {
            effective: Some(ID_CHAN_S.into()),
            guild_override: Some(ID_CHAN_S.into()),
            global: None,
        },
        "sample_copy_config_response": CopyConfigResponse {
            ok: true,
            copied: vec!["settings".into(), "rules".into()],
            skipped_badwords: 1,
            skipped_logchannels: false,
            nickname_applied: Some(true),
            nickname_queued: false,
            nickname_error: None,
        },
        "sample_test_badwords_response": TestBadwordsResponse {
            matched: true,
            matches: vec![BadwordMatchItem { label: "scam".into(), source: "guild" }],
            invalid_patterns: 1,
        },
        "sample_test_regex_response": TestRegexResponse {
            raw_match: false,
            normalized_match: true,
            normalized_sample: "scam".into(),
        },
        "sample_guild_stats_responses": vec![
            GuildStatsResponse { stats: guild_stats.clone(), cases: Some(15) },
            GuildStatsResponse { stats: guild_stats, cases: None },
        ],
        "sample_guild_analytics_response": GuildAnalyticsResponse {
            window_days: 30,
            series: platform_analytics.series.clone(),
            previous: platform_analytics.previous.clone(),
            top_rules: vec![RankedCount { key: "mention_spam".into(), count: 5 }],
            mod_action_kinds: vec![RankedCount { key: "ban".into(), count: 2 }],
            moderators: vec![
                GuildAnalyticsModerator {
                    moderator_id: ID_ADMIN,
                    count: 3,
                    name: Some("Moderator".into()),
                },
                GuildAnalyticsModerator {
                    moderator_id: ID_USER,
                    count: 1,
                    name: None,
                },
            ],
            heatmap: vec![[1, 14, 5]],
            members: Some(sample_directory_totals.clone()),
        },
    })
}

fn build_administration_fixture(expected: &Value) -> Value {
    let component_update = fixture_checked!(
        expected, "/administration/sample_component_update",
        ComponentUpdate: component, channel, cadence, candidate, checked_at, check_error, desired,
        desired_launcher, installed, installed_launcher, launcher_sha256, launcher_installed_at,
        previous, observed, observed_at, installed_at, state, last_error
    );
    let release = component_update.candidate.as_ref().expect("candidate");
    release
        .validate()
        .expect("sample ComponentRelease must satisfy Rust validator");
    assert_fields!(
        release,
        ComponentRelease: component, channel, release_id, source_sha, published_at, image, digest,
        min_schema, max_schema, result_schema, min_api, max_api, launcher_protocol, launcher,
        base_abi, upgrade
    );
    assert_fields!(release.launcher.as_ref().unwrap(), LauncherCompatibility: revision, min_revision);
    assert_fields!(
        release.upgrade.as_ref().unwrap(),
        UpgradeCompatibility: control_protocol, min_core, min_guild, guild_schema
    );
    let observation = component_update.observed.as_ref().expect("observed");
    assert_fields!(
        observation,
        ComponentObservation: source_sha, executable_sha256, admin_sha256, base_image_sha,
        started_at, min_schema, max_schema, api_capability, self_update_enabled, base_abi,
        guild_schema, update_protocol, launcher_revision, baked_launcher_revision
    );

    let launcher_statuses: Vec<_> = [(51, false), (18, true), (40, true), (48, true), (51, true)]
        .into_iter()
        .map(|(rev, with_candidate)| {
            let row = ComponentUpdate {
                candidate: with_candidate.then(|| release.clone()),
                observed: Some(ComponentObservation {
                    launcher_revision: rev,
                    ..observation.clone()
                }),
                ..component_update.clone()
            };
            jmodguard_updater::launcher_status(&row, NOW_SECS)
        })
        .collect();

    let boot_mismatch = fixture_checked!(
        expected, "/administration/sample_boot_mismatch",
        BootMismatchRecord: component, running, expected, reason
    );
    assert_fields!(&boot_mismatch.expected, BootMismatchExpected: release_id, source_sha);

    let service_upgrade = fixture_checked!(
        expected, "/administration/sample_service_upgrade",
        ServiceUpgrade: id, phase, bot, api, from_core, from_guild, irreversible, error
    );
    assert_fields!(&service_upgrade.api, UpgradeService: release, instance, prepared, stopped, ready);

    let upgrade_phases = enum_chain!(
        UpgradePhase: Preparing, StoppingApi, StoppingBot, StartingBot, StartingApi, Complete, Aborted
    );
    let active_upgrade_phases: Vec<_> = upgrade_phases
        .iter()
        .copied()
        .filter(|p| p.active())
        .collect();

    let backup_artifact = BackupArtifactRecord {
        id: "art_01".into(),
        kind: "export".into(),
        filename: "jmodguard-backup-2026-02-20.jmgbak".into(),
        created_at: TS_DAY.into(),
        created_at_unix: NOW_SECS - 300,
        archive_bytes: 524_288,
        archive_sha256: rep("e", 64),
        encrypted: true,
        core_schema_version: 20,
        guild_schema_versions: BTreeMap::from([("guild_01".into(), 10)]),
        evidence_included: true,
        evidence_objects: 12,
    };
    let backup_job = BackupJobSnapshot {
        id: "job_01".into(),
        kind: "export".into(),
        state: "succeeded".into(),
        phase: "complete".into(),
        message: "Backup export completed.".into(),
        started_at: NOW_SECS - 320,
        finished_at: Some(NOW_SECS - 300),
        error: None,
        artifact: Some(backup_artifact.clone()),
        pre_restore_artifact: None,
    };
    let backup_audit = fixture_checked!(
        expected, "/administration/sample_backup_audit",
        BackupAuditEntry: id, created_at, actor_user_id, action, core_schema_version,
        guild_schema_versions, archive_checksum, outcome, detail
    );

    let backup_preview = fixture_checked!(
        expected, "/administration/sample_backup_preview",
        BackupPreview: archive_sha256, content_sha256, archive_bytes, encrypted, product,
        release_version, created_at, created_at_unix, compatible, refusal_reason,
        confirmation_phrase, core, guild_stores, evidence, warnings
    );
    assert_eq!(
        backup_preview.confirmation_phrase,
        confirmation_phrase_for_checksum(&backup_preview.archive_sha256)
    );
    assert_fields!(
        &backup_preview.core,
        PreviewDbSummary: archive_family, archive_version, live_version, will_migrate, tables,
        indexes, triggers, views, archive_rows, live_rows, part_sha256
    );
    assert_fields!(
        &backup_preview.guild_stores[0],
        PreviewStoreSummary: store_id, policy, archive_family, archive_version, live_version,
        will_migrate, matched_live_store, tables, indexes, triggers, views, archive_rows,
        live_rows, part_sha256
    );
    assert_fields!(
        &backup_preview.evidence,
        PreviewEvidenceSummary: included, object_count, total_bytes, live_backend, part_sha256
    );

    let plain_preview = BackupPreview {
        encrypted: false,
        ..backup_preview.clone()
    };
    let restore_previews = variant_chain!(
        BackupRestorePreviewResponse::Encrypted { .. } => BackupRestorePreviewResponse::Encrypted {
            preview_id: "prev_enc_01".into(),
            encrypted: true,
            needs_password: true,
            archive_sha256: backup_preview.archive_sha256.clone(),
            archive_bytes: backup_preview.archive_bytes,
        },
        BackupRestorePreviewResponse::Plain { .. } => BackupRestorePreviewResponse::Plain {
            preview_id: "prev_plain_01".into(),
            encrypted: false,
            needs_password: false,
            preview: Box::new(plain_preview.clone()),
        },
    );

    json!({
        "now_secs": NOW_SECS,
        "update_components": UPDATE_COMPONENTS,
        "update_channels": UPDATE_CHANNELS,
        "update_cadences": UPDATE_CADENCES,
        "upgrade_phases": upgrade_phases,
        "active_upgrade_phases": active_upgrade_phases,
        "launcher_states": enum_chain!(
            LauncherStatusState: Unknown, Blocked, RequiredFirst, Optional, Satisfied
        ),
        "sample_launcher_statuses": launcher_statuses,
        "sample_component_update": component_update,
        "sample_boot_mismatch": boot_mismatch,
        "sample_service_upgrade": service_upgrade,
        "sample_updates_snapshot": UpdatesSnapshot {
            components: vec![component_update.clone()],
            boot_mismatches: BTreeMap::from([("api".into(), boot_mismatch.clone())]),
            webui_purge_pending: None,
            alert_channel: Some(ID_GUILD_S.into()),
            coordinated_upgrade_path: "/api/service-upgrade/recovery",
            service_upgrade: Some(service_upgrade.clone()),
            compatibility: BTreeMap::from([
                ("api".into(), CompatibilityCheck { installable: true, reason: None }),
                ("bot".into(), CompatibilityCheck {
                    installable: false,
                    reason: Some("schema migration required".into()),
                }),
            ]),
            launchers: BTreeMap::from([("api".into(), launcher_statuses[3].clone())]),
            unattended_enabled: true,
            apply_enabled: true,
            webui_storage_configured: true,
            base_image_sha: rep("3", 40),
        },
        "sample_update_install_queued": UpdateInstallQueuedResponse {
            queued: true,
            component: "bot".into(),
            digest: sha256("a"),
        },
        "sample_recovery_status": RecoveryStatusResponse {
            operation: Some(service_upgrade.clone()),
            boot_mismatches: BTreeMap::from([("api".into(), boot_mismatch)]),
            launchers: BTreeMap::from([("api".into(), launcher_statuses[3].clone())]),
            components: vec![component_update],
            core_schema: 20,
            apply_enabled: true,
        },
        "sample_recovery_operation": RecoveryOperationResponse { operation: service_upgrade },
        "backup_audit_actions": enum_chain!(
            BackupAuditAction: ExportCreated, ExportDownloaded, RestorePreviewed,
            RestoreStarted, RestoreSucceeded, RestoreFailed, RestoreCancelled
        ),
        "backup_audit_outcomes": enum_chain!(BackupAuditOutcome: Success, Failed, Cancelled),
        "sample_backup_artifact": backup_artifact,
        "sample_backup_job": backup_job,
        "sample_backup_job_response": BackupJobResponse { job: backup_job.clone() },
        "sample_backup_audit": backup_audit,
        "sample_backup_preview": backup_preview,
        "sample_backup_restore_previews": restore_previews,
        "sample_backup_restore_unlock": BackupRestoreUnlockResponse {
            preview_id: "prev_enc_01".into(),
            encrypted: true,
            needs_password: false,
            preview: backup_preview,
        },
        "sample_backup_restore_cancel": BackupRestoreCancelResponse { cancelled: true },
        "sample_backups_overview": BackupsOverview {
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
                        store_id: "shared".into(),
                        policy: StorePolicyWire::Shared,
                        schema_version: 10,
                    },
                    BackupConfiguredStore {
                        store_id: "guild_01".into(),
                        policy: StorePolicyWire::Dedicated { guild_id: ID_ADMIN },
                        schema_version: 10,
                    },
                ],
                size_cap_bytes: 4_294_967_296,
                maintenance_active: false,
            },
            active_job: None,
            jobs: vec![backup_job],
            artifacts: vec![backup_artifact],
            audit: vec![backup_audit],
        },
    })
}

fn build_members_fixture(sample_directory_totals: &DirectoryTotals) -> Value {
    let profile = MemberProfile {
        user_id: ID_GUILD_S.into(),
        display_name: "Alice".into(),
        username: Some("alice".into()),
        global_name: Some("Alice".into()),
        nickname: Some("Mod Alice".into()),
        is_current: true,
        is_banned: false,
        ever_banned: true,
        current_ban_reason: None,
        joined_at_ms: Some(1_739_000_000_000),
        departed_at_ms: None,
        observed_at_ms: NOW_MS,
        revision: 4,
    };
    json!({
        "now_ms": NOW_MS,
        "status_filters": member_status_filters(),
        "sorts": member_sorts(),
        "sync_phases": enum_chain!(MemberSyncPhase: Members, Bans, Verify, Audit, Complete),
        "sync_states": MEMBER_SYNC_STATES,
        "sample_profile": profile,
        "sample_list_response": MemberListResponse {
            members: vec![profile],
            next_cursor: Some("cursor_members_02".into()),
            total: Some(125),
        },
        "sample_directory_totals": sample_directory_totals,
        "sample_clean_directory_totals": dir_totals(DirectoryCoverage::Complete, None, None, None, None),
        "sample_history_page": MemberHistoryPage {
            entries: vec![MemberHistoryEntry {
                kind: "ban".into(),
                occurred_at_ms: Some(1_739_900_000_000),
                observed_at_ms: Some(1_739_900_001_000),
                stay_id: Some("stay_01".into()),
                observation_id: Some("obs_01".into()),
                case_id: Some("case_01".into()),
                joined_at_ms: Some(1_739_000_000_000),
                departed_at_ms: Some(1_739_900_000_000),
                moderator_id: Some(ID_ADMIN_S.into()),
                reason: Some("Repeated spam".into()),
                outcome: Some("succeeded".into()),
                source_kind: Some("application".into()),
            }],
            next_cursor: Some("cursor_hist_1".into()),
        },
        "sample_sync_status": MemberSyncStatus {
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
            run_id: Some("run_01".into()),
            run_kind: Some("initial".into()),
            phase: Some("members".into()),
            status: "running".into(),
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
            as_of: NOW_MS,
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
        },
    })
}

fn build_bunny_costs_fixture(expected: &Value) -> Value {
    let cdn_usage = fixture_checked!(
        expected, "/bunny_costs/sample_configured/cdn_usage",
        BunnyCdnUsage: bandwidth_bytes, requests, cache_hit_rate, origin_bytes, origin_response_ms,
        errors, top_countries, bandwidth, requests_served, cache_hit, origin_traffic,
        origin_response, error_charts
    );
    let cpu_averages = fixture_checked!(
        expected, "/bunny_costs/sample_configured/magic_cpu_hourly_averages",
        BunnyCpuAverages: sampled_at, min, max
    );

    let configured = bunny_costs::Provider::Configured(Box::new(bunny_costs::Report {
        month: "2026-02".into(),
        magic_containers: bunny_current(
            bunny_costs::CurrentStatus::Available,
            1,
            8.42,
            12.5,
            false,
            true,
        ),
        magic_breakdown: Some(bunny_costs::MagicBreakdown {
            cpu: Some(4.1),
            ram: Some(3.2),
            egress: Some(0.12),
            egress_rate_unknown: false,
            volume: Some(1.0),
        }),
        magic_cpu_hourly_averages: Some(cpu_averages),
        database: bunny_current(bunny_costs::CurrentStatus::Partial, 2, 2.5, 3.8, true, true),
        storage: bunny_current(
            bunny_costs::CurrentStatus::Available,
            1,
            0.005,
            0.02,
            false,
            false,
        ),
        cdn: bunny_current(
            bunny_costs::CurrentStatus::Available,
            1,
            0.25,
            0.4,
            false,
            false,
        ),
        cdn_usage: Some(cdn_usage),
        history: vec![
            bunny_costs::HistoryMonth {
                month: "2026-01".into(),
                magic_containers: bunny_hist(11.2, true, false, false),
                database: bunny_hist(3.1, false, false, true),
                storage: bunny_hist(0.02, false, true, false),
                cdn: bunny_hist(0.35, false, false, false),
            },
            bunny_costs::HistoryMonth {
                month: "2025-12".into(),
                magic_containers: None,
                database: None,
                storage: None,
                cdn: None,
            },
        ],
    }));

    json!({
        "services": enum_chain!(BunnyService: MagicContainers, CoreDatabase, GuildDatabase, Storage, Cdn),
        "current_statuses": enum_chain!(bunny_costs::CurrentStatus: Available, Partial, Unavailable),
        "sample_not_configured": bunny_costs::Provider::default(),
        "sample_unavailable": bunny_costs::Provider::Unavailable {
            reason: "invalid_collector_configuration",
        },
        "sample_configured": configured,
    })
}

fn build_session_and_enrollments_fixtures(expected: &Value) -> (Value, Value) {
    let access_body = fixture_checked!(
        expected, "/session/sample_access_roles_body",
        AccessRolesBody: roles, revision
    );
    let access_roles_resp = |roles, rev: &str, del: Option<Vec<String>>| AccessRolesResponse {
        roles,
        revision: rev.into(),
        ttl_secs: super::MEMBER_ROLES_TTL.as_secs(),
        case_delete_roles: del,
    };

    let session = json!({
        "guild_access_levels": enum_chain!(MeGuildAccess: None, Dashboard, Moderator, Settings, Manage),
        "access_levels": access_levels(),
        "preview_profiles": preview_profiles(),
        "discovery_checks": enum_chain!(DiscoveryCheck: ServerList, RoleAccess),
        "discovery_failure_reasons": enum_chain!(DiscoveryFailureReason: RateLimited, TimedOut, DiscordUnavailable, DatabaseUnavailable, Internal),
        "sample_me": MeResponse {
            user: MeUserWire {
                id: ID_ADMIN_S.into(),
                username: "admin_user".into(),
                global_name: Some("Admin User".into()),
                avatar_url: format!("https://cdn.discordapp.com/avatars/{ID_ADMIN_S}/abcdef0123456789.png"),
            },
            guilds: vec![MeGuildWire {
                id: ID_GUILD_S.into(),
                name: "Example Server".into(),
                icon: Some("icon_hash_1".into()),
                manage: true,
                access: MeGuildAccess::Manage,
                can_ban_members: true,
                can_delete_cases: true,
                can_handle_deletions: true,
                enrolled: true,
            }],
            enrollment_guilds: vec![MeEnrollmentGuildWire {
                id: ID_USER_S.into(),
                name: "Pending Server".into(),
                icon: None,
                enrolled: false,
                enrollment_status: ManagedServerStatus::Pending,
            }],
            enrollment_statuses: BTreeMap::from([(ID_GUILD_S.into(), ManagedServerStatus::SetUp)]),
            role_scope_missing: false,
            role_discovery_incomplete: true,
            discovery_failures: vec![MeDiscoveryFailureWire {
                check: DiscoveryCheck::RoleAccess,
                guild_id: Some(ID_MSG_S.into()),
                guild_name: Some("Role Server".into()),
                reason: DiscoveryFailureReason::RateLimited,
                retry_after: Some(30),
            }],
            is_bot_owner: false,
            is_system_admin: true,
            install_url: Some("https://discord.com/oauth2/authorize?client_id=1234567890".into()),
            can_enroll_server: true,
            can_request_server_enrollment: true,
            needs_server_approval: false,
            preview: Some(MePreviewWire {
                guild_id: ID_GUILD_S.into(),
                profile: PreviewProfile::Moderator,
            }),
        },
        "sample_logout": LogoutResponse { return_to: "/dashboard".into() },
        "sample_access_roles": access_roles_resp(
            vec![
                AccessRoleWire { role_id: ID_CHAN_S.into(), level: AccessLevel::Moderator },
                AccessRoleWire { role_id: ID_MSG_S.into(), level: AccessLevel::Settings },
            ],
            "rev_access_01",
            Some(vec![ID_ATT_S.into()]),
        ),
        "sample_access_roles_without_delete": access_roles_resp(
            vec![AccessRoleWire { role_id: ID_CHAN_S.into(), level: AccessLevel::Dashboard }],
            "rev_access_02",
            None,
        ),
        "sample_access_roles_save": AccessRolesSaveResponse {
            revision: "rev_access_03".into(),
            roles: vec![AccessRoleWire { role_id: ID_CHAN_S.into(), level: AccessLevel::Settings }],
        },
        "sample_access_roles_body": access_body,
    });

    let grant = ServerAdminGrant {
        user_id: ID_ADMIN,
        grant_id: HEX_01.into(),
        server_limit: 5,
    };
    let pending_req = || {
        enrollment_req(
            ID_USER,
            rep("a", 32),
            "Pending Server",
            ServerEnrollmentStatus::Pending,
            false,
        )
    };
    let approved_req = || {
        enrollment_req(
            ID_CHAN,
            rep("b", 32),
            "Approved Server",
            ServerEnrollmentStatus::Approved,
            true,
        )
    };
    let error_codes: Vec<_> = server_admin_errors()
        .into_iter()
        .map(|e| e.code())
        .collect();
    let enrollments = json!({
        "enrollment_statuses": enum_chain!(
            ServerEnrollmentStatus: Pending, Approved, Active, Ended, Denied
        ),
        "managed_server_statuses": enum_chain!(
            ManagedServerStatus: SetUp, Pending, BotNotInvited, NotEnrolled
        ),
        "managed_guild_roles": enum_chain!(ManagedGuildRole: Owner, Administrator, ManageServer),
        "admin_reviews": admin_reviews(),
        "error_codes": error_codes,
        "sample_enrollments": EnrollmentsResponse {
            grant: Some(grant.clone()),
            admin_request: Some(AdminRequestSummaryWire { denied: false }),
            requests: vec![pending_req(), approved_req()],
            unavailable_reservations: 1,
            guilds: vec![EnrollmentCandidateWire {
                id: ID_MSG_S.into(),
                name: "Candidate Server".into(),
            }],
            managed_servers: vec![
                ManagedServerWire {
                    id: ID_GUILD_S.into(),
                    name: "Example Server".into(),
                    icon: Some("icon_hash_1".into()),
                    status: ManagedServerStatus::SetUp,
                    role: ManagedGuildRole::Owner,
                    member_count: Some(1420),
                    can_request: false,
                    removal: Some(ServerEnrollmentRemoval {
                        enrollment_id: rep("c", 32),
                        request_id: Some(rep("d", 32)),
                    }),
                },
                ManagedServerWire {
                    id: ID_CHAN_S.into(),
                    name: "Approved Server".into(),
                    icon: None,
                    status: ManagedServerStatus::Pending,
                    role: ManagedGuildRole::Administrator,
                    member_count: None,
                    can_request: false,
                    removal: None,
                },
                ManagedServerWire {
                    id: ID_MSG_S.into(),
                    name: "Candidate Server".into(),
                    icon: None,
                    status: ManagedServerStatus::NotEnrolled,
                    role: ManagedGuildRole::ManageServer,
                    member_count: Some(250),
                    can_request: true,
                    removal: None,
                },
            ],
        },
        "sample_review_queue": EnrollmentReviewResponse {
            queue: ServerEnrollmentReviewQueue {
                admin_requests: vec![ServerAdminRequest {
                    user_id: ID_USER,
                    request_id: HEX_FE.into(),
                    origin_guild_id: ID_GUILD,
                    denied: false,
                }],
                requests: vec![pending_req()],
            },
            names: sample_names_map(),
        },
        "sample_admins_list": ServerAdminsListResponse {
            admins: vec![ManagedServerAdmin {
                grant,
                guilds: vec![approved_req()],
            }],
            names: BTreeMap::new(),
        },
        "sample_request_bodies": {
            "grant": fixture_checked!(expected, "/enrollments/sample_request_bodies/grant", GrantBody: user_id),
            "grant_revision": fixture_checked!(expected, "/enrollments/sample_request_bodies/grant_revision", GrantRevision: grant_id),
            "request_revision": fixture_checked!(expected, "/enrollments/sample_request_bodies/request_revision", RequestRevision: request_id),
            "submission": fixture_checked!(expected, "/enrollments/sample_request_bodies/submission", EnrollmentSubmission: grant_id),
            "remove": fixture_checked!(expected, "/enrollments/sample_request_bodies/remove", RemoveEnrollmentBody: enrollment_id, request_id),
            "set_limit": fixture_checked!(expected, "/enrollments/sample_request_bodies/set_limit", SetLimitBody: grant_id, server_limit),
            "revoke_guild": fixture_checked!(expected, "/enrollments/sample_request_bodies/revoke_guild", RevokeGuildBody: grant_id, request_id),
        },
    });

    (session, enrollments)
}

fn build_system_ops_and_server_names_fixtures(expected: &Value) -> (Value, Value) {
    let enrollment = fixture_checked!(
        expected, "/system_ops/sample_system_log_destinations/destinations/0/enrollment",
        GuildEnrollment: guild_id, id, joined_at_ns
    );

    let system_ops = json!({
        "sample_changed": ChangedResponse { changed: true },
        "sample_install_url": InstallUrlResponse {
            install_url: format!(
                "https://discord.com/oauth2/authorize?client_id=1234567890&guild_id={ID_GUILD_S}&disable_guild_select=true"
            ),
        },
        "sample_system_admins": SystemAdminsListResponse {
            admins: vec![SystemAdminGrant { user_id: ID_ADMIN, grant_id: HEX_01.into() }],
            names: sample_names_map(),
        },
        "sample_system_admin_bodies": {
            "grant": fixture_checked!(expected, "/system_ops/sample_system_admin_bodies/grant", SystemAdminGrantBody: user_id),
            "revoke": fixture_checked!(expected, "/system_ops/sample_system_admin_bodies/revoke", SystemAdminRevokeBody: grant_id),
        },
        "sample_system_log_destinations": Destinations {
            destinations: vec![
                SystemLogDestinationRow {
                    guild_id: ID_ADMIN,
                    guild_name: Some("Example Server".into()),
                    enrollment: Some(enrollment),
                    channel_id: Some(ID_CHAN_S.into()),
                    approved: true,
                },
                SystemLogDestinationRow {
                    guild_id: ID_USER,
                    guild_name: None,
                    enrollment: None,
                    channel_id: None,
                    approved: false,
                },
            ],
        },
        "sample_system_log_bodies": {
            "set": fixture_checked!(expected, "/system_ops/sample_system_log_bodies/set", SaveDestination: enrollment_id, channel_id),
            "clear": from_fixture::<SaveDestination>(expected, "/system_ops/sample_system_log_bodies/clear"),
        },
        "sample_preview_launch_body": fixture_checked!(expected, "/system_ops/sample_preview_launch_body", LaunchBody: guild_id, profile),
        "sample_preview_launch": PreviewLaunchResponse {
            token: format!("{HEX_01}{HEX_01}"),
            guild_id: ID_GUILD_S.into(),
            profile: PreviewProfile::Moderator,
            expires_in: 3600,
        },
        "sample_preview_exit": PreviewExitResponse { ok: true },
        "sample_legal": PublicDetails::from(&LegalConfig {
            operator_name: "  Example Ops  ".into(),
            privacy_contact: "privacy@example.invalid".into(),
            deletion_instructions: "   ".into(),
            subprocessors: vec!["Discord".into(), "   ".into(), "Bunny.net".into()],
            jurisdiction: "US-CA".into(),
            effective_date: "2026-02-20".into(),
        }),
        "sample_directory_overview": DirectoryOverviewResponse {
            servers: vec![
                OwnerServerRow {
                    guild_id: ID_ADMIN,
                    enrollment_id: "enr_01".into(),
                    joined_at_ns: 1_740_000_000_000_000_000,
                    active: true,
                    name: Some("Alpha".into()),
                    icon_hash: Some("a_1234567890abcdef".into()),
                    member_count: Some(120),
                    added_by: Some(ID_GUILD_S.into()),
                    added_by_name: Some("alice".into()),
                },
                OwnerServerRow {
                    guild_id: ID_USER,
                    enrollment_id: "enr_02".into(),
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
    });

    let mut sample_names_obj = ptr(expected, "/server_names/sample_names")
        .as_object()
        .expect("sample_names object")
        .clone();
    sample_names_obj.remove("media_preset_channel_kinds");
    let parsed_names: ServerNames = parse_json(Value::Object(sample_names_obj));
    assert_eq!(parsed_names.roles.len(), 1);
    assert_eq!(parsed_names.channels.len(), 1);
    assert_fields!(&parsed_names, ServerNames: roles, channels, onboarding_trap, observed_at_ms);
    assert_fields!(&parsed_names.roles[0], ServerRoleName: id, name, color, position, managed);
    assert_fields!(&parsed_names.channels[0], ServerChannelName: id, name, kind, parent_id, position);
    assert_fields!(
        parsed_names.onboarding_trap.as_ref().unwrap(),
        OnboardingTrapSetup: bot_can_kick, roles_at_or_above_bot, roles_with_grants,
        roles_with_member_grants
    );

    let server_names = json!({
        "channel_kinds": SERVER_CHANNEL_KINDS,
        "media_preset_channel_kinds": MEDIA_PRESET_CHANNEL_KINDS,
        "sample_names": ServerNamesResponse {
            names: parsed_names,
            media_preset_channel_kinds: MEDIA_PRESET_CHANNEL_KINDS,
        },
        "sample_empty_names": ServerNamesResponse {
            names: ServerNames::default(),
            media_preset_channel_kinds: MEDIA_PRESET_CHANNEL_KINDS,
        },
    });

    (system_ops, server_names)
}

async fn build_live_contract_fixtures(expected: &Value) -> Value {
    let action_payloads = variant_chain!(
        Action::Ban { .. } => Action::Ban {
            user_id: ID_USER,
            reason: "spam".into(),
            delete_message_days: 1,
            duration_minutes: Some(60),
        },
        Action::Unban { .. } => Action::Unban {
            user_id: ID_USER,
            reason: "appeal accepted".into(),
        },
        Action::SetLogChannel { .. } => Action::SetLogChannel {
            event: "member_ban".into(),
            channel_id: Some(ID_CHAN),
        },
        Action::MemberSync { .. } => Action::MemberSync {
            operation: MemberSyncOperation::Reconcile,
        },
        Action::LeaveGuild {} => Action::LeaveGuild {},
    );
    let sample_action: BotAction = from_fixture(expected, "/bot_actions/sample_action");
    assert_eq!(sample_action.action, action_payloads[0]);

    let mut save_errors = serde_json::Map::new();
    for err in enum_chain!(save::SaveError: Pending, Unknown, Expired) {
        let key = match err {
            save::SaveError::Pending => "pending",
            save::SaveError::Unknown => "unknown",
            save::SaveError::Expired => "expired",
        };
        save_errors.insert(key.into(), save_error_wire(err).await);
    }

    let names = sample_names_map();
    let platform_analytics = build_platform_analytics();
    let sample_directory_totals = dir_totals(
        DirectoryCoverage::Uncertain,
        Some("bot restarted"),
        Some(1_739_999_400_000),
        Some("awaiting scheduled reconciliation"),
        Some(1_740_000_600_000),
    );
    let sample_ban = fixture_checked!(
        expected, "/bans/sample_ban",
        BanRow: id, guild_id, user_id, user_name, user_display_name, moderator_id,
        moderator_name, reason, created_at, active, edited_reason, reason_edited_by,
        reason_edited_at
    );
    let sample_ban_moderator = BanListModerator {
        id: ID_USER,
        name: Some("Moderator".into()),
    };
    let sample_reason_edit = fixture_checked!(
        expected, "/bans/sample_reason_edit",
        BanReasonEdit: changed, reason
    );
    let sample_event = fixture_checked!(
        expected, "/audit/sample_event",
        EventRow: id, guild_id, event_type, user_id, actor_id, data, created_at
    );
    let events_responses = variant_chain!(
        EventsResponse::Legacy(_) => EventsResponse::Legacy(vec![sample_event.clone()]),
        EventsResponse::Paged { .. } => EventsResponse::Paged {
            events: vec![sample_event.clone()],
            names: names.clone(),
            next_cursor: Some("cursor_events_02".into()),
        },
    );
    let (session, enrollments) = build_session_and_enrollments_fixtures(expected);
    let (system_ops, server_names) = build_system_ops_and_server_names_fixtures(expected);

    json!({
        "deletions": build_deletions_fixture(expected),
        "bot_actions": {
            "states": BOT_ACTION_STATES,
            "member_sync_operations": enum_chain!(MemberSyncOperation: Pause, Resume, Retry, Reconcile),
            "sample_action_payloads": action_payloads,
            "sample_action": sample_action,
        },
        "save_errors": Value::Object(save_errors),
        "resources": build_resources_fixture(),
        "list_controls": { "sort_directions": sort_directions() },
        "cases": build_cases_fixture(expected, &names),
        "database_usage": build_database_usage_fixture(),
        "platform_analytics": build_platform_fixture(&platform_analytics),
        "config": build_config_fixture(expected, &platform_analytics, &sample_directory_totals),
        "administration": build_administration_fixture(expected),
        "members": build_members_fixture(&sample_directory_totals),
        "bans": {
            "sorts": ban_list_sorts(),
            "statuses": ban_list_statuses(),
            "event_sorts": event_list_sorts(),
            "sample_ban": sample_ban,
            "sample_moderator": sample_ban_moderator,
            "sample_reason_edit": sample_reason_edit,
            "sample_bans_response": BansResponse {
                bans: vec![sample_ban],
                names,
                total: Some(1),
                next_cursor: Some("cursor_bans_02".into()),
                moderators: vec![sample_ban_moderator],
            },
        },
        "audit": {
            "extra_event_types": AUDIT_EXTRA_EVENT_TYPES,
            "sample_event": sample_event,
            "sample_events_responses": events_responses,
        },
        "bunny_costs": build_bunny_costs_fixture(expected),
        "session": session,
        "enrollments": enrollments,
        "system_ops": system_ops,
        "server_names": server_names,
    })
}

fn assert_wire_invariants(actual: &Value) {
    // Private fields and skip_serializing_if defaults must stay omitted from the wire.
    for path in [
        "/bot_actions/sample_action/claim",
        "/bot_actions/sample_action/server_admin_request_id",
        "/cases/sample_case/ban_attempt_tag",
        "/config/sample_plan_command/grant_roles",
        "/config/sample_plan_command/builtin_override",
        "/administration/sample_updates_snapshot/compatibility/api/reason",
        "/members/sample_clean_directory_totals/reconciliation_reason",
        "/members/sample_clean_directory_totals/gap_at",
        "/members/sample_clean_directory_totals/status_reason",
        "/members/sample_clean_directory_totals/next_attempt_at",
        "/bunny_costs/sample_configured/magic_containers/projection_partial",
        "/bunny_costs/sample_configured/history/0/magic_containers/resource_changed",
        "/bunny_costs/sample_configured/history/1/cdn",
        "/session/sample_access_roles_without_delete/case_delete_roles",
        "/server_names/sample_empty_names/onboarding_trap",
        "/server_names/sample_empty_names/observed_at_ms",
        "/platform_analytics/sample_analytics_without_members/members",
        "/cases/sample_history_response/history/0/entry/actor_removed",
        "/deletions/sample_owner_create_responses/0/guilds/2/code",
        "/deletions/sample_owner_create_responses/0/guilds/2/request_id",
        "/config/sample_guild_config/settings_override/bot_name",
        "/config/sample_guild_config/badwords/0/error",
        "/config/sample_rule_mutation_responses/1/config_patch",
        "/config/sample_guild_stats_responses/1/cases",
        "/config/sample_guild_analytics_response/moderators/1/name",
    ] {
        let (parent, field) = path.rsplit_once('/').expect("pointer with parent");
        assert!(
            ptr(actual, parent).get(field).is_none(),
            "{path} must stay omitted"
        );
    }

    for path in [
        "/session/sample_access_roles/case_delete_roles",
        "/platform_analytics/sample_analytics_with_members/members",
    ] {
        let (parent, field) = path.rsplit_once('/').expect("pointer with parent");
        assert!(
            ptr(actual, parent).get(field).is_some(),
            "{path} must be present"
        );
    }

    // String snowflakes, nanosecond timestamps, explicit booleans, and legal trimming.
    let admin_str = json!(ID_ADMIN_S);
    for path in [
        "/administration/sample_backup_audit/actor_user_id",
        "/bans/sample_ban/guild_id",
        "/audit/sample_event/guild_id",
        "/enrollments/sample_admins_list/admins/0/user_id",
        "/system_ops/sample_system_admins/admins/0/user_id",
        "/system_ops/sample_system_log_destinations/destinations/0/guild_id",
        "/system_ops/sample_directory_overview/servers/0/guild_id",
        "/config/sample_guild_config/badwords/0/guild_id",
        "/config/sample_guild_config/known_spam/0/guild_id",
        "/config/sample_guild_analytics_response/moderators/0/moderator_id",
    ] {
        assert_eq!(ptr(actual, path), &admin_str, "string snowflake at {path}");
    }
    let guild_str = json!(ID_GUILD_S);
    for path in [
        "/bans/sample_ban/user_id",
        "/audit/sample_event/user_id",
        "/enrollments/sample_review_queue/admin_requests/0/origin_guild_id",
    ] {
        assert_eq!(ptr(actual, path), &guild_str, "string snowflake at {path}");
    }
    let user_str = json!(ID_USER_S);
    for path in ["/bans/sample_moderator/id", "/audit/sample_event/actor_id"] {
        assert_eq!(ptr(actual, path), &user_str, "string snowflake at {path}");
    }
    let joined_ns = json!("1740000000000000000");
    for path in [
        "/system_ops/sample_system_log_destinations/destinations/0/enrollment/joined_at_ns",
        "/system_ops/sample_directory_overview/servers/0/joined_at_ns",
    ] {
        assert_eq!(
            ptr(actual, path),
            &joined_ns,
            "string joined_at_ns at {path}"
        );
    }
    for path in [
        "/bunny_costs/sample_configured/database/projection_partial",
        "/cases/sample_history_response/history/3/entry/actor_removed",
    ] {
        assert_eq!(ptr(actual, path), &json!(true), "true flag at {path}");
    }
    for (path, expected_val) in [
        (
            "/enrollments/sample_admins_list/admins/0/grant_id",
            json!(HEX_01),
        ),
        (
            "/system_ops/sample_legal/operator_name",
            json!("Example Ops"),
        ),
        (
            "/system_ops/sample_legal/deletion_instructions",
            json!(null),
        ),
        (
            "/config/sample_guild_config/known_spam/0/id",
            json!("9007199254740995"),
        ),
    ] {
        assert_eq!(ptr(actual, path), &expected_val, "wire value at {path}");
    }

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
}

fn assert_query_and_enum_contracts(actual: &Value, expected: &Value) {
    for method in ptr_arr(expected, "/deletions/verification_methods") {
        let parsed: VerifyBody = parse_json(json!({ "method": method }));
        assert_eq!(serde_json::to_value(parsed.method).unwrap(), *method);
    }

    for dir in ptr_arr(expected, "/list_controls/sort_directions") {
        let canonical: ListQuery<String, String> = parse_json(json!({
            "after": "cursor_1", "subject": ID_GUILD_S, "actor": ID_ADMIN_S,
            "outcome": "open", "q": "spam", "from": "2026-01-01",
            "to": "2026-01-31", "sort": "created", "dir": dir,
        }));
        assert_eq!(canonical.outcome.as_deref(), Some("open"));
        let legacy: ListQuery<String, String> =
            parse_json(json!({ "status": "resolved", "dir": dir }));
        assert_eq!(legacy.outcome.as_deref(), Some("resolved"));
    }

    for (path, param) in [("/cases/actions", "action"), ("/cases/outcomes", "outcome")] {
        for item in ptr_arr(expected, path) {
            let _: CasePage = parse_query(&format!(
                "/api/guilds/1/cases?{param}={}",
                item.as_str().unwrap()
            ));
        }
    }
    for sort in ptr_arr(expected, "/cases/sorts") {
        for dir in ptr_arr(expected, "/list_controls/sort_directions") {
            let _: CasePage = parse_query(&format!(
                "/api/guilds/1/cases?sort={}&dir={}",
                sort.as_str().unwrap(),
                dir.as_str().unwrap(),
            ));
        }
    }

    let observed_statuses: Vec<Value> = [
        (Some(PRESSURE_BYTES - 1), false, false),
        (Some(PRESSURE_BYTES), false, false),
        (Some(SNAPSHOT_PAUSE_BYTES), false, false),
        (Some(GROWTH_STOP_BYTES), false, false),
        (Some(1), false, true),
        (Some(1), true, false),
        (None, false, false),
    ]
    .into_iter()
    .map(|(bytes, stale, growth_paused)| {
        let record = measured_usage(
            "core",
            usage::DatabaseKind::Core,
            None,
            bytes.map(minimal_db_usage),
            stale,
            None,
            growth_paused,
        );
        serde_json::to_value(record.status).unwrap()
    })
    .collect();
    assert_eq!(
        Value::Array(observed_statuses),
        actual["database_usage"]["health_statuses"],
        "usage::measured_at must emit every UsageHealthStatus variant"
    );

    let observed_launcher_states: Vec<Value> =
        ptr_arr(actual, "/administration/sample_launcher_statuses")
            .iter()
            .map(|entry| entry["state"].clone())
            .collect();
    assert_eq!(
        Value::Array(observed_launcher_states),
        actual["administration"]["launcher_states"],
        "launcher_status must emit every LauncherStatusState variant"
    );

    for action in ptr_arr(expected, "/administration/backup_audit_actions") {
        let raw = action.as_str().unwrap();
        let parsed: BackupAuditAction = parse_json(action.clone());
        assert_eq!(parsed.as_str(), raw);
        assert_eq!(BackupAuditAction::parse(raw).unwrap(), parsed);
    }
    for outcome in ptr_arr(expected, "/administration/backup_audit_outcomes") {
        let raw = outcome.as_str().unwrap();
        let parsed: BackupAuditOutcome = parse_json(outcome.clone());
        assert_eq!(parsed.as_str(), raw);
        assert_eq!(BackupAuditOutcome::parse(raw).unwrap(), parsed);
    }

    for status in member_status_filters() {
        let s = enum_str(status);
        for sort in member_sorts() {
            let so = enum_str(sort);
            for dir in sort_directions() {
                let d = enum_str(dir);
                let parsed: MembersQuery = parse_query(&format!(
                    "/api/guilds/1/members?q=alice&after=cursor_m1&status={s}&sort={so}&dir={d}&include_total=true&from=2026-01-01&to=2026-01-31&limit=25"
                ));
                assert_eq!(parsed.q.as_deref(), Some("alice"));
                assert_eq!(parsed.after.as_deref(), Some("cursor_m1"));
                assert_eq!(parsed.status, Some(status));
                assert_eq!(parsed.sort.as_deref(), Some(so.as_str()));
                assert_eq!(parsed.dir, Some(dir));
                assert!(parsed.include_total);
                assert_eq!(parsed.joined_from.as_deref(), Some("2026-01-01"));
                assert_eq!(parsed.joined_to.as_deref(), Some("2026-01-31"));
                assert_eq!(parsed.limit, Some(25));
            }
        }
    }
    let hist: HistoryQuery = parse_query(&format!(
        "/api/guilds/1/members/{ID_GUILD_S}/history?after=cursor_1&limit=20"
    ));
    assert_eq!(hist.after.as_deref(), Some("cursor_1"));
    assert_eq!(hist.limit, Some(20));

    for sort in ban_list_sorts() {
        let so = enum_str(sort);
        for status in ban_list_statuses() {
            let st = enum_str(status);
            for dir in sort_directions() {
                let d = enum_str(dir);
                let parsed: BansQuery = parse_query(&format!(
                    "/api/guilds/1/bans?sort={so}&status={st}&dir={d}&skip_metadata=true&reason=spam&limit=50"
                ));
                assert_eq!(parsed.list.sort, Some(sort));
                assert_eq!(parsed.list.outcome, Some(status));
                assert_eq!(parsed.list.dir, Some(dir));
                assert!(parsed.skip_metadata);
                assert_eq!(parsed.reason.as_deref(), Some("spam"));
                assert_eq!(parsed.limit, Some(50));
            }
        }
    }
    for sort in event_list_sorts() {
        let so = enum_str(sort);
        for dir in sort_directions() {
            let d = enum_str(dir);
            let parsed: EventsQuery = parse_query(&format!(
                "/api/guilds/1/events?sort={so}&dir={d}&event=member_ban&user={ID_GUILD_S}&limit=25"
            ));
            assert_eq!(parsed.list.sort, Some(sort));
            assert_eq!(parsed.list.dir, Some(dir));
            assert_eq!(parsed.event.as_deref(), Some("member_ban"));
            assert_eq!(parsed.user, Some(ID_GUILD_U64));
            assert_eq!(parsed.limit, Some(25));
        }
    }

    assert!(
        parse_query::<AccessRolesRead>("/api/guilds/1/access-roles?include_case_delete_roles=true")
            .include_case_delete_roles
    );
    assert!(
        !parse_query::<AccessRolesRead>("/api/guilds/1/access-roles").include_case_delete_roles
    );

    let pq: PlatformQuery = parse_query("/api/platform/analytics?days=30&include_members=false");
    assert_eq!(pq.days, Some(30));
    assert_eq!(pq.include_members, Some(false));

    let cdp: CaseDetailPage = parse_query("/api/guilds/1/cases/c1/history?after=seq_1&limit=25");
    assert_eq!(cdp.after.as_deref(), Some("seq_1"));
    assert_eq!(cdp.limit, Some(25));

    for decision in admin_reviews() {
        assert_eq!(
            parse_json::<AdminReview>(serde_json::to_value(decision).unwrap()),
            decision
        );
    }
    for error in server_admin_errors() {
        assert_eq!(ServerAdminError::from_code(error.code()), Some(error));
    }
    for profile in preview_profiles() {
        let profile_json = serde_json::to_value(profile).unwrap();
        assert_eq!(
            PreviewProfile::parse(profile_json.as_str().unwrap())
                .map(|p| serde_json::to_value(p).unwrap()),
            Some(profile_json)
        );
    }
    assert!(
        PreviewProfile::parse("unknown_profile").is_none(),
        "PreviewProfile::parse must reject unsupported profiles"
    );
}

fn assert_request_body_contracts(expected: &Value) {
    let digest = sha256("a");
    assert_eq!(
        parse_json::<CheckRequest>(json!({ "component": "api" })).component,
        "api"
    );

    let policy: PolicyRequest =
        parse_json(json!({ "component": "api", "channel": "stable", "cadence": "weekly" }));
    assert_eq!(policy.component, "api");
    assert_eq!(policy.channel, "stable");
    assert_eq!(policy.cadence, "weekly");
    assert_eq!(
        parse_json::<AlertChannelRequest>(json!({ "channel_id": ID_GUILD_S })).channel_id,
        ID_GUILD_S
    );

    let inst_l: InstallRequest =
        parse_json(json!({ "component": "api", "digest": digest, "launcher": true }));
    assert_eq!(inst_l.component, "api");
    assert_eq!(inst_l.digest, digest);
    assert!(inst_l.launcher);
    assert!(
        !parse_json::<InstallRequest>(json!({ "component": "api", "digest": digest })).launcher
    );

    let exp: ExportRequest = parse_json(json!({ "include_evidence": false, "password": "secret" }));
    assert!(!exp.include_evidence);
    assert_eq!(exp.password.as_deref(), Some("secret"));
    let unl: UnlockRequest = parse_json(json!({ "preview_id": "prev_01", "password": "secret" }));
    assert_eq!(unl.preview_id, "prev_01");
    assert_eq!(unl.password, "secret");
    assert_eq!(
        parse_json::<CancelRestoreRequest>(json!({ "preview_id": "prev_01" })).preview_id,
        "prev_01"
    );
    let phrase = confirmation_phrase_for_checksum(&rep("e", 64));
    let apply: ApplyRestoreRequest =
        parse_json(json!({ "preview_id": "prev_01", "confirmation": phrase }));
    assert_eq!(apply.preview_id, "prev_01");
    assert_eq!(apply.confirmation, phrase);

    let names: MemberNamesBody = parse_json(json!({ "user_ids": [ID_GUILD_S, ID_ADMIN_S] }));
    assert_eq!(names.user_ids, vec![ID_GUILD_S, ID_ADMIN_S]);
    let sync: SyncActionBody =
        parse_json(json!({ "request_id": "req_sync_1", "operation": "reconcile" }));
    assert_eq!(sync.request_id, "req_sync_1");
    assert_eq!(sync.operation, MemberSyncOperation::Reconcile);

    let ban: BanBody = parse_json(json!({
        "request_id": "req_ban_1", "user_id": ID_GUILD_S, "reason": "Repeated spam",
        "delete_message_days": 3, "duration_minutes": 1440,
    }));
    assert_eq!(ban.request_id, "req_ban_1");
    assert_eq!(ban.user_id, ID_GUILD_U64);
    assert_eq!(ban.reason.as_deref(), Some("Repeated spam"));
    assert_eq!(ban.delete_message_days, 3);
    assert_eq!(ban.duration_minutes, Some(1440));
    assert_eq!(
        parse_json::<BanReasonBody>(json!({ "reason": "Updated moderation reason" })).reason,
        "Updated moderation reason"
    );

    for level in access_levels() {
        let body: AccessRolesBody = parse_json(json!({
            "roles": [{ "role_id": ID_CHAN_S, "level": serde_json::to_value(level).unwrap() }],
            "revision": "rev_access_01",
        }));
        assert_eq!(body.revision, "rev_access_01");
        assert_eq!(
            body.roles,
            vec![AccessRoleWire {
                role_id: ID_CHAN_S.into(),
                level
            }]
        );
    }

    assert_eq!(
        from_fixture::<GrantBody>(expected, "/enrollments/sample_request_bodies/grant").user_id,
        ID_ADMIN_S
    );
    assert_eq!(
        from_fixture::<GrantRevision>(
            expected,
            "/enrollments/sample_request_bodies/grant_revision"
        )
        .grant_id,
        HEX_01
    );
    assert_eq!(
        from_fixture::<RequestRevision>(
            expected,
            "/enrollments/sample_request_bodies/request_revision"
        )
        .request_id,
        rep("a", 32)
    );
    assert_eq!(
        from_fixture::<EnrollmentSubmission>(
            expected,
            "/enrollments/sample_request_bodies/submission"
        )
        .grant_id
        .as_deref(),
        Some(HEX_01)
    );
    assert_eq!(parse_json::<EnrollmentSubmission>(json!({})).grant_id, None);
    let remove_body: RemoveEnrollmentBody =
        from_fixture(expected, "/enrollments/sample_request_bodies/remove");
    assert_eq!(remove_body.enrollment_id, rep("c", 32));
    assert_eq!(
        remove_body.request_id.as_deref(),
        Some(rep("d", 32).as_str())
    );
    let limit_body: SetLimitBody =
        from_fixture(expected, "/enrollments/sample_request_bodies/set_limit");
    assert_eq!(limit_body.grant_id, HEX_01);
    assert_eq!(limit_body.server_limit, 5);
    let revoke_guild_body: RevokeGuildBody =
        from_fixture(expected, "/enrollments/sample_request_bodies/revoke_guild");
    assert_eq!(revoke_guild_body.grant_id, HEX_01);
    assert_eq!(revoke_guild_body.request_id, rep("b", 32));

    assert_eq!(
        from_fixture::<SystemAdminGrantBody>(
            expected,
            "/system_ops/sample_system_admin_bodies/grant"
        )
        .user_id,
        ID_ADMIN_S
    );
    assert_eq!(
        from_fixture::<SystemAdminRevokeBody>(
            expected,
            "/system_ops/sample_system_admin_bodies/revoke"
        )
        .grant_id,
        HEX_01
    );

    let log_set: SaveDestination =
        from_fixture(expected, "/system_ops/sample_system_log_bodies/set");
    assert_eq!(log_set.enrollment_id, "enr_01");
    assert_eq!(
        parse_channel_id(log_set.channel_id)
            .map_err(|e| e.0)
            .unwrap(),
        Some(ID_CHAN)
    );
    let log_clear: SaveDestination =
        from_fixture(expected, "/system_ops/sample_system_log_bodies/clear");
    assert_eq!(log_clear.enrollment_id, "enr_01");
    assert_eq!(
        parse_channel_id(log_clear.channel_id)
            .map_err(|e| e.0)
            .unwrap(),
        None
    );
    assert!(
        parse_channel_id(json!(ID_CHAN)).is_err(),
        "reject integer channel_id"
    );
    assert!(
        parse_channel_id(json!(true)).is_err(),
        "reject boolean channel_id"
    );
    assert_rejects_json::<SaveDestination>(
        json!({ "enrollment_id": "enr_01" }),
        "missing channel_id",
    );

    let launch_body: LaunchBody = from_fixture(expected, "/system_ops/sample_preview_launch_body");
    assert_eq!(launch_body.guild_id, ID_GUILD_S);
    assert_eq!(launch_body.profile.as_deref(), Some("moderator"));

    assert_eq!(
        parse_json::<LeaveBody>(json!({ "request_id": "req_leave_01" })).request_id,
        "req_leave_01"
    );
    assert_rejects_json::<LeaveBody>(
        json!({ "request_id": "req_leave_01", "extra": 1 }),
        "unknown field",
    );

    let note: NoteBody =
        parse_json(json!({ "entry_id": "entry_01", "text": "Investigated by moderator" }));
    assert_eq!(note.entry_id, "entry_01");
    assert_eq!(note.text, "Investigated by moderator");
    let del_roles: CaseDeleteRolesBody =
        parse_json(json!({ "roles": [ID_ROLE_S], "revision": "rev_case_del_01" }));
    assert_eq!(del_roles.roles, vec![ID_ROLE_S]);
    assert_eq!(del_roles.revision, "rev_case_del_01");

    assert_eq!(
        parse_json::<CreateBody>(json!({ "subject_id": ID_GUILD_S })).subject_id,
        ID_GUILD_S
    );
    assert_rejects_json::<CreateBody>(
        json!({ "subject_id": ID_GUILD_S, "extra": true }),
        "unknown field",
    );
    let confirm: OwnerConfirmBody =
        parse_json(json!({ "guilds": [ID_GUILD_S], "subject_id": ID_ADMIN_S }));
    assert_eq!(confirm.guilds, vec![ID_GUILD_S]);
    assert_eq!(confirm.subject_id, ID_ADMIN_S);
    assert_rejects_json::<OwnerConfirmBody>(
        json!({ "guilds": [ID_GUILD_S], "subject_id": ID_ADMIN_S, "extra": 1 }),
        "unknown field",
    );
}

#[tokio::test]
async fn api_contract_fixtures_match_live_rust_serializers() {
    let expected: Value =
        serde_json::from_str(include_str!("api_contract_fixtures.json")).expect("valid fixture");
    let actual = build_live_contract_fixtures(&expected).await;
    assert_eq!(
        actual, expected,
        "api_contract_fixtures.json drifted from live Rust API serialization; update api_contract_fixtures.json and frontend/api-types.d.ts together"
    );

    assert_wire_invariants(&actual);

    assert_array_roundtrip::<Action>(&expected, "/bot_actions/sample_action_payloads");
    assert_array_roundtrip::<CaseSource>(&expected, "/cases/sample_sources");
    assert_array_roundtrip::<Behavior>(&expected, "/config/sample_behaviors");
    assert_array_roundtrip::<PlanStep>(&expected, "/config/sample_plan_steps");
    assert_eq!(
        from_fixture::<GuildSettings>(&expected, "/config/default_settings"),
        GuildSettings::default()
    );

    assert_query_and_enum_contracts(&actual, &expected);
    assert_request_body_contracts(&expected);
}
