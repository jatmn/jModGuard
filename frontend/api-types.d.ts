/**
 * Canonical Rust <-> Frontend JSON wire contract types.
 *
 * Verified at compile time against `crates/api/src/web/api_contract_fixtures.json`
 * (which is verified against live Rust `serde_json` serializers by
 * `crates/api/src/web/api_contract_tests.rs`).
 */

export type DeletionOrigin = "guild" | "operator";

export type DeletionState = "verifying" | "verified" | "queued" | "attention" | "complete";

export type VerificationMethod =
  | "discord_dm"
  | "server_message"
  | "signed_in_ticket"
  | "other_channel";

export interface ErasureCounts {
  readonly directory_entries: number;
  readonly message_snapshots: number;
  readonly cases_redacted: number;
  readonly history_entries: number;
  readonly evidence_items: number;
  readonly audit_records: number;
  readonly core_records: number;
  readonly retained_active_bans: number;
}

export interface DeletionRequest {
  readonly request_id: string;
  readonly origin: DeletionOrigin;
  readonly state: DeletionState;
  readonly subject_id: string | null;
  readonly created_by: string;
  readonly created_at_ms: number;
  readonly verified_by: string | null;
  readonly verified_at_ms: number | null;
  readonly verification: VerificationMethod | null;
  readonly confirmed_by: string | null;
  readonly confirmed_at_ms: number | null;
  readonly attempts: number;
  readonly attention: string | null;
  readonly result: ErasureCounts;
  readonly updated_at_ms: number;
  readonly completed_at_ms: number | null;
  readonly expires_at_ms: number | null;
}

export interface ErasurePreview {
  readonly directory_entries: number;
  readonly message_snapshots: number;
  readonly cases_about: number;
  readonly cases_mentioning: number;
  readonly history_entries: number;
  readonly evidence_items: number;
  readonly audit_records: number;
  readonly moderation_in_progress: boolean;
}

export type BotActionState =
  | "pending"
  | "claimed"
  | "running"
  | "succeeded"
  | "failed"
  | "uncertain"
  | "cancelled"
  | "expired";

export type MemberSyncOperation = "pause" | "resume" | "retry" | "reconcile";

export type BotActionPayload =
  | {
      readonly kind: "ban";
      readonly user_id: string;
      readonly reason: string;
      readonly delete_message_days: number;
      readonly duration_minutes?: number;
    }
  | {
      readonly kind: "unban";
      readonly user_id: string;
      readonly reason: string;
    }
  | {
      readonly kind: "set_log_channel";
      readonly event: string;
      readonly channel_id: string | null;
    }
  | {
      readonly kind: "member_sync";
      readonly operation: MemberSyncOperation;
    }
  | {
      readonly kind: "leave_guild";
    };

export interface BotActionRecord {
  readonly id: string;
  readonly guild_id: string;
  readonly actor_id: string;
  readonly action: BotActionPayload;
  /** Known `BotActionState` literals plus unrecognized stored strings (`ActionState::Other`). */
  readonly state: BotActionState | (string & {});
  readonly outcome: string | null;
  readonly enrollment_id: string | null;
  readonly joined_at_ns: string | null;
  readonly created_at: number;
  readonly expires_at: number;
}

export type SaveErrorCode = "save_pending" | "save_unknown" | "save_expired";

export interface SaveErrorWire {
  readonly status: number;
  readonly body: {
    readonly code: SaveErrorCode;
    readonly error: string;
  };
}

export type CpuLimit = "Unlimited" | { readonly Millicores: number };

export type MemoryLimit = "Unlimited" | { readonly Bytes: number };

export type MemorySource = "CgroupStat" | "CgroupUsage";

export interface ResourceMemoryUse {
  readonly program_bytes: number;
  readonly limit: MemoryLimit;
  readonly source: MemorySource;
}

