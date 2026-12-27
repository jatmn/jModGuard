/**
 * JSON shapes the API sends and the Web UI reads.
 *
 * Nothing compares these with the Rust types. Update them by hand when those change.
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

export interface CoreErasurePreviewWire {
  readonly warnings: number;
  readonly bans: number;
  readonly audit_log_entries: number;
  readonly active_bans: number;
}

export interface DeletionRetentionWire {
  readonly unconfirmed_days: number;
  readonly completed_days: number;
}

export interface GuildDeletionListResponseWire {
  readonly enrollment_id: string;
  readonly requests: readonly DeletionRequest[];
  readonly retention: DeletionRetentionWire;
}

export interface DeletionPreviewResponseWire {
  readonly subject_id: string;
  readonly guild: ErasurePreview;
  readonly core: CoreErasurePreviewWire;
}

export interface HostedGuildInfoWire {
  readonly guild_id: string;
  readonly joined_at_ms: number;
}

export interface OwnerGuildDeletionRequestWire {
  readonly guild_id: string;
  readonly request: DeletionRequest;
}

export interface OwnerGroupedDeletionRequestWire {
  readonly request_id: string;
  readonly guilds: readonly OwnerGuildDeletionRequestWire[];
  readonly recovery_open: boolean;
}

export interface OwnerDeletionListResponseWire {
  readonly requests: readonly OwnerGroupedDeletionRequestWire[];
  readonly hosted_guilds: readonly HostedGuildInfoWire[];
  readonly unavailable_guilds: readonly string[];
  readonly retention: DeletionRetentionWire;
}

export type OwnerGuildOutcomeWire<T> =
  | {
      readonly guild_id: string;
      readonly ok: T;
    }
  | {
      readonly guild_id: string;
      readonly error: string;
      readonly code?: string;
      readonly request_id?: string;
    };

export interface OwnerGuildsResponseWire<T> {
  readonly request_id: string;
  readonly guilds: readonly OwnerGuildOutcomeWire<T>[];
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

export type CaseReasonCorrectionWire = "clear" | { readonly set: string };

export type CaseHistoryBodyWire =
  | { readonly note: { readonly text: string } }
  | {
      readonly correction: {
        readonly outcome: CaseOutcome | null;
        readonly reason: CaseReasonCorrectionWire | null;
        readonly explanation: string;
      };
    }
  | {
      readonly policy: {
        readonly rule_id: string;
        readonly revision: string;
        readonly description: string;
      };
    }
  | { readonly removed: Record<string, never> };

export interface CaseHistoryDataWire {
  readonly actor_id: string | null;
  readonly recorded_at_ms: number;
  readonly body: CaseHistoryBodyWire;
  readonly actor_removed?: true;
}

export interface DirectoryNameEntryWire {
  readonly display_name: string;
  readonly username: string | null;
}

export interface CaseListResponseWire {
  readonly cases: readonly string[];
  readonly summaries: Readonly<Record<string, CaseSummary>>;
  readonly names: Readonly<Record<string, DirectoryNameEntryWire>>;
  readonly can_delete: boolean;
  readonly next_cursor: string | null;
  readonly total: number | null;
}

export interface CaseDetailResponseWire {
  readonly id: string;
  readonly case: CaseData;
  readonly names: Readonly<Record<string, DirectoryNameEntryWire>>;
  readonly can_delete: boolean;
}

export interface CaseHistoryItemWire {
  readonly id: string;
  readonly sequence: string;
  readonly entry: CaseHistoryDataWire;
}

export interface CaseHistoryResponseWire {
  readonly history: readonly CaseHistoryItemWire[];
  readonly names: Readonly<Record<string, DirectoryNameEntryWire>>;
}

export interface RemoveCaseResponseWire {
  readonly removed: boolean;
  readonly cleanup_pending: boolean;
  readonly discord_action_reversed: boolean;
}

export interface CaseEvidenceItemWire {
  readonly id: string;
  readonly bytes: number;
  readonly sha256: string;
  readonly channel_id: string;
  readonly message_id: string;
  readonly attachment_id: string;
}

export interface CaseEvidenceListResponseWire {
  readonly evidence: readonly CaseEvidenceItemWire[];
}

export interface CaseDeleteRolesResponseWire {
  readonly roles: readonly string[];
  readonly revision: string;
  readonly can_delete: boolean;
  readonly delegated_roles_require_member_scope: boolean;
}

export interface CaseDeleteRolesRevisionResponseWire {
  readonly revision: string;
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
  readonly allocation_history?: readonly { readonly sampled_at: number; readonly allocated_bytes: number }[];
  readonly capture_status: string;
  readonly cleanup_status: string;
  readonly capture: DatabaseUsageCaptureSummary;
  readonly external_evidence_storage: DatabaseUsageProviderBytes;
}

export interface DatabaseUsageOverviewResponseWire {
  readonly databases: readonly DatabaseUsageRecordWire[];
  readonly catalog_status: string;
  readonly generated_at: number;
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

export interface PlatformGuildMembersWire {
  readonly current: number;
  readonly coverage: DirectoryCoverage;
  readonly reconciliation_reason: string | null;
  readonly gap_at: number | null;
  readonly status_reason: string | null;
  readonly next_attempt_at: number | null;
}

export interface PlatformMembersCountedWire {
  readonly servers: number;
  readonly current: number;
  readonly banned: number;
  readonly known: number;
  readonly guilds_counted: number;
  readonly guilds_unavailable: number;
  readonly guilds_incomplete: number;
  readonly by_guild: Readonly<Record<string, PlatformGuildMembersWire>>;
  readonly snapshot_guild_ids?: readonly string[];
}

export type PlatformMembersResponseWire =
  | {
      readonly status: "unavailable";
      readonly servers?: number;
      readonly guilds_unavailable?: number;
      readonly snapshot_guild_ids?: readonly string[];
    }
  | ({ readonly status: "complete" } & PlatformMembersCountedWire)
  | ({ readonly status: "partial" } & PlatformMembersCountedWire);

export interface PlatformAnalyticsResponseWire extends PlatformAnalytics {
  readonly members?: PlatformMembersResponseWire;
}

export type BuiltinRuleId =
  | "mention_spam"
  | "attachment_flood"
  | "repeat_text"
  | "new_member_url"
  | "badword"
  | "invite"
  | "velocity"
  | "account_age"
  | "onboarding_bot_trap"
  | "known_spam";

export type CoreLogEventType =
  | "member_join"
  | "member_leave"
  | "member_ban"
  | "member_unban"
  | "member_kick"
  | "message_edit"
  | "message_delete"
  | "message_bulk_delete"
  | "automod"
  | "mod_action"
  | "timeout_add"
  | "timeout_remove"
  | "plan_executed"
  | "system";

export type ActivityLogEventType =
  | "member_role_update"
  | "role_change"
  | "voice_join"
  | "voice_leave"
  | "voice_move"
  | "nickname_change"
  | "username_change"
  | "thread_create"
  | "thread_update"
  | "thread_delete"
  | "automod_delete"
  | "member_rejoin";

export interface RuleActionDefWire {
  readonly at: number;
  readonly action: string;
  readonly duration_minutes: number;
  readonly delete_days: number;
  readonly purge_last_hour: boolean;
  readonly reason: string;
}

export interface RuleDefWire {
  readonly name: string;
  readonly description: string;
  readonly enabled: boolean;
  readonly dry_run: boolean;
  readonly params: Readonly<Record<string, unknown>>;
  readonly actions: readonly RuleActionDefWire[];
  readonly whitelist_roles: readonly string[];
  readonly whitelist_channels: readonly string[];
  readonly whitelist_users: readonly string[];
  readonly skip_moderators: boolean;
  readonly include_channels: readonly string[];
  readonly log_automod: boolean;
  readonly open_case: boolean;
}

export type PlanStepWire =
  | { readonly type: "reply"; readonly template: string }
  | { readonly type: "dm"; readonly template: string }
  | { readonly type: "log"; readonly event: string; readonly template: string }
  | { readonly type: "add_role"; readonly role_id: string }
  | { readonly type: "remove_role"; readonly role_id: string }
  | { readonly type: "timeout"; readonly minutes: number }
  | { readonly type: "kick" }
  | { readonly type: "ban"; readonly delete_days: number }
  | { readonly type: "delete_command_message" }
  | { readonly type: "react"; readonly emoji: string }
  | { readonly type: "wait"; readonly secs: number };

export type PlanStepType = PlanStepWire["type"];

export type CommandBehaviorWire =
  | { readonly kind: "ban"; readonly params: { readonly default_reason: string; readonly delete_days: number } }
  | { readonly kind: "softban"; readonly params: { readonly default_reason: string } }
  | { readonly kind: "unban"; readonly params: { readonly default_reason: string } }
  | { readonly kind: "kick"; readonly params: { readonly default_reason: string } }
  | { readonly kind: "timeout"; readonly params: { readonly default_minutes: number } }
  | { readonly kind: "warn"; readonly params: { readonly default_reason: string } }
  | { readonly kind: "warns" }
  | { readonly kind: "warn_clear" }
  | { readonly kind: "user_info" }
  | { readonly kind: "banlist" }
  | { readonly kind: "voice" }
  | { readonly kind: "purge"; readonly params: { readonly default_count: number } }
  | { readonly kind: "say" }
  | { readonly kind: "slowmode"; readonly params: { readonly default_seconds: number } }
  | { readonly kind: "setname" }
  | { readonly kind: "set_prefix" }
  | { readonly kind: "help" }
  | { readonly kind: "about" }
  | { readonly kind: "stats" }
  | { readonly kind: "testregex" }
  | { readonly kind: "rule"; readonly params: { readonly action: string } }
  | { readonly kind: "template"; readonly params: { readonly action: string } }
  | { readonly kind: "logchannel"; readonly params: { readonly action: string } }
  | { readonly kind: "plan"; readonly params: { readonly steps: readonly PlanStepWire[] } };

export type CommandBehaviorKind = CommandBehaviorWire["kind"];

export type BuiltinCommandBehaviorKind = Exclude<CommandBehaviorKind, "plan">;

export interface CommandDefWire {
  readonly name: string;
  readonly aliases: readonly string[];
  readonly category: string;
  readonly description: string;
  readonly usage: string;
  readonly enabled: boolean;
  readonly permission: string;
  readonly roles: readonly string[];
  readonly grant_roles?: readonly string[];
  readonly channels: readonly string[];
  readonly cooldown_secs: number;
  readonly behavior: CommandBehaviorWire;
  readonly response: string;
  readonly log_event: string;
  readonly builtin_override?: boolean;
}

export interface SettingsWire {
  readonly prefix: string;
  readonly bot_name: string;
}

export interface SettingsOverrideWire {
  readonly prefix?: string;
  readonly bot_name?: string;
}

export type NicknameReconcileStateWire = "pending" | "dormant" | "terminal" | (string & {});

export interface NicknameReconcileStatusWire {
  readonly state: NicknameReconcileStateWire;
  readonly attempt_count: number;
  readonly next_attempt_at: number;
  readonly last_error_code: string | null;
  readonly last_error: string | null;
  readonly last_error_at: number | null;
}

export interface RuleConfigRowWire {
  readonly rule_id: string;
  readonly name: string;
  readonly description: string;
  readonly effective: RuleDefWire;
  readonly guild_override: RuleDefWire | null;
  readonly global: RuleDefWire | null;
}

export interface BadwordViewWire {
  readonly id: number;
  readonly guild_id: string;
  readonly pattern: string;
  readonly note: string | null;
  readonly word: string | null;
  readonly valid: boolean;
  readonly error?: string;
}

export interface KnownBadImageWire {
  readonly hash: string;
  readonly added_at: string;
  readonly added_via: string;
  readonly actor: string;
  readonly note: string | null;
}

export interface KnownSpamEntryWire {
  readonly id: string;
  readonly guild_id: string;
  readonly kind: string;
  readonly value: string;
  readonly note: string | null;
}

export interface CommandConfigRowWire {
  readonly name: string;
  readonly scope: string;
  readonly effective: CommandDefWire;
  readonly guild_override: CommandDefWire | null;
  readonly global: CommandDefWire | null;
  readonly default: CommandDefWire | null;
  readonly builtin: boolean;
  readonly system_admin_only: boolean;
  readonly min_permission: string | null;
}

export interface LogEmbedStyleWire {
  readonly title: string;
  readonly color: number;
  readonly action_colors: Readonly<Record<string, number>>;
  readonly removal_color: number | null;
}

export interface PreviewEmojiWire {
  readonly title: string | null;
  readonly actions: Readonly<Record<string, string>>;
  readonly labels: Readonly<Record<string, string>>;
}

export interface TemplateConfigRowWire {
  readonly event: string;
  readonly shipped: string;
  readonly embed_style: LogEmbedStyleWire;
  readonly effective: string;
  readonly guild_override: string | null;
  readonly global: string;
  readonly preview_emoji: PreviewEmojiWire;
  readonly cleanup_variables: readonly string[];
}

export interface LogFilterWire {
  readonly users: readonly string[];
  readonly channels: readonly string[];
}

export interface LogChannelConfigRowWire {
  readonly event: string;
  readonly effective: string;
  readonly guild_override: string | null;
  readonly global: string | null;
  readonly ignore: LogFilterWire;
}

export interface GuildConfigResponseWire {
  readonly enrollment_id: string | null;
  readonly config_revision: string;
  readonly settings: SettingsWire;
  readonly settings_override: SettingsOverrideWire | null;
  readonly global_settings: SettingsWire;
  readonly global_settings_override: SettingsOverrideWire | null;
  readonly nickname_reconcile: NicknameReconcileStatusWire | null;
  readonly rules: readonly RuleConfigRowWire[];
  readonly badwords: readonly BadwordViewWire[];
  readonly known_bad_images: readonly KnownBadImageWire[];
  readonly known_spam: readonly KnownSpamEntryWire[];
  readonly commands: readonly CommandConfigRowWire[];
  readonly templates: readonly TemplateConfigRowWire[];
  readonly log_channels: readonly LogChannelConfigRowWire[];
  readonly event_types: readonly CoreLogEventType[];
  readonly rule_ids: readonly BuiltinRuleId[];
}

export interface NicknameReconcilePatchWire {
  readonly state: string;
  readonly attempt_count: number;
  readonly next_attempt_at: number;
  readonly last_error_code: string | null;
  readonly last_error: string | null;
  readonly last_error_at: number | null;
}

export type ConfigScopeWire = "global" | "guild";

export interface SettingsConfigPatchWire {
  readonly kind: "settings";
  readonly scope: ConfigScopeWire;
  readonly settings: SettingsWire;
  readonly prefix_present: boolean;
  readonly prefix: string | null;
  readonly bot_name_present: boolean;
  readonly bot_name: string | null;
  readonly sync_nickname: boolean;
  readonly nickname_reconcile: NicknameReconcilePatchWire | null;
}

export interface UpdateSettingsResponseWire {
  readonly ok: boolean;
  readonly unchanged: boolean;
  readonly settings: SettingsWire;
  readonly nickname_applied: boolean | null;
  readonly nickname_queued: boolean;
  readonly nickname_error: string | null;
  readonly config_patch: SettingsConfigPatchWire;
}

export interface LogFilterResponseWire {
  readonly ignore: LogFilterWire;
}

export interface LogChannelDetailResponseWire {
  readonly effective: string | null;
  readonly guild_override: string | null;
  readonly global: string | null;
}

export interface CopyConfigResponseWire {
  readonly ok: boolean;
  readonly copied: readonly string[];
  readonly skipped_badwords: number;
  readonly skipped_logchannels: boolean;
  readonly nickname_applied: boolean | null;
  readonly nickname_queued: boolean;
  readonly nickname_error: string | null;
}

export interface BadwordMatchItemWire {
  readonly label: string;
  readonly source: string;
}

export interface TestBadwordsResponseWire {
  readonly matched: boolean;
  readonly matches: readonly BadwordMatchItemWire[];
  readonly invalid_patterns: number;
}

export interface RankedCountWire {
  readonly key: string;
  readonly count: number;
}

export interface GuildAnalyticsModeratorWire {
  readonly moderator_id: string;
  readonly count: number;
  readonly name?: string;
}

export interface GuildAnalyticsResponseWire {
  readonly window_days: number;
  readonly series: readonly AnalyticsPoint[];
  readonly previous: PreviousTotals;
  readonly top_rules: readonly RankedCountWire[];
  readonly mod_action_kinds: readonly RankedCountWire[];
  readonly moderators: readonly GuildAnalyticsModeratorWire[];
  readonly heatmap: readonly (readonly [number, number, number])[];
  readonly members: DirectoryTotalsWire | null;
}

export type UpdateComponentName = "api" | "bot" | "webui";

export type UpdateChannel = "latest" | "stable" | "nightly";

export type UpdateCadence = "off" | "daily" | "weekly" | "monthly";

export type UpgradePhase =
  | "preparing"
  | "stopping_api"
  | "stopping_bot"
  | "starting_bot"
  | "starting_api"
  | "complete"
  | "aborted";

export interface LauncherCompatibilityWire {
  readonly revision: number;
  readonly min_revision: number;
}

export interface UpgradeCompatibilityWire {
  readonly control_protocol: number;
  readonly min_core: number;
  readonly min_guild: number;
  readonly guild_schema: number;
}

export interface ComponentReleaseWire {
  readonly component: UpdateComponentName;
  readonly channel: UpdateChannel;
  readonly release_id: string;
  readonly source_sha: string;
  readonly published_at: string;
  readonly image: string;
  readonly digest: string;
  readonly min_schema: number;
  readonly max_schema: number;
  readonly result_schema: number;
  readonly min_api: number;
  readonly max_api: number;
  readonly launcher_protocol: number;
  readonly launcher?: LauncherCompatibilityWire;
  readonly base_abi: string;
  readonly upgrade: UpgradeCompatibilityWire | null;
}

export interface ComponentObservationWire {
  readonly source_sha: string;
  readonly executable_sha256: string;
  readonly admin_sha256: string | null;
  readonly base_image_sha: string;
  readonly started_at: number;
  readonly min_schema: number;
  readonly max_schema: number;
  readonly api_capability: number;
  readonly self_update_enabled: boolean;
  readonly base_abi: string;
  readonly guild_schema: number | null;
  readonly update_protocol: number;
  readonly launcher_revision: number;
  readonly baked_launcher_revision: number;
}

export interface ComponentUpdateWire {
  readonly component: UpdateComponentName;
  readonly channel: UpdateChannel;
  readonly cadence: UpdateCadence;
  readonly candidate: ComponentReleaseWire | null;
  readonly checked_at: number | null;
  readonly check_error: string | null;
  readonly desired: ComponentReleaseWire | null;
  readonly desired_launcher: ComponentReleaseWire | null;
  readonly installed: ComponentReleaseWire | null;
  readonly installed_launcher: ComponentReleaseWire | null;
  readonly launcher_sha256: string | null;
  readonly launcher_installed_at: number | null;
  readonly previous: ComponentReleaseWire | null;
  readonly observed: ComponentObservationWire | null;
  readonly observed_at: number | null;
  readonly installed_at: number | null;
  readonly state: string;
  readonly last_error: string | null;
}

export interface BootMismatchExpectedWire {
  readonly release_id: string;
  readonly source_sha: string;
}

export interface BootMismatchRecordWire {
  readonly component: UpdateComponentName;
  readonly running: string;
  readonly expected: BootMismatchExpectedWire;
  readonly reason: string;
}

export interface UpgradeServiceWire {
  readonly release: ComponentReleaseWire;
  readonly instance: string;
  readonly prepared: boolean;
  readonly stopped: boolean;
  readonly ready: boolean;
}

export interface ServiceUpgradeWire {
  readonly id: string;
  readonly phase: UpgradePhase;
  readonly bot: UpgradeServiceWire;
  readonly api: UpgradeServiceWire;
  readonly from_core: number;
  readonly from_guild: number;
  readonly irreversible: boolean;
  readonly error: string | null;
}

export interface CompatibilityCheckWire {
  readonly installable: boolean;
  readonly reason?: string;
}

export type LauncherStatusWire =
  | { readonly state: "unknown"; readonly reason: string }
  | {
      readonly state: "blocked";
      readonly reason: string;
      readonly running?: number;
      readonly minimum?: number;
      readonly available?: number;
      readonly installable?: boolean;
    }
  | {
      readonly state: "required_first" | "optional" | "satisfied";
      readonly running: number;
      readonly minimum: number;
      readonly available: number;
      readonly installable: boolean;
      readonly reason: string;
    };

export interface UpdatesSnapshotWire {
  readonly components: readonly ComponentUpdateWire[];
  readonly boot_mismatches: Readonly<Partial<Record<UpdateComponentName, BootMismatchRecordWire>>>;
  readonly webui_purge_pending: string | null;
  readonly alert_channel: string | null;
  readonly coordinated_upgrade_path: string;
  readonly service_upgrade: ServiceUpgradeWire | null;
  readonly compatibility: Readonly<Partial<Record<UpdateComponentName, CompatibilityCheckWire>>>;
  readonly launchers: Readonly<Partial<Record<UpdateComponentName, LauncherStatusWire>>>;
  readonly unattended_enabled: boolean;
  readonly apply_enabled: boolean;
  readonly webui_storage_configured: boolean;
  readonly base_image_sha: string;
  readonly queued?: boolean;
}

export type BackupAuditAction =
  | "export_created"
  | "export_downloaded"
  | "restore_previewed"
  | "restore_started"
  | "restore_succeeded"
  | "restore_failed"
  | "restore_cancelled";

export type BackupAuditOutcome = "success" | "failed" | "cancelled";

export interface BackupAuditEntryWire {
  readonly id: number;
  readonly created_at: number;
  readonly actor_user_id: string;
  readonly action: BackupAuditAction;
  readonly core_schema_version: number | null;
  readonly guild_schema_versions: Readonly<Record<string, number>>;
  readonly archive_checksum: string | null;
  readonly outcome: BackupAuditOutcome;
  readonly detail: string | null;
}

export interface BackupArtifactRecordWire {
  readonly id: string;
  readonly kind: string;
  readonly filename: string;
  readonly created_at: string;
  readonly created_at_unix: number;
  readonly archive_bytes: number;
  readonly archive_sha256: string;
  readonly encrypted: boolean;
  readonly core_schema_version: number;
  readonly guild_schema_versions: Readonly<Record<string, number>>;
  readonly evidence_included: boolean;
  readonly evidence_objects: number;
}

export interface BackupJobSnapshotWire {
  readonly id: string;
  readonly kind: string;
  readonly state: string;
  readonly phase: string;
  readonly message: string;
  readonly started_at: number;
  readonly finished_at: number | null;
  readonly error: string | null;
  readonly artifact: BackupArtifactRecordWire | null;
  readonly pre_restore_artifact: BackupArtifactRecordWire | null;
}

export interface BackupConfiguredStoreWire {
  readonly store_id: string;
  readonly policy: DatabaseStorePolicy;
  readonly schema_version: number;
}

export interface BackupDeploymentInfoWire {
  readonly core_schema_family: string;
  readonly core_schema_version: number;
  readonly guild_schema_family: string;
  readonly guild_schema_version: number;
  readonly remote_database: boolean;
  readonly evidence_backend: string;
  readonly evidence_enabled: boolean;
  readonly configured_stores: readonly BackupConfiguredStoreWire[];
  readonly size_cap_bytes: number;
  readonly maintenance_active: boolean;
}

export interface BackupsOverviewWire {
  readonly deployment: BackupDeploymentInfoWire;
  readonly active_job: BackupJobSnapshotWire | null;
  readonly jobs: readonly BackupJobSnapshotWire[];
  readonly artifacts: readonly BackupArtifactRecordWire[];
  readonly audit: readonly BackupAuditEntryWire[];
}

export interface BackupPreviewDbSummaryWire {
  readonly archive_family: string;
  readonly archive_version: number;
  readonly live_version: number;
  readonly will_migrate: boolean;
  readonly tables: number;
  readonly indexes: number;
  readonly triggers: number;
  readonly views: number;
  readonly archive_rows: number;
  readonly live_rows: number;
  readonly part_sha256: string;
}

export interface BackupPreviewStoreSummaryWire {
  readonly store_id: string;
  readonly policy: DatabaseStorePolicy;
  readonly archive_family: string;
  readonly archive_version: number;
  readonly live_version: number | null;
  readonly will_migrate: boolean;
  readonly matched_live_store: boolean;
  readonly tables: number;
  readonly indexes: number;
  readonly triggers: number;
  readonly views: number;
  readonly archive_rows: number;
  readonly live_rows: number | null;
  readonly part_sha256: string;
}

export interface BackupPreviewEvidenceSummaryWire {
  readonly included: boolean;
  readonly object_count: number;
  readonly total_bytes: number;
  readonly live_backend: string;
  readonly part_sha256: string;
}

export interface BackupPreviewWire {
  readonly archive_sha256: string;
  readonly content_sha256: string;
  readonly archive_bytes: number;
  readonly encrypted: boolean;
  readonly product: string;
  readonly release_version: string;
  readonly created_at: string;
  readonly created_at_unix: number;
  readonly compatible: boolean;
  readonly refusal_reason: string | null;
  readonly confirmation_phrase: string;
  readonly core: BackupPreviewDbSummaryWire;
  readonly guild_stores: readonly BackupPreviewStoreSummaryWire[];
  readonly evidence: BackupPreviewEvidenceSummaryWire;
  readonly warnings: readonly string[];
}

export type MemberStatusFilter = "current" | "banned" | "previously_banned" | "all";

export type MemberSyncPhase = "members" | "bans" | "verify" | "audit" | "complete";

export type MemberSyncState =
  | "queued"
  | "running"
  | "waiting"
  | "paused"
  | "needs_attention"
  | "complete";

export interface MemberProfileWire {
  readonly user_id: string;
  readonly display_name: string;
  readonly username: string | null;
  readonly global_name: string | null;
  readonly nickname: string | null;
  readonly is_current: boolean;
  readonly is_banned: boolean;
  readonly ever_banned: boolean;
  readonly current_ban_reason: string | null;
  readonly joined_at_ms: number | null;
  readonly departed_at_ms: number | null;
  readonly observed_at_ms: number;
  readonly revision: number;
}

export interface MemberListResponseWire {
  readonly members: readonly MemberProfileWire[];
  readonly next_cursor: string | null;
  readonly total: number | null;
}

export interface DirectoryTotalsWire {
  readonly current: number;
  readonly banned: number;
  readonly known: number;
  readonly coverage: DirectoryCoverage;
  readonly reconciliation_reason?: string;
  readonly gap_at?: number;
  readonly status_reason?: string;
  readonly next_attempt_at?: number;
}

export interface MemberHistoryEntryWire {
  readonly kind: string;
  readonly occurred_at_ms: number | null;
  readonly observed_at_ms: number | null;
  readonly stay_id: string | null;
  readonly observation_id: string | null;
  readonly case_id: string | null;
  readonly joined_at_ms: number | null;
  readonly departed_at_ms: number | null;
  readonly moderator_id: string | null;
  readonly reason: string | null;
  readonly outcome: string | null;
  readonly source_kind: string | null;
}

export interface MemberHistoryPageWire {
  readonly entries: readonly MemberHistoryEntryWire[];
  readonly next_cursor: string | null;
}

export interface MemberSyncStatusWire {
  readonly coverage: DirectoryCoverage;
  readonly automatic_reconcile_at: number | null;
  readonly initial_completed_at: number | null;
  readonly reconciliation_needed: boolean;
  readonly reconciliation_reason: string | null;
  readonly gap_at: number | null;
  readonly gap_auto_clear: boolean;
  readonly audit_recovery_pending: boolean;
  readonly audit_recovery_status: string | null;
  readonly audit_recovery_reason: string | null;
  readonly audit_recovery_phase: string | null;
  readonly audit_recovery_processed: number;
  readonly audit_recovery_next_attempt_at: number | null;
  readonly audit_recovery_last_progress_at: number | null;
  readonly run_id: string | null;
  readonly run_kind: string | null;
  /** Known `MemberSyncPhase` literals plus stored/legacy strings (e.g. `local_history`). */
  readonly phase: MemberSyncPhase | (string & {}) | null;
  /** Known `MemberSyncState` literals plus unrecognized stored strings (`SyncState::Other`). */
  readonly status: MemberSyncState | (string & {});
  readonly status_reason: string | null;
  readonly progress_revision: number;
  readonly processed: number;
  readonly member_processed: number | null;
  readonly ban_processed: number | null;
  readonly verify_processed: number | null;
  readonly audit_processed: number | null;
  readonly local_history_complete: boolean;
  readonly inserted: number;
  readonly updated: number;
  readonly unchanged: number;
  readonly total_estimate: number | null;
  readonly total_is_estimated: boolean;
  readonly percent: number | null;
  readonly started_at: number | null;
  readonly last_progress_at: number | null;
  readonly as_of: number;
  readonly next_attempt_at: number | null;
  readonly phase_remaining_seconds: number | null;
  readonly phase_finish_at: number | null;
  readonly overall_remaining_seconds: number | null;
  readonly overall_finish_at: number | null;
  readonly estimate_reason: string | null;
  readonly last_success_at: number | null;
  readonly last_success_processed: number | null;
  readonly last_success_inserted: number | null;
  readonly last_success_updated: number | null;
  readonly last_success_unchanged: number | null;
  readonly unseen_candidate_count: number;
}

