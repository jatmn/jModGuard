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
}