export interface ResourceDiskUse {
  readonly kind: string;
  readonly path: string | null;
  readonly bytes: number | null;
  readonly limit_bytes: number | null;
  readonly complete: boolean;
  readonly reason: string | null;
}

export interface ResourceProcessInfo {
  readonly version: string;
  readonly commit: string | null;
  readonly started_at_ms: number;
  readonly pod: string | null;
  readonly region: string | null;
  readonly ready: boolean;
  readonly cpu_limit: CpuLimit | null;
  readonly schedulable_cpus: number | null;
}

export interface ResourceCurrentAvailable {
  readonly availability: "available" | "unavailable";
  readonly stale: boolean;
  readonly sampled_at_ms: number | null;
  readonly interval_ms: number;
  readonly info: ResourceProcessInfo;
  readonly cpu_tenths: number | null;
  readonly memory: ResourceMemoryUse | null;
  readonly disk: readonly ResourceDiskUse[];
  readonly gauges: Readonly<Record<string, number>>;
  readonly age_ms: number | null;
  readonly stale_after_ms: number;
  readonly uptime_ms: number | null;
}

export interface ResourceCurrentUnavailable {
  readonly availability: "unavailable";
  readonly stale: boolean;
}

export type ResourceCurrentProcess = ResourceCurrentAvailable | ResourceCurrentUnavailable;

export type SortDirection = "asc" | "desc";

export type CaseAction =
  | "ban"
  | "delete"
  | "kick"
  | "warning"
  | "timeout"
  | "unban"
  | "timeout_removal";

export type CaseOutcome = "attempted" | "succeeded" | "failed" | "uncertain";

export type CaseSourceKind = "application" | "gateway_observation" | "discord_audit";

export type CaseSort = "date" | "case" | "action" | "subject" | "actor" | "outcome";

export type CaseSource =
  | { readonly application: { readonly operation_id: string } }
  | { readonly gateway_observation: { readonly observation_id: string } }
  | { readonly discord_audit: { readonly entry_id: string } };

export interface CaseTextEvidence {
  readonly channel_id: string;
  readonly message_id: string;
  readonly author_id: string;
  readonly occurred_at_ms: number;
  readonly text: string;
}

export type CaseEvidence = "unavailable" | { readonly text: readonly CaseTextEvidence[] };

export interface CaseRedaction {
  readonly subject?: boolean;
  readonly actor?: boolean;
  readonly reason?: boolean;
  readonly evidence?: boolean;
  readonly mentions?: boolean;
}

export interface CaseSummary {
  readonly action: CaseAction;
  readonly outcome: CaseOutcome;
  readonly subject_id: string;
  readonly actor_id: string | null;
  readonly source_kind: CaseSourceKind;
  readonly occurred_at_ms: number;
  readonly subject_redacted?: boolean;
  readonly actor_redacted?: boolean;
}

export interface CaseData {
  readonly source: CaseSource;
  readonly action: CaseAction;
  readonly outcome: CaseOutcome;
  readonly subject_id: string;
  readonly actor_id: string | null;
  readonly occurred_at_ms: number;
  readonly reason: string | null;
  readonly evidence: CaseEvidence;
  readonly redacted?: CaseRedaction;
}

export type DatabaseUsageKind = "core" | "guild";

export type DatabaseUsageStatus =
  | "normal"
  | "pressure"
  | "capture_paused"
  | "growth_stopped"
  | "application_paused"
  | "stale"
  | "unavailable";

export type BreakdownQuality = "measured" | "estimated" | "unavailable";

export type DatabaseStorePolicy =
  | { readonly kind: "shared" }
  | { readonly kind: "dedicated"; readonly guild_id: string };

export interface DatabaseUsageCategories {
  readonly snapshot_data_bytes: number | null;
  readonly moderation_evidence_data_bytes: number | null;
  readonly configuration_data_bytes: number | null;
  readonly operational_data_bytes: number | null;
  readonly index_bytes: number | null;
  readonly reusable_bytes: number;
  readonly system_unattributed_bytes: number | null;
}