export interface BanRowWire {
  readonly id: number;
  readonly guild_id: string;
  readonly user_id: string;
  readonly user_name: string | null;
  readonly user_display_name: string | null;
  readonly moderator_id: string | null;
  readonly moderator_name: string | null;
  readonly reason: string | null;
  readonly created_at: string;
  readonly active: boolean;
  readonly edited_reason: string | null;
  readonly reason_edited_by: string | null;
  readonly reason_edited_at: string | null;
}

export interface BanListModeratorWire {
  readonly id: string;
  readonly name: string | null;
}

export interface BanReasonEditWire {
  readonly changed: boolean;
  readonly reason: string;
}

export interface BansResponseWire {
  readonly bans: readonly BanRowWire[];
  readonly names: Readonly<Record<string, DirectoryNameEntryWire>>;
  readonly total: number | null;
  readonly next_cursor: string | null;
  readonly moderators: readonly BanListModeratorWire[];
}

export type AuditExtraEventType =
  | "ban_reason_edit"
  | "command_enabled"
  | "server_admin_requested"
  | "server_admin_approved"
  | "server_admin_denied"
  | "server_enrollment_requested"
  | "server_enrollment_approved"
  | "server_enrollment_denied"
  | "server_enrollment_removed";

export interface EventRowWire {
  readonly id: number;
  readonly guild_id: string;
  /** Known core/extra audit event literals plus unrecognized stored strings. */
  readonly event_type: CoreLogEventType | AuditExtraEventType | (string & {});
  readonly user_id: string | null;
  readonly actor_id: string | null;
  readonly data: string | null;
  readonly created_at: string;
}