export type UsageCategoryKey = keyof DatabaseUsageCategories;

export interface DatabaseSnapshotHealth {
  readonly epoch: number;
  readonly state: string;
  readonly reason: string | null;
  readonly capacity_paused: boolean;
  readonly last_observed_at_ms: number | null;
  readonly last_cleanup_at_ms: number | null;
  readonly lost_count: number;
  readonly expired_count: number;
  readonly evicted_count: number;
  readonly counters_reset_at_ms: number | null;
  readonly estimated_snapshot_bytes: number;
  readonly updated_at_ms: number | null;
}

export interface DatabaseUsageDetails {
  readonly sampled_at: number;
  readonly allocated_bytes: number;
  readonly page_count: number;
  readonly page_size: number;
  readonly freelist_count: number;
  readonly reusable_bytes: number;
  readonly snapshot_count: number | null;
  readonly snapshot_logical_bytes: number | null;
  readonly snapshot_health: DatabaseSnapshotHealth | null;
  readonly oldest_snapshot_at_ms: number | null;
  readonly breakdown_quality: BreakdownQuality;
  readonly breakdown_error_code: string | null;
  readonly category_sampled_at: number | null;
  readonly categories: DatabaseUsageCategories;
}

export interface DatabaseUsagePolicyLimits {
  readonly provider_hard_limit_bytes: number;
  readonly pressure_bytes: number;
  readonly capture_pause_bytes: number;
  readonly growth_stop_bytes: number;
  readonly snapshot_budget_bytes: number;
  readonly effective_snapshot_allowance_bytes: number | null;
}

export interface DatabaseUsageMeasurement {
  readonly source: string;
  readonly sampled_at: number | null;
  readonly last_success_at: number | null;
  readonly stale: boolean;
  readonly capability: "available" | "unavailable";
  readonly error_code: string | null;
}

export interface DatabaseUsageProviderBytes {
  readonly bytes: number | null;
  readonly sampled_at: number | null;
  readonly source: string;
}

export interface DatabaseUsageAdmission {
  readonly api_process_growth_paused: boolean | null;
  readonly api_startup_deferred: boolean | null;
  readonly api_reason: string | null;
  readonly bot_cross_process_guard: string;
  readonly last_successful_check_at: number | null;
  readonly last_primary_sample_at: number | null;
  readonly source: string;
}

export interface DatabaseUsageCaptureSummary {
  readonly status: string;
  readonly reason: string | null;
  readonly heartbeat_age_ms: number | null;
  readonly configured_retention_hours: number;
  readonly oldest_available_snapshot_at_ms: number | null;
  readonly cleanup_status: string;
  readonly epoch: number | null;
  readonly counters_reset_at_ms: number | null;
  readonly retained_count: number | null;
  readonly lost_count: number | null;
  readonly expired_count: number | null;
  readonly evicted_count: number | null;
}

export interface DatabaseUsageRecordWire {
  readonly id: string;
  readonly kind: DatabaseUsageKind;
  readonly role: DatabaseUsageKind;
  readonly label: string;
  readonly policy: DatabaseStorePolicy | null;
  readonly availability: "available" | "unavailable";
  readonly status: DatabaseUsageStatus;
  readonly stale: boolean;
  readonly measurement: DatabaseUsageMeasurement;
  readonly provider_usage: DatabaseUsageProviderBytes;
  readonly limit_bytes: number;
  readonly policy_limits: DatabaseUsagePolicyLimits;
  readonly application_admission: DatabaseUsageAdmission;
  readonly snapshot_budget_bytes: number;
  readonly snapshot_usage_estimate_bytes: number | null;
  readonly headroom_bytes: number | null;
  readonly percent_of_limit: number | null;
  readonly usage: DatabaseUsageDetails | null;
  readonly capture_status: string;
  readonly cleanup_status: string;
  readonly capture: DatabaseUsageCaptureSummary;
  readonly external_evidence_storage: DatabaseUsageProviderBytes;
}