export type EventsResponseWire =
  | readonly EventRowWire[]
  | {
      readonly events: readonly EventRowWire[];
      readonly names: Readonly<Record<string, DirectoryNameEntryWire>>;
      readonly next_cursor: string | null;
    };

export type BunnyCurrentStatus = "available" | "partial" | "unavailable";

export interface BunnyMagicBreakdownWire {
  readonly cpu: number | null;
  readonly ram: number | null;
  readonly egress: number | null;
  readonly egress_rate_unknown: boolean;
  readonly volume: number | null;
}

export interface BunnyCpuAveragesWire {
  readonly sampled_at: string;
  readonly min: number;
  readonly max: number;
}

export type BunnyDailySeries = Readonly<Partial<Record<string, number>>>;

export interface BunnyCdnUsageWire {
  readonly bandwidth_bytes: number;
  readonly requests: number;
  readonly cache_hit_rate: number;
  readonly origin_bytes: number;
  readonly origin_response_ms: number;
  readonly errors: readonly [number | null, number | null, number | null];
  readonly top_countries: readonly (readonly [string, number])[];
  readonly bandwidth: BunnyDailySeries;
  readonly requests_served: BunnyDailySeries;
  readonly cache_hit: BunnyDailySeries;
  readonly origin_traffic: BunnyDailySeries;
  readonly origin_response: BunnyDailySeries;
  readonly error_charts: readonly [BunnyDailySeries, BunnyDailySeries, BunnyDailySeries];
}