export type DirectoryCoverage =
  | "complete"
  | "not_started"
  | "importing"
  | "stalled"
  | "reconciling"
  | "uncertain";

export interface AnalyticsPoint {
  readonly day: string;
  readonly warns: number;
  readonly bans: number;
  readonly automod: number;
  readonly mod_actions: number;
  readonly timeouts: number;
  readonly joins: number;
  readonly leaves: number;
}

export interface PreviousTotals {
  readonly warns: number;
  readonly bans: number;
  readonly automod: number;
  readonly mod_actions: number;
  readonly timeouts: number;
  readonly joins: number | null;
  readonly leaves: number | null;
}

export interface GuildActivityTotals {
  readonly guild_id: string;
  readonly active: boolean;
  readonly name: string | null;
  readonly icon_hash: string | null;
  readonly warns: number;
  readonly bans: number;
  readonly automod: number;
  readonly mod_actions: number;
  readonly timeouts: number;
  readonly joins: number;
  readonly leaves: number;
  readonly previous: PreviousTotals;
}

export interface PlatformAnalytics {
  readonly window_days: number;
  readonly series: readonly AnalyticsPoint[];
  readonly previous: PreviousTotals;
  readonly servers: number;
  readonly guilds: readonly GuildActivityTotals[];
}

export interface ApiContractFixtures {
  readonly deletions: {
    readonly origins: readonly DeletionOrigin[];
    readonly states: readonly DeletionState[];
    readonly verification_methods: readonly VerificationMethod[];
    readonly sample_complete_request: DeletionRequest;
    readonly sample_active_request: DeletionRequest;
    readonly sample_preview: ErasurePreview;
  };
  readonly bot_actions: {
    readonly states: readonly BotActionState[];
    readonly member_sync_operations: readonly MemberSyncOperation[];
    readonly sample_action_payloads: readonly BotActionPayload[];
    readonly sample_action: BotActionRecord;
  };
  readonly save_errors: {
    readonly pending: SaveErrorWire;
    readonly unknown: SaveErrorWire;
    readonly expired: SaveErrorWire;
  };
  readonly resources: {
    readonly now_ms: number;
    readonly cpu_limits: readonly CpuLimit[];
    readonly memory_limits: readonly MemoryLimit[];
    readonly memory_sources: readonly MemorySource[];
    readonly current_available: ResourceCurrentAvailable;
    readonly current_stale: ResourceCurrentAvailable;
    readonly current_unavailable: ResourceCurrentUnavailable;
  };
  readonly list_controls: {
    readonly sort_directions: readonly SortDirection[];
  };
  readonly cases: {
    readonly actions: readonly CaseAction[];
    readonly outcomes: readonly CaseOutcome[];
    readonly source_kinds: readonly CaseSourceKind[];
    readonly sorts: readonly CaseSort[];
    readonly sample_sources: readonly CaseSource[];
    readonly sample_summary: CaseSummary;
    readonly sample_redacted_summary: CaseSummary;
    readonly sample_case: CaseData;
    readonly sample_redacted_case: CaseData;
  };
  readonly database_usage: {
    readonly now_ms: number;
    readonly database_kinds: readonly DatabaseUsageKind[];
    readonly health_statuses: readonly DatabaseUsageStatus[];
    readonly breakdown_qualities: readonly BreakdownQuality[];
    readonly policies: readonly DatabaseStorePolicy[];
    readonly sample_measured_guild: DatabaseUsageRecordWire;
    readonly sample_unavailable_core: DatabaseUsageRecordWire;
  };
  readonly platform_analytics: {
    readonly ranges: readonly number[];
    readonly directory_coverages: readonly DirectoryCoverage[];
    readonly sample_analytics: PlatformAnalytics;
  };
}