export interface BunnyCurrentCostWire {
  readonly status: BunnyCurrentStatus;
  readonly configured_resources: number;
  readonly month_to_date_usd: number | null;
  readonly projected_usd: number | null;
  readonly projection_partial?: boolean;
  readonly last_updated_secs: number | null;
  readonly partial: boolean;
}

export interface BunnyHistoricalCostWire {
  readonly usd: number | null;
  readonly partial: boolean;
  readonly egress_rate_unknown: boolean;
  readonly resource_changed?: boolean;
}

export interface BunnyHistoryMonthWire {
  readonly month: string;
  readonly magic_containers: BunnyHistoricalCostWire | null;
  readonly database: BunnyHistoricalCostWire | null;
  readonly storage: BunnyHistoricalCostWire | null;
  readonly cdn?: BunnyHistoricalCostWire | null;
}

export interface BunnyCostReportWire {
  readonly month: string;
  readonly magic_containers: BunnyCurrentCostWire;
  readonly magic_breakdown: BunnyMagicBreakdownWire | null;
  readonly magic_cpu_hourly_averages: BunnyCpuAveragesWire | null;
  readonly database: BunnyCurrentCostWire;
  readonly storage: BunnyCurrentCostWire;
  readonly cdn: BunnyCurrentCostWire;
  readonly cdn_usage?: BunnyCdnUsageWire;
  readonly history: readonly BunnyHistoryMonthWire[];
}

export type BunnyCostProviderWire =
  | { readonly status: "not_configured"; readonly reason: string }
  | { readonly status: "unavailable"; readonly reason: string }
  | ({ readonly status: "configured" } & BunnyCostReportWire);

export type MeGuildAccess = "none" | "dashboard" | "moderator" | "settings" | "manage";

export type AccessLevel = "dashboard" | "moderator" | "settings";

export type PreviewProfile = "administrator" | "moderator" | "settings" | "member";

export type ServerEnrollmentStatus = "pending" | "approved" | "active" | "ended" | "denied";

export type ManagedServerStatus = "set_up" | "pending" | "bot_not_invited" | "not_enrolled";

export type ManagedGuildRole = "owner" | "administrator" | "manage_server";

export interface MeUserWire {
  readonly id: string;
  readonly username: string;
  readonly global_name: string | null;
  readonly avatar_url: string;
}

export interface MeGuildWire {
  readonly id: string;
  readonly name: string;
  readonly icon: string | null;
  readonly manage: boolean;
  readonly access: MeGuildAccess;
  readonly can_ban_members: boolean;
  readonly can_delete_cases: boolean;
  readonly can_handle_deletions: boolean;
  readonly enrolled: boolean;
}

export interface MeEnrollmentGuildWire {
  readonly id: string;
  readonly name: string;
  readonly icon: string | null;
  readonly enrolled: boolean;
  readonly enrollment_status: ManagedServerStatus;
}

export interface MePreviewWire {
  readonly guild_id: string;
  readonly profile: PreviewProfile;
}

export type DiscoveryCheck = "server_list" | "role_access";

export type DiscoveryFailureReason =
  | "rate_limited"
  | "timed_out"
  | "discord_unavailable"
  | "database_unavailable"
  | "internal";

export interface MeDiscoveryFailureWire {
  readonly check: DiscoveryCheck;
  readonly guild_id: string | null;
  readonly guild_name: string | null;
  readonly reason: DiscoveryFailureReason;
  readonly retry_after: number | null;
}

export interface MeResponseWire {
  readonly user: MeUserWire;
  readonly guilds: readonly MeGuildWire[];
  readonly enrollment_guilds: readonly MeEnrollmentGuildWire[];
  readonly enrollment_statuses: Readonly<Partial<Record<string, ManagedServerStatus>>>;
  readonly role_scope_missing: boolean;
  readonly role_discovery_incomplete: boolean;
  readonly discovery_failures: readonly MeDiscoveryFailureWire[];
  readonly is_bot_owner: boolean;
  readonly is_system_admin: boolean;
  readonly install_url: string | null;
  readonly can_enroll_server: boolean;
  readonly can_request_server_enrollment: boolean;
  readonly needs_server_approval: boolean;
  readonly preview: MePreviewWire | null;
}

export interface LogoutResponseWire {
  readonly return_to: string;
}

export interface AccessRoleWire {
  readonly role_id: string;
  readonly level: AccessLevel;
}

export interface AccessRolesResponseWire {
  readonly roles: readonly AccessRoleWire[];
  readonly revision: string;
  readonly ttl_secs: number;
  readonly case_delete_roles?: readonly string[];
}

export interface AccessRolesSaveResponseWire {
  readonly revision: string;
  readonly roles: readonly AccessRoleWire[];
}

export interface ServerAdminGrantWire {
  readonly user_id: string;
  readonly grant_id: string;
  readonly server_limit: number;
}

export interface ServerAdminRequestWire {
  readonly user_id: string;
  readonly request_id: string;
  readonly origin_guild_id: string;
  readonly denied: boolean;
}

export interface ServerEnrollmentRequestWire {
  readonly guild_id: string;
  readonly user_id: string;
  readonly request_id: string;
  readonly guild_name: string;
  readonly status: ServerEnrollmentStatus;
  readonly needs_install: boolean;
  readonly needs_admin_approval: boolean;
}

export interface ServerEnrollmentRemovalWire {
  readonly enrollment_id: string;
  readonly request_id: string | null;
}

export interface ManagedServerAdminWire extends ServerAdminGrantWire {
  readonly guilds: readonly ServerEnrollmentRequestWire[];
}

export interface ServerAdminsListResponseWire {
  readonly admins: readonly ManagedServerAdminWire[];
  readonly names: Readonly<Record<string, DirectoryNameEntryWire>>;
}

export interface ServerEnrollmentReviewQueueWire {
  readonly admin_requests: readonly ServerAdminRequestWire[];
  readonly requests: readonly ServerEnrollmentRequestWire[];
  readonly names: Readonly<Record<string, DirectoryNameEntryWire>>;
}

export interface AdminRequestSummaryWire {
  readonly denied: boolean;
}

export interface EnrollmentCandidateWire {
  readonly id: string;
  readonly name: string;
}

export interface ManagedServerWire {
  readonly id: string;
  readonly name: string;
  readonly icon: string | null;
  readonly status: ManagedServerStatus;
  readonly role: ManagedGuildRole;
  readonly member_count: number | null;
  readonly can_request: boolean;
  readonly removal: ServerEnrollmentRemovalWire | null;
}

export interface EnrollmentsResponseWire {
  readonly grant: ServerAdminGrantWire | null;
  readonly admin_request: AdminRequestSummaryWire | null;
  readonly requests: readonly ServerEnrollmentRequestWire[];
  readonly unavailable_reservations: number;
  readonly guilds: readonly EnrollmentCandidateWire[];
  readonly managed_servers: readonly ManagedServerWire[];
}

export interface ChangedResponseWire {
  readonly changed: boolean;
}

export interface InstallUrlResponseWire {
  readonly install_url: string;
}

export interface SystemAdminGrantWire {
  readonly user_id: string;
  readonly grant_id: string;
}

export interface SystemAdminsListResponseWire {
  readonly admins: readonly SystemAdminGrantWire[];
  readonly names: Readonly<Record<string, DirectoryNameEntryWire>>;
}

export interface GuildEnrollmentWire {
  readonly guild_id: string;
  readonly id: string;
  readonly joined_at_ns: string;
}

export interface SystemLogDestinationRowWire {
  readonly guild_id: string;
  readonly guild_name: string | null;
  readonly enrollment: GuildEnrollmentWire | null;
  readonly channel_id: string | null;
  readonly approved: boolean;
}

export interface SystemLogDestinationsResponseWire {
  readonly destinations: readonly SystemLogDestinationRowWire[];
}

export interface PreviewLaunchResponseWire {
  readonly token: string;
  readonly guild_id: string;
  readonly profile: PreviewProfile;
  readonly expires_in: number;
}

export interface OwnerServerRowWire {
  readonly guild_id: string;
  readonly enrollment_id: string;
  readonly joined_at_ns: string;
  readonly active: boolean;
  readonly name: string | null;
  readonly icon_hash: string | null;
  readonly member_count: number | null;
  readonly added_by: string | null;
  readonly added_by_name: string | null;
}

export interface DirectoryOverviewResponseWire {
  readonly servers: readonly OwnerServerRowWire[];
}

export type MediaPresetChannelKind = "text" | "announcement" | "voice" | "stage";

export type ServerChannelKind =
  | "text"
  | "voice"
  | "category"
  | "announcement"
  | "stage"
  | "forum"
  | "media"
  | "other";

export interface ServerRoleNameWire {
  readonly id: string;
  readonly name: string;
  readonly color: number;
  readonly position: number;
  readonly managed: boolean;
}

export interface ServerChannelNameWire {
  readonly id: string;
  readonly name: string;
  readonly kind: ServerChannelKind;
  readonly parent_id: string | null;
  readonly position: number;
}

export interface OnboardingTrapSetupWire {
  readonly bot_can_kick: boolean | null;
  readonly roles_at_or_above_bot: readonly string[];
  readonly roles_with_grants: readonly string[];
  readonly roles_with_member_grants?: readonly string[];
}

export interface ServerNamesResponseWire {
  readonly roles: readonly ServerRoleNameWire[];
  readonly channels: readonly ServerChannelNameWire[];
  readonly onboarding_trap?: OnboardingTrapSetupWire;
  readonly observed_at_ms?: number;
  readonly media_preset_channel_kinds: readonly MediaPresetChannelKind[];
}
