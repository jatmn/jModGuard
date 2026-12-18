import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import contractFixtures from "../crates/api/src/web/api_contract_fixtures.json" with { type: "json" };
import {
  ACTIVE_UPGRADE_PHASES,
  COMPONENT_DESCRIPTIONS,
  UPDATE_CADENCES,
  UPDATE_CHANNELS,
  applicationPending,
  componentPending,
  formatAge,
  formatBackupBytes,
  formatUptime,
  isActiveUpgradePhase,
  releaseText,
  shortChecksum,
} from "../frontend/administration-model.js";
import { botActionPhase, saveFailureState } from "../frontend/api-client.js";
import {
  AUDIT_EVENT_SUMMARIES,
  AUDIT_EXTRA_EVENT_TYPES,
  auditEventSummary,
} from "../frontend/audit-model.js";
import {
  CASE_ACTIONS,
  CASE_OUTCOMES,
  CASE_SOURCES,
  banReasonParts,
  caseAutomatic,
  caseEntry,
  caseSourceKind,
} from "../frontend/case-format.js";
import {
  COMMAND_BEHAVIORS,
  PLAN_STEP_LABELS,
  commandFormError,
  commandSummaryText,
  planStepFor,
  planStepPhrase,
  summarizeCommandBehavior,
} from "../frontend/command-model.js";
import { applyConfigMutationPatch } from "../frontend/config-patch.js";
import {
  BUNNY_COST_SERVICES,
  bunnyCpuAverageText,
  bunnyHistoryRows,
  bunnyRefreshStatus,
  bunnyUnavailableMessage,
  bunnyUsd,
  sumBunnyEstimates,
} from "../frontend/costs-model.js";
import {
  DELETION_ATTENTION,
  DELETION_COUNTS,
  DELETION_METHODS,
  DELETION_STATES,
  deletionResultText,
} from "../frontend/deletions-model.js";
import {
  ACCESS_LEVELS,
  GUILD_ACCESS_RANK,
  MANAGED_SERVER_ROLES,
  MANAGED_SERVER_STATUS,
  MANAGED_SERVER_STATUS_RANK,
  MANAGED_SERVER_STATUS_TONE,
  managedServerRoleLabel,
  rankedManagedServerPage,
} from "../frontend/enrollment-model.js";
import {
  MEMBER_DIRECTORY_COVERAGE,
  MEMBER_SYNC_STATUS_LABELS,
  banReceiptText,
  botActionOutcomeText,
  formatMemberDirectoryBadge,
  memberDuration,
  memberGapCause,
  memberPageLabel,
  memberSyncStatusLabel,
} from "../frontend/members-model.js";
import {
  PLATFORM_METRICS,
  platformActions,
  platformRankings,
  platformRows,
} from "../frontend/platform-model.js";
import {
  cpuScale,
  memoryLimitBytes,
  resourceFreshness,
} from "../frontend/resource-format.js";
import {
  ONBOARDING_TRAP_RULE,
  RULE_TRIGGERS,
  canonicalRuleExemptions,
  describeRuleActions,
  formatRuleSummaryFor,
  spamThresholds,
  summarizeRuleActions,
  summarizeRuleExemptions,
} from "../frontend/rule-model.js";
import {
  TEMPLATE_EVENT_VARIABLES,
  TEMPLATE_VARIABLE_GAPS,
  TEMPLATE_VARIABLES,
  templateEventVariables,
} from "../frontend/template-variables.js";
import {
  USAGE_CATEGORIES,
  USAGE_DEFAULT_LIMITS,
  USAGE_HEALTH,
  usageFacts,
  usageLimits,
  usageTitle,
} from "../frontend/usage-model.js";

/**
 * Compile-time structural contract check (direction 1: every key declared in
 * `frontend/api-types.d.ts` exists in `api_contract_fixtures.json` with a
 * compatible primitive/null/array/object shape).
 *
 * @template T
 * @typedef {T extends string
 *   ? string
 *   : T extends boolean
 *     ? boolean
 *     : T extends readonly (infer U)[]
 *       ? readonly WidenStrings<U>[]
 *       : T extends object
 *         ? { readonly [K in keyof T]: WidenStrings<T[K]> }
 *         : T} WidenStrings
 */

/**
 * Distributive union key collector (handles discriminated/tagged unions such as
 * `BotActionPayload`, `CpuLimit`, and `MemoryLimit`).
 *
 * @template T
 * @typedef {T extends object ? keyof T : never} KeysOfUnion
 */

/**
 * Extract the union member(s) of `Expected` that declare key `K`, to recurse
 * into their property type during excess-key checking.
 *
 * @template Expected
 * @template {PropertyKey} K
 * @typedef {Expected extends object ? (K extends keyof Expected ? Expected[K] : never) : never} PropOfUnion
 */

/**
 * Compile-time excess-key check (direction 2: rejects any property present in
 * `api_contract_fixtures.json` that is NOT declared in `frontend/api-types.d.ts`).
 *
 * @template Expected
 * @template Actual
 * @typedef {Actual extends readonly (infer AU)[]
 *   ? (Expected extends readonly (infer EU)[] ? AssertNoExtraKeys<EU, AU> : true)
 *   : Actual extends object
 *     ? (keyof Actual extends never
 *         ? true
 *         : Exclude<keyof Actual, KeysOfUnion<Expected>> extends never
 *           ? {
 *               [K in keyof Actual]-?: AssertNoExtraKeys<PropOfUnion<Expected, K>, NonNullable<Actual[K]>>;
 *             }[keyof Actual]
 *           : ["unexpected extra key(s) in api_contract_fixtures.json", Exclude<keyof Actual, KeysOfUnion<Expected>>])
 *     : true} AssertNoExtraKeys
 */

/**
 * Non-distributive check: succeeds (`true`) ONLY when every nested object in
 * `Actual` produces `true`; otherwise surfaces the exact excess-key tuple.
 *
 * @template T
 * @typedef {[T] extends [true] ? true : Exclude<T, true>} RequireAllTrue
 */

/** @type {WidenStrings<import("../frontend/api-types.d.ts").ApiContractFixtures>} */
const structuralCheck = contractFixtures;

/** @type {RequireAllTrue<AssertNoExtraKeys<import("../frontend/api-types.d.ts").ApiContractFixtures, typeof contractFixtures>>} */
const noExtraKeysCheck = true;
void noExtraKeysCheck;

// Compile-time negative canaries: if `AssertNoExtraKeys`, `WidenStrings`,
// `Record<Union, true>`, or `UsageDatabaseRecord` ever become vacuous, `bun check --noEmit`
// fails with TS2578 ("Unused '@ts-expect-error' directive").
/**
 * @typedef {{
 *   readonly deletions: typeof contractFixtures.deletions,
 *   readonly bot_actions: typeof contractFixtures.bot_actions,
 *   readonly save_errors: typeof contractFixtures.save_errors,
 *   readonly resources: typeof contractFixtures.resources,
 *   readonly list_controls: typeof contractFixtures.list_controls,
 *   readonly cases: typeof contractFixtures.cases,
 *   readonly config: typeof contractFixtures.config,
 *   readonly administration: typeof contractFixtures.administration,
 *   readonly audit: typeof contractFixtures.audit,
 *   readonly members: typeof contractFixtures.members,
 *   readonly bans: typeof contractFixtures.bans,
 *   readonly bunny_costs: typeof contractFixtures.bunny_costs,
 *   readonly session: typeof contractFixtures.session,
 *   readonly enrollments: typeof contractFixtures.enrollments,
 *   readonly system_ops: typeof contractFixtures.system_ops,
 *   readonly server_names: typeof contractFixtures.server_names,
 *   readonly database_usage: typeof contractFixtures.database_usage,
 *   readonly platform_analytics: typeof contractFixtures.platform_analytics,
 *   readonly unexpected_top_level_key: number,
 * }} ExtraTopLevelFixture
 * @typedef {{
 *   readonly snapshot_data_bytes: number,
 *   readonly moderation_evidence_data_bytes: number,
 *   readonly configuration_data_bytes: number,
 *   readonly operational_data_bytes: number,
 *   readonly index_bytes: number,
 *   readonly reusable_bytes: number,
 *   readonly system_unattributed_bytes: number,
 *   readonly unexpected_category_bytes: number,
 * }} ExtraNestedCategories
 * @typedef {Omit<import("../frontend/api-types.d.ts").DatabaseUsageDetails, "categories"> & {
 *   readonly categories: ExtraNestedCategories,
 * }} NestedExtraUsageDetails
 * @typedef {readonly [
 *   { readonly kind: "ban", readonly user_id: string, readonly reason: string, readonly delete_message_days: number, readonly unexpected_field: boolean }
 * ]} ExtraUnionArrayPayload
 */
/** @type {RequireAllTrue<AssertNoExtraKeys<import("../frontend/api-types.d.ts").ApiContractFixtures, ExtraTopLevelFixture>>} */
// @ts-expect-error AssertNoExtraKeys must reject an undeclared top-level key
const canaryExtraTopLevel = true;
/** @type {RequireAllTrue<AssertNoExtraKeys<import("../frontend/api-types.d.ts").DatabaseUsageDetails, NestedExtraUsageDetails>>} */
// @ts-expect-error AssertNoExtraKeys must recursively reject an undeclared deeply nested key
const canaryExtraNested = true;
/** @type {RequireAllTrue<AssertNoExtraKeys<readonly import("../frontend/api-types.d.ts").BotActionPayload[], ExtraUnionArrayPayload>>} */
// @ts-expect-error AssertNoExtraKeys must reject an undeclared key inside a union-array element
const canaryExtraUnionElement = true;
/** @type {WidenStrings<import("../frontend/api-types.d.ts").CaseSummary>} */
// @ts-expect-error WidenStrings must reject missing required fields
const canaryMissingField = { action: "ban" };
/** @type {Record<import("../frontend/api-types.d.ts").CaseAction, true>} */
// @ts-expect-error Exhaustive union record must reject an omitted CaseAction variant
const canaryMissingUnionMember = { ban: true, delete: true, kick: true, warning: true, timeout: true, unban: true };
/** @type {Record<import("../frontend/api-types.d.ts").DatabaseUsageStatus, true>} */
const canaryExtraUnionMember = {
  normal: true,
  pressure: true,
  capture_paused: true,
  growth_stopped: true,
  application_paused: true,
  stale: true,
  unavailable: true,
  // @ts-expect-error Exhaustive union record must reject an unknown DatabaseUsageStatus variant
  fabricated_status: true,
};
/** @type {import("../frontend/usage-model.js").UsageDatabaseRecord} */
// @ts-expect-error UsageDatabaseRecord must reject unsupported DatabaseUsageKind values
const canaryInvalidDbKind = { kind: "unsupported_db_kind" };
void [
  canaryExtraTopLevel,
  canaryExtraNested,
  canaryExtraUnionElement,
  canaryMissingField,
  canaryMissingUnionMember,
  canaryExtraUnionMember,
  canaryInvalidDbKind,
];

/**
 * Exhaustive TypeScript union member tables. Because each table is an object
 * literal typed `Record<UnionType, true>`, `bun check --noEmit` proves that
 * `Object.keys(TABLE)` is the exact member set of the corresponding union in
 * `frontend/api-types.d.ts` (neither missing nor extra literals). Runtime tests
 * below assert that the live Rust fixture lists match these exact sets.
 */

/** @type {Record<import("../frontend/api-types.d.ts").DeletionOrigin, true>} */
const DELETION_ORIGIN_UNION = { guild: true, operator: true };

/** @type {Record<import("../frontend/api-types.d.ts").DeletionState, true>} */
const DELETION_STATE_UNION = {
  verifying: true,
  verified: true,
  queued: true,
  attention: true,
  complete: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").VerificationMethod, true>} */
const VERIFICATION_METHOD_UNION = {
  discord_dm: true,
  server_message: true,
  signed_in_ticket: true,
  other_channel: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").BotActionState, import("../frontend/api-client.js").BotActionPhase>} */
const BOT_ACTION_EXPECTED_PHASE = {
  pending: "active",
  claimed: "active",
  running: "active",
  succeeded: "succeeded",
  failed: "terminal",
  uncertain: "terminal",
  cancelled: "terminal",
  expired: "terminal",
};

/** @type {Record<import("../frontend/api-types.d.ts").MemberSyncOperation, true>} */
const MEMBER_SYNC_OPERATION_UNION = {
  pause: true,
  resume: true,
  retry: true,
  reconcile: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").BotActionPayload["kind"], true>} */
const BOT_ACTION_KIND_UNION = {
  ban: true,
  unban: true,
  set_log_channel: true,
  member_sync: true,
  leave_guild: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").SaveErrorCode, true>} */
const SAVE_ERROR_CODE_UNION = {
  save_pending: true,
  save_unknown: true,
  save_expired: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").MemorySource, true>} */
const MEMORY_SOURCE_UNION = { CgroupStat: true, CgroupUsage: true };

/** @type {Record<import("../frontend/api-types.d.ts").SortDirection, true>} */
const SORT_DIRECTION_UNION = { asc: true, desc: true };

/** @type {Record<import("../frontend/api-types.d.ts").CaseAction, true>} */
const CASE_ACTION_UNION = {
  ban: true,
  delete: true,
  kick: true,
  warning: true,
  timeout: true,
  unban: true,
  timeout_removal: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").CaseOutcome, true>} */
const CASE_OUTCOME_UNION = {
  attempted: true,
  succeeded: true,
  failed: true,
  uncertain: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").CaseSourceKind, true>} */
const CASE_SOURCE_KIND_UNION = {
  application: true,
  gateway_observation: true,
  discord_audit: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").CaseSort, true>} */
const CASE_SORT_UNION = {
  date: true,
  case: true,
  action: true,
  subject: true,
  actor: true,
  outcome: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").DatabaseUsageKind, true>} */
const DATABASE_USAGE_KIND_UNION = {
  core: true,
  guild: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").DatabaseUsageStatus, true>} */
const DATABASE_USAGE_STATUS_UNION = {
  normal: true,
  pressure: true,
  capture_paused: true,
  growth_stopped: true,
  application_paused: true,
  stale: true,
  unavailable: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").BreakdownQuality, true>} */
const BREAKDOWN_QUALITY_UNION = {
  measured: true,
  estimated: true,
  unavailable: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").DatabaseStorePolicy["kind"], true>} */
const DATABASE_STORE_POLICY_KIND_UNION = {
  shared: true,
  dedicated: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").UsageCategoryKey, true>} */
const USAGE_CATEGORY_KEY_UNION = {
  snapshot_data_bytes: true,
  moderation_evidence_data_bytes: true,
  configuration_data_bytes: true,
  operational_data_bytes: true,
  index_bytes: true,
  reusable_bytes: true,
  system_unattributed_bytes: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").DirectoryCoverage, true>} */
const DIRECTORY_COVERAGE_UNION = {
  complete: true,
  not_started: true,
  importing: true,
  stalled: true,
  reconciling: true,
  uncertain: true,
};

/** @type {Record<import("../frontend/platform-model.js").PlatformMetricKey, true>} */
const PLATFORM_METRIC_UNION = {
  warns: true,
  bans: true,
  automod: true,
  mod_actions: true,
  timeouts: true,
  joins: true,
  leaves: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").BuiltinRuleId, true>} */
const BUILTIN_RULE_ID_UNION = {
  mention_spam: true,
  attachment_flood: true,
  repeat_text: true,
  new_member_url: true,
  badword: true,
  invite: true,
  velocity: true,
  account_age: true,
  onboarding_bot_trap: true,
  known_spam: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").CoreLogEventType, true>} */
const CORE_LOG_EVENT_UNION = {
  member_join: true,
  member_leave: true,
  member_ban: true,
  member_unban: true,
  member_kick: true,
  message_edit: true,
  message_delete: true,
  message_bulk_delete: true,
  automod: true,
  mod_action: true,
  timeout_add: true,
  timeout_remove: true,
  plan_executed: true,
  system: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").ActivityLogEventType, true>} */
const ACTIVITY_LOG_EVENT_UNION = {
  member_role_update: true,
  role_change: true,
  voice_join: true,
  voice_leave: true,
  voice_move: true,
  nickname_change: true,
  username_change: true,
  thread_create: true,
  thread_update: true,
  thread_delete: true,
  automod_delete: true,
  member_rejoin: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").CommandBehaviorKind, true>} */
const COMMAND_BEHAVIOR_KIND_UNION = {
  ban: true,
  softban: true,
  unban: true,
  kick: true,
  timeout: true,
  warn: true,
  warns: true,
  warn_clear: true,
  user_info: true,
  banlist: true,
  voice: true,
  purge: true,
  say: true,
  slowmode: true,
  setname: true,
  set_prefix: true,
  help: true,
  about: true,
  stats: true,
  testregex: true,
  rule: true,
  template: true,
  logchannel: true,
  plan: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").PlanStepType, true>} */
const PLAN_STEP_TYPE_UNION = {
  reply: true,
  dm: true,
  log: true,
  add_role: true,
  remove_role: true,
  timeout: true,
  kick: true,
  ban: true,
  delete_command_message: true,
  react: true,
  wait: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").UpdateComponentName, true>} */
const UPDATE_COMPONENT_NAME_UNION = { api: true, bot: true, webui: true };

/** @type {Record<import("../frontend/api-types.d.ts").UpdateChannel, true>} */
const UPDATE_CHANNEL_UNION = { latest: true, stable: true, nightly: true };

/** @type {Record<import("../frontend/api-types.d.ts").UpdateCadence, true>} */
const UPDATE_CADENCE_UNION = { off: true, daily: true, weekly: true, monthly: true };

/** @type {Record<import("../frontend/api-types.d.ts").UpgradePhase, true>} */
const UPGRADE_PHASE_UNION = {
  preparing: true,
  stopping_api: true,
  stopping_bot: true,
  starting_bot: true,
  starting_api: true,
  complete: true,
  aborted: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").LauncherStatusState, true>} */
const LAUNCHER_STATUS_STATE_UNION = {
  unknown: true,
  blocked: true,
  required_first: true,
  optional: true,
  satisfied: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").BackupAuditAction, true>} */
const BACKUP_AUDIT_ACTION_UNION = {
  export_created: true,
  export_downloaded: true,
  restore_previewed: true,
  restore_started: true,
  restore_succeeded: true,
  restore_failed: true,
  restore_cancelled: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").BackupAuditOutcome, true>} */
const BACKUP_AUDIT_OUTCOME_UNION = {
  success: true,
  failed: true,
  cancelled: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").MemberStatusFilter, true>} */
const MEMBER_STATUS_FILTER_UNION = {
  current: true,
  banned: true,
  previously_banned: true,
  all: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").MemberSort, true>} */
const MEMBER_SORT_UNION = {
  name: true,
  user_id: true,
  joined: true,
  status: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").MemberSyncPhase, true>} */
const MEMBER_SYNC_PHASE_UNION = {
  members: true,
  bans: true,
  verify: true,
  audit: true,
  complete: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").MemberSyncState, true>} */
const MEMBER_SYNC_STATE_UNION = {
  queued: true,
  running: true,
  waiting: true,
  paused: true,
  needs_attention: true,
  complete: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").BanListSort, true>} */
const BAN_LIST_SORT_UNION = {
  subject: true,
  id: true,
  reason: true,
  actor: true,
  date: true,
  status: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").BanListStatus, true>} */
const BAN_LIST_STATUS_UNION = {
  active: true,
  unbanned: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").EventListSort, true>} */
const EVENT_LIST_SORT_UNION = {
  date: true,
  event: true,
  user: true,
  actor: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").AuditExtraEventType, true>} */
const AUDIT_EXTRA_EVENT_UNION = {
  ban_reason_edit: true,
  command_enabled: true,
  server_admin_requested: true,
  server_admin_approved: true,
  server_admin_denied: true,
  server_enrollment_requested: true,
  server_enrollment_approved: true,
  server_enrollment_denied: true,
  server_enrollment_removed: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").BunnyService, true>} */
const BUNNY_SERVICE_UNION = {
  magic_containers: true,
  core_database: true,
  guild_database: true,
  storage: true,
  cdn: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").BunnyCurrentStatus, true>} */
const BUNNY_CURRENT_STATUS_UNION = {
  available: true,
  partial: true,
  unavailable: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").MeGuildAccess, true>} */
const ME_GUILD_ACCESS_UNION = {
  none: true,
  dashboard: true,
  moderator: true,
  settings: true,
  manage: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").AccessLevel, true>} */
const ACCESS_LEVEL_UNION = {
  dashboard: true,
  moderator: true,
  settings: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").PreviewProfile, true>} */
const PREVIEW_PROFILE_UNION = {
  administrator: true,
  moderator: true,
  settings: true,
  member: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").ServerEnrollmentStatus, true>} */
const SERVER_ENROLLMENT_STATUS_UNION = {
  pending: true,
  approved: true,
  active: true,
  ended: true,
  denied: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").ManagedServerStatus, true>} */
const MANAGED_SERVER_STATUS_UNION = {
  set_up: true,
  pending: true,
  bot_not_invited: true,
  not_enrolled: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").ManagedGuildRole, true>} */
const MANAGED_GUILD_ROLE_UNION = {
  owner: true,
  administrator: true,
  manage_server: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").AdminReviewDecision, true>} */
const ADMIN_REVIEW_UNION = {
  approve: true,
  deny: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").ServerAdminErrorCode, true>} */
const SERVER_ADMIN_ERROR_CODE_UNION = {
  server_admin_grant_required: true,
  server_admin_changed: true,
  server_admin_guild_in_use: true,
  server_admin_limit: true,
  server_admin_awaiting_membership: true,
  server_admin_approval_required: true,
  server_enrollment_rate_limited: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").MediaPresetChannelKind, true>} */
const MEDIA_PRESET_CHANNEL_KIND_UNION = {
  text: true,
  announcement: true,
  voice: true,
  stage: true,
};

/** @type {Record<import("../frontend/api-types.d.ts").ServerChannelKind, true>} */
const SERVER_CHANNEL_KIND_UNION = {
  text: true,
  voice: true,
  category: true,
  announcement: true,
  stage: true,
  forum: true,
  media: true,
  other: true,
};

/** @type {import("../frontend/api-types.d.ts").ApiContractFixtures} */
const fixtures = /** @type {import("../frontend/api-types.d.ts").ApiContractFixtures} */ (
  /** @type {unknown} */ (structuralCheck)
);

/**
 * @param {readonly string[]} actual
 * @param {Record<string, unknown>} unionTable
 * @param {string} label
 */
function assertMatchesUnion(actual, unionTable, label) {
  assert.deepEqual([...actual].sort(), Object.keys(unionTable).sort(), label);
}

test("deletions wire contract matches frontend deletions-model and api-types.d.ts", () => {
  assertMatchesUnion(
    fixtures.deletions.origins,
    DELETION_ORIGIN_UNION,
    "DeletionOrigin union must match Rust DeletionOrigin",
  );
  assertMatchesUnion(
    fixtures.deletions.states,
    DELETION_STATE_UNION,
    "DeletionState union must match Rust DeletionState",
  );
  assertMatchesUnion(
    fixtures.deletions.verification_methods,
    VERIFICATION_METHOD_UNION,
    "VerificationMethod union must match Rust VerificationMethod",
  );

  assert.deepEqual(
    [...fixtures.deletions.states].sort(),
    Object.keys(DELETION_STATES).sort(),
    "DELETION_STATES must cover every Rust DeletionState variant",
  );
  assert.deepEqual(
    [...fixtures.deletions.verification_methods].sort(),
    DELETION_METHODS.map(([key]) => key).sort(),
    "DELETION_METHODS must cover every Rust VerificationMethod variant",
  );

  const countKeys = Object.keys(fixtures.deletions.sample_complete_request.result);
  const expectedCountKeys = [...DELETION_COUNTS.map(([key]) => key), "retained_active_bans"];
  assert.deepEqual(
    [...countKeys].sort(),
    [...expectedCountKeys].sort(),
    "DELETION_COUNTS + retained_active_bans must match Rust ErasureCounts fields",
  );

  assert.equal(fixtures.deletions.sample_complete_request.origin, "guild");
  assert.equal(fixtures.deletions.sample_complete_request.subject_id, null);
  assert.equal(fixtures.deletions.sample_complete_request.created_by, "9007199254740993");
  assert.equal(fixtures.deletions.sample_active_request.origin, "operator");
  assert.equal(fixtures.deletions.sample_active_request.subject_id, "123456789012345678");
  assert.ok(
    fixtures.deletions.sample_active_request.attention !== null &&
      fixtures.deletions.sample_active_request.attention in DELETION_ATTENTION,
    "active request attention code must exist in DELETION_ATTENTION",
  );

  const summary = deletionResultText(fixtures.deletions.sample_complete_request, "Example Server");
  assert.match(summary, /reference 01234567/);
  assert.match(summary, /1 member-directory entries/);
  assert.match(summary, /7 warnings, ban list and audit log records/);
  assert.match(summary, /An active ban keeps only your Discord ID/);

  const {
    sample_guild_list_response,
    sample_request_response,
    sample_step_responses,
    sample_preview_response,
    sample_owner_list_response,
    sample_owner_create_responses,
    sample_owner_step_response,
    sample_owner_preview_response,
  } = fixtures.deletions;
  assert.equal(sample_guild_list_response.enrollment_id, "enr_01");
  assert.equal(sample_guild_list_response.requests.length, 2);
  assert.ok(sample_guild_list_response.retention.unconfirmed_days > 0);
  assert.ok(sample_guild_list_response.retention.completed_days > 0);
  assert.equal(sample_request_response.request.request_id, "fedcba9876543210fedcba9876543210");
  assert.equal(sample_step_responses.length, 2);
  assert.equal(sample_step_responses[0]?.request?.request_id, "fedcba9876543210fedcba9876543210");
  assert.equal(sample_step_responses[1]?.request, null);
  assert.equal(sample_preview_response.subject_id, "123456789012345678");
  assert.equal(sample_preview_response.core.active_bans, 1);
  assert.equal(sample_owner_list_response.requests[0]?.recovery_open, true);
  assert.equal(sample_owner_list_response.hosted_guilds[0]?.guild_id, "123456789012345678");
  assert.deepEqual(sample_owner_list_response.unavailable_guilds, ["234567890123456789"]);
  assert.equal(sample_owner_create_responses.length, 2);
  const [createdResp, unreadableResp] = sample_owner_create_responses;
  assert.ok(createdResp && !("written" in createdResp));
  assert.equal(createdResp.guilds.length, 3);
  assert.ok(createdResp.guilds[0] && "ok" in createdResp.guilds[0]);
  assert.ok(createdResp.guilds[1] && "error" in createdResp.guilds[1] && createdResp.guilds[1].code === "deletion_request_active");
  assert.ok(createdResp.guilds[2] && "error" in createdResp.guilds[2] && !("code" in createdResp.guilds[2]));
  assert.ok(unreadableResp && "written" in unreadableResp && unreadableResp.written === false);
  assert.equal(sample_owner_step_response.guilds.length, 3);
  assert.ok(sample_owner_preview_response.guilds[0] && "ok" in sample_owner_preview_response.guilds[0]);
});

test("bot action states, payloads, and save errors match frontend api-client and api-types.d.ts", () => {
  assertMatchesUnion(
    fixtures.bot_actions.states,
    BOT_ACTION_EXPECTED_PHASE,
    "BotActionState union must match Rust ActionState",
  );
  assertMatchesUnion(
    fixtures.bot_actions.member_sync_operations,
    MEMBER_SYNC_OPERATION_UNION,
    "MemberSyncOperation union must match Rust MemberSyncOperation",
  );
  assertMatchesUnion(
    fixtures.bot_actions.sample_action_payloads.map((payload) => payload.kind),
    BOT_ACTION_KIND_UNION,
    "BotActionPayload['kind'] union must match Rust Action variants",
  );

  for (const state of fixtures.bot_actions.states) {
    assert.equal(
      botActionPhase({ state }),
      BOT_ACTION_EXPECTED_PHASE[state],
      `botActionPhase must classify Rust BotAction state "${state}" as "${BOT_ACTION_EXPECTED_PHASE[state]}"`,
    );
  }
  assert.equal(botActionPhase({ state: "future_unknown_state" }), "invalid");
  assert.equal(fixtures.bot_actions.sample_action.action.kind, "ban");
  assert.equal(botActionPhase(fixtures.bot_actions.sample_action), "active");
  assert.equal(fixtures.bot_actions.sample_action.guild_id, "123456789012345678");
  assert.equal(fixtures.bot_actions.sample_action.actor_id, "9007199254740993");
  assert.equal("claim" in fixtures.bot_actions.sample_action, false);
  assert.equal("server_admin_request_id" in fixtures.bot_actions.sample_action, false);

  const saveErrorCodes = Object.values(fixtures.save_errors).map((entry) => entry.body.code);
  assertMatchesUnion(
    saveErrorCodes,
    SAVE_ERROR_CODE_UNION,
    "SaveErrorCode union must match Rust SaveError wire codes",
  );
  assert.equal(fixtures.save_errors.pending.status, 202);
  assert.equal(saveFailureState(fixtures.save_errors.pending.body), "pending");
  assert.equal(fixtures.save_errors.unknown.status, 409);
  assert.equal(saveFailureState(fixtures.save_errors.unknown.body), "unknown");
  assert.equal(fixtures.save_errors.expired.status, 409);
  assert.equal(saveFailureState(fixtures.save_errors.expired.body), "expired");
});

test("resources wire contract matches frontend resource-format helpers and api-types.d.ts", () => {
  const {
    now_ms,
    current_available,
    current_stale,
    current_unavailable,
    cpu_limits,
    memory_limits,
    memory_sources,
  } = fixtures.resources;

  assertMatchesUnion(
    memory_sources,
    MEMORY_SOURCE_UNION,
    "MemorySource union must match Rust MemorySource",
  );

  const millicoresLimit = cpu_limits[0];
  assert.ok(millicoresLimit !== undefined);
  assert.deepEqual(cpuScale(millicoresLimit), {
    divisor: 1.5,
    of: "of 1.50 CPU limit",
    max: 100,
  });
  assert.deepEqual(cpuScale(cpu_limits[1]), {
    divisor: 1,
    of: "of one CPU (no CPU limit)",
    max: null,
  });

  assert.equal(memoryLimitBytes({ limit: memory_limits[0] }), 536_870_912);
  assert.equal(memoryLimitBytes({ limit: memory_limits[1] }), null);

  assert.equal(current_available.availability, "available");
  assert.equal(current_available.memory?.source, "CgroupStat");
  assert.equal(current_stale.memory?.source, "CgroupUsage");
  assert.equal(current_unavailable.availability, "unavailable");
  assert.equal(resourceFreshness(current_available, now_ms, now_ms), "fresh");
  assert.equal(resourceFreshness(current_available, now_ms, now_ms + 20_000), "stale");
  assert.equal(resourceFreshness(current_stale, now_ms, now_ms), "stale");
  assert.equal(resourceFreshness(current_unavailable, now_ms, now_ms), "unavailable");
  assert.equal(memoryLimitBytes(current_available.memory), 536_870_912);
  assert.equal(memoryLimitBytes(current_stale.memory), null);
});

test("list controls sort directions wire contract matches frontend ListSortDir and api-types.d.ts", () => {
  assertMatchesUnion(
    fixtures.list_controls.sort_directions,
    SORT_DIRECTION_UNION,
    "SortDirection union must match Rust SortDirection",
  );
});

test("cases wire contract matches frontend case-format helpers and api-types.d.ts", () => {
  const {
    actions,
    outcomes,
    source_kinds,
    sorts,
    reason_corrections,
    sample_sources,
    sample_summary,
    sample_redacted_summary,
    sample_case,
    sample_redacted_case,
    sample_list_response,
    sample_detail_response,
    sample_history_response,
    sample_note_response,
    sample_remove_response,
    sample_evidence_list_response,
    sample_delete_roles_response,
    sample_delete_roles_revision_response,
  } = fixtures.cases;

  assertMatchesUnion(actions, CASE_ACTION_UNION, "CaseAction union must match Rust CaseAction");
  assertMatchesUnion(outcomes, CASE_OUTCOME_UNION, "CaseOutcome union must match Rust CaseOutcome");
  assertMatchesUnion(
    source_kinds,
    CASE_SOURCE_KIND_UNION,
    "CaseSourceKind union must match Rust CaseSourceKind",
  );
  assertMatchesUnion(sorts, CASE_SORT_UNION, "CaseSort union must match Rust CaseSort");

  assertMatchesUnion(
    Object.keys(CASE_ACTIONS),
    CASE_ACTION_UNION,
    "CASE_ACTIONS must cover every Rust CaseAction variant",
  );
  assertMatchesUnion(
    Object.keys(CASE_OUTCOMES),
    CASE_OUTCOME_UNION,
    "CASE_OUTCOMES must cover every Rust CaseOutcome variant",
  );
  assertMatchesUnion(
    Object.keys(CASE_SOURCES),
    CASE_SOURCE_KIND_UNION,
    "CASE_SOURCES must cover every Rust CaseSourceKind variant",
  );

  const extractedKinds = sample_sources.map((source) => caseSourceKind(source));
  assert.ok(extractedKinds.every((kind) => kind !== null));
  assertMatchesUnion(
    /** @type {string[]} */ (extractedKinds),
    CASE_SOURCE_KIND_UNION,
    "caseSourceKind must extract every Rust CaseSource variant key",
  );

  for (const source of sample_sources) {
    const kind = caseSourceKind(source);
    assert.equal(
      caseAutomatic(null, kind),
      kind === "application",
      `caseAutomatic(null, ${kind}) must be true only for application cases`,
    );
  }

  assert.equal("ban_attempt_tag" in sample_case, false);
  assert.ok(caseEntry(CASE_ACTIONS, sample_summary.action) !== null);
  assert.ok(caseEntry(CASE_OUTCOMES, sample_summary.outcome) !== null);
  assert.equal(sample_summary.subject_id, "234567890123456789");
  assert.equal(sample_summary.actor_id, "9007199254740993");
  assert.equal(sample_redacted_summary.subject_id, "0");
  assert.equal(sample_redacted_summary.subject_redacted, true);
  assert.equal(sample_redacted_summary.actor_redacted, true);
  assert.equal(caseAutomatic(sample_case.actor_id, caseSourceKind(sample_case.source)), true);
  assert.deepEqual(banReasonParts(sample_case.reason), {
    rule: "spam",
    text: "repeated invite flood",
    placeholder: null,
  });
  assert.equal(sample_redacted_case.evidence, "unavailable");
  assert.equal(sample_redacted_case.redacted?.mentions, true);

  assert.equal(reason_corrections[0], "clear");
  assert.ok(
    reason_corrections[1] &&
      typeof reason_corrections[1] === "object" &&
      "set" in reason_corrections[1],
  );
  assert.equal(sample_list_response.cases[0], "0123456789abcdef0123456789abcdef");
  assert.equal(sample_list_response.names["123456789012345678"]?.display_name, "Alice");
  assert.equal(sample_list_response.total, 42);
  assert.equal(sample_detail_response.id, "0123456789abcdef0123456789abcdef");
  assert.equal(sample_detail_response.can_delete, true);
  assert.deepEqual(
    sample_history_response.history.map((item) => Object.keys(item.entry.body)[0]),
    ["note", "correction", "policy", "removed"],
  );
  assert.equal("actor_removed" in (sample_history_response.history[0]?.entry ?? {}), false);
  assert.equal(sample_history_response.history[3]?.entry.actor_removed, true);
  assert.equal(sample_note_response.result, "created");
  assert.equal(sample_remove_response.removed, true);
  assert.equal(sample_remove_response.cleanup_pending, true);
  assert.equal(sample_remove_response.discord_action_reversed, false);
  assert.equal(sample_evidence_list_response.evidence[0]?.attachment_id, "567890123456789012");
  assert.deepEqual(sample_delete_roles_response.roles, ["678901234567890123"]);
  assert.equal(sample_delete_roles_revision_response.revision, "rev_case_del_02");
});

test("database usage wire contract matches frontend usage-model helpers and api-types.d.ts", () => {
  const {
    now_ms,
    database_kinds,
    health_statuses,
    breakdown_qualities,
    policies,
    sample_measured_guild,
    sample_unavailable_core,
    sample_overview,
  } = fixtures.database_usage;

  assertMatchesUnion(
    database_kinds,
    DATABASE_USAGE_KIND_UNION,
    "DatabaseUsageKind union must match Rust DatabaseKind",
  );

  assertMatchesUnion(
    health_statuses,
    DATABASE_USAGE_STATUS_UNION,
    "DatabaseUsageStatus union must match Rust UsageHealthStatus",
  );
  assertMatchesUnion(
    Object.keys(USAGE_HEALTH),
    DATABASE_USAGE_STATUS_UNION,
    "USAGE_HEALTH must cover every Rust UsageHealthStatus variant",
  );
  assertMatchesUnion(
    breakdown_qualities,
    BREAKDOWN_QUALITY_UNION,
    "BreakdownQuality union must match Rust BreakdownQuality",
  );
  assertMatchesUnion(
    policies.map((policy) => policy.kind),
    DATABASE_STORE_POLICY_KIND_UNION,
    "DatabaseStorePolicy['kind'] union must match Rust StorePolicy",
  );

  assert.deepEqual(
    {
      limit: sample_measured_guild.policy_limits.provider_hard_limit_bytes,
      pressure: sample_measured_guild.policy_limits.pressure_bytes,
      capture: sample_measured_guild.policy_limits.capture_pause_bytes,
      growth: sample_measured_guild.policy_limits.growth_stop_bytes,
      snapshots: sample_measured_guild.policy_limits.snapshot_budget_bytes,
    },
    USAGE_DEFAULT_LIMITS,
    "USAGE_DEFAULT_LIMITS must match Rust capacity policy_limits constants",
  );

  assert.ok(sample_measured_guild.usage !== null);
  assertMatchesUnion(
    Object.keys(sample_measured_guild.usage.categories),
    USAGE_CATEGORY_KEY_UNION,
    "Rust UsageCategories fields must match UsageCategoryKey",
  );
  assertMatchesUnion(
    USAGE_CATEGORIES.map(([, key]) => key),
    USAGE_CATEGORY_KEY_UNION,
    "USAGE_CATEGORIES must cover every Rust UsageCategories field",
  );

  const guildLimits = usageLimits(sample_measured_guild);
  assert.equal(usageTitle(sample_measured_guild), "Guild database · 9007199254740993");
  const guildFacts = usageFacts(
    sample_measured_guild,
    USAGE_HEALTH[sample_measured_guild.status],
    guildLimits,
    now_ms,
  );
  assert.ok(guildFacts.some(([k, v]) => k === "Snapshot table" && v.startsWith("40.00 MB")));
  assert.ok(!guildFacts.some(([k]) => k === "Bot growth guard"));

  const coreLimits = usageLimits(sample_unavailable_core);
  assert.equal(usageTitle(sample_unavailable_core), "Core database");
  const coreFacts = usageFacts(
    sample_unavailable_core,
    USAGE_HEALTH[sample_unavailable_core.status],
    coreLimits,
    now_ms,
  );
  assert.ok(coreFacts.some(([k, v]) => k === "Measurement" && v === "Timed out"));
  assert.ok(!coreFacts.some(([k]) => k === "Breakdown"));
  assert.deepEqual(sample_overview.databases[1]?.allocation_history, [{
    sampled_at: sample_measured_guild.usage.sampled_at,
    allocated_bytes: sample_measured_guild.usage.allocated_bytes,
  }]);

  assert.equal(sample_overview.catalog_status, "complete");
  assert.equal(sample_overview.generated_at, now_ms);
  assert.deepEqual(
    sample_overview.databases.map((db) => db.id),
    ["core", "guild_01"],
  );
});

test("platform analytics wire contract matches frontend platform-model helpers and api-types.d.ts", () => {
  const {
    ranges,
    directory_coverages,
    sample_analytics,
    sample_members_responses,
    sample_analytics_with_members,
    sample_analytics_without_members,
  } = fixtures.platform_analytics;

  assert.deepEqual([...ranges], [7, 30, 90]);
  assertMatchesUnion(
    directory_coverages,
    DIRECTORY_COVERAGE_UNION,
    "DirectoryCoverage union must match Rust DirectoryCoverage",
  );
  assertMatchesUnion(
    PLATFORM_METRICS.map(([key]) => key),
    PLATFORM_METRIC_UNION,
    "PLATFORM_METRICS must match Rust AnalyticsPoint metric fields",
  );

  const point = sample_analytics.series[0];
  assert.ok(point !== undefined);
  assertMatchesUnion(
    Object.keys(point).filter((key) => key !== "day"),
    PLATFORM_METRIC_UNION,
    "AnalyticsPoint fields (minus day) must match PLATFORM_METRICS",
  );
  assertMatchesUnion(
    Object.keys(sample_analytics.previous),
    PLATFORM_METRIC_UNION,
    "PreviousTotals fields must match PLATFORM_METRICS",
  );

  const rows = platformRows(
    sample_analytics,
    {
      status: "complete",
      servers: 1,
      guilds_counted: 1,
      by_guild: { "9007199254740993": { current: 50, coverage: "complete" } },
    },
    false,
    new Set(["9007199254740993"]),
  );
  assert.equal(rows.length, 2);
  assert.equal(rows[0]?.actions, platformActions(sample_analytics.guilds[0]));
  assert.equal(rows[0]?.actions, 8);
  assert.equal(rows[0]?.members, 50);
  assert.equal(rows[0]?.coverage, null);
  assert.equal(rows[1]?.name, null);
  assert.equal(rows[1]?.previous?.joins, null);

  for (const coverage of directory_coverages) {
    const [activeRow] = platformRows(
      sample_analytics,
      {
        status: coverage === "complete" ? "complete" : "partial",
        servers: 1,
        guilds_counted: 1,
        by_guild: { "9007199254740993": { current: 50, coverage } },
      },
      false,
      new Set(["9007199254740993"]),
    );
    assert.equal(
      activeRow?.coverage,
      coverage === "complete" ? null : coverage,
      `platformRows must project Rust DirectoryCoverage "${coverage}" cleanly`,
    );
  }
  const [outsideRow] = platformRows(sample_analytics, { by_guild: {} }, false, new Set(["111"]));
  assert.equal(outsideRow?.coverage, "outside_snapshot");
  const [unavailableRow] = platformRows(
    sample_analytics,
    { by_guild: {} },
    false,
    new Set(["9007199254740993"]),
  );
  assert.equal(unavailableRow?.coverage, "unavailable");
  const [loadingRow] = platformRows(sample_analytics, { by_guild: {} }, true, new Set(["111"]));
  assert.equal(loadingRow?.coverage, null);

  const rankings = platformRankings(rows, { warns: 4, bans: 2, automod: 5, mod_actions: 3, timeouts: 1, joins: 12, leaves: 3 });
  assert.equal(rankings.most[0]?.key, "9007199254740993");
  assert.equal(rankings.movers[0]?.text, "+3");

  assert.deepEqual(
    sample_members_responses.map((r) => r.status),
    ["unavailable", "complete", "partial"],
  );
  const partialMembers = sample_members_responses[2];
  assert.ok(partialMembers && partialMembers.status === "partial");
  assert.equal(partialMembers.by_guild["9007199254740993"]?.coverage, "uncertain");
  assert.deepEqual(partialMembers.snapshot_guild_ids, ["9007199254740993"]);
  assert.equal(sample_analytics_with_members.members?.status, "complete");
  assert.equal("members" in sample_analytics_without_members, false);
  assert.equal(sample_analytics_without_members.window_days, 30);
});

test("config rules, commands, behaviors, plan steps, and settings match frontend models and api-types.d.ts", () => {
  const {
    rule_ids,
    automod_window_max_secs,
    automod_velocity_max_messages,
    event_types,
    activity_log_events,
    nickname_reconcile_states,
    default_settings,
    sample_settings_override,
    sample_rule,
    sample_behaviors,
    sample_plan_steps,
    sample_builtin_command,
    sample_plan_command,
    sample_ok_response,
    sample_guild_config,
    sample_update_settings_response,
    sample_rule_detail_response,
    sample_rule_mutation_responses,
    sample_add_badword_responses,
    sample_delete_badword_response,
    sample_command_list_response,
    sample_command_detail_response,
    sample_create_command_response,
    sample_template_list_response,
    sample_template_detail_response,
    sample_template_mutation_response,
    sample_log_filter_response,
    sample_log_channel_list_response,
    sample_log_channel_detail_response,
    sample_copy_config_response,
    sample_test_badwords_response,
    sample_test_regex_response,
    sample_guild_stats_responses,
    sample_guild_analytics_response,
  } = fixtures.config;

  assertMatchesUnion(rule_ids, BUILTIN_RULE_ID_UNION, "BuiltinRuleId union must match Rust RULE_IDS");
  assertMatchesUnion(
    [...Object.keys(RULE_TRIGGERS), ONBOARDING_TRAP_RULE],
    BUILTIN_RULE_ID_UNION,
    "RULE_TRIGGERS + ONBOARDING_TRAP_RULE must match Rust RULE_IDS",
  );
  assertMatchesUnion(
    event_types,
    CORE_LOG_EVENT_UNION,
    "CoreLogEventType union must match Rust EVENT_TYPES",
  );
  assertMatchesUnion(
    activity_log_events,
    ACTIVITY_LOG_EVENT_UNION,
    "ActivityLogEventType union must match Rust ACTIVITY_LOG_EVENTS",
  );
  assertMatchesUnion(
    sample_behaviors.map((behavior) => behavior.kind),
    COMMAND_BEHAVIOR_KIND_UNION,
    "CommandBehaviorKind union must match Rust Behavior variants",
  );
  assertMatchesUnion(
    [...Object.keys(COMMAND_BEHAVIORS), "plan"],
    COMMAND_BEHAVIOR_KIND_UNION,
    "COMMAND_BEHAVIORS + plan must cover every Rust Behavior variant",
  );
  assertMatchesUnion(
    sample_plan_steps.map((step) => step.type),
    PLAN_STEP_TYPE_UNION,
    "PlanStepType union must match Rust PlanStep variants",
  );
  assertMatchesUnion(
    Object.keys(PLAN_STEP_LABELS),
    PLAN_STEP_TYPE_UNION,
    "PLAN_STEP_LABELS must cover every Rust PlanStep variant",
  );

  // Automod bounds in rule-model.js must match Rust constants.
  const velocityField = RULE_TRIGGERS.velocity.fields?.[0];
  assert.equal(velocityField?.max, automod_velocity_max_messages);
  assert.equal(
    spamThresholds(
      { mode: "exact_text", window_secs: automod_window_max_secs, min_channels: 2, min_length: 1 },
      "repeat_text",
    ),
    true,
  );
  assert.equal(
    spamThresholds(
      { mode: "exact_text", window_secs: automod_window_max_secs + 1, min_channels: 2, min_length: 1 },
      "repeat_text",
    ),
    false,
  );

  // Live Rust RuleDef wire payload works directly with rule-model helpers.
  assert.equal(
    describeRuleActions(sample_rule),
    "Strike 1: Warn · Strike 3: Timeout 10 min",
  );
  assert.deepEqual(canonicalRuleExemptions(sample_rule), {
    whitelist_roles: ["9007199254740993"],
    whitelist_channels: ["123456789012345678"],
    whitelist_users: ["234567890123456789"],
    include_channels: ["345678901234567890"],
    skip_moderators: true,
  });
  assert.match(
    formatRuleSummaryFor({ rule_id: "mention_spam", effective: sample_rule }),
    /More than 5.*10 seconds.*Strike 1: Warn/i,
  );
  assert.match(summarizeRuleActions(sample_rule), /Strike 3: timeout \(10m, Repeated mention spam\)/);
  assert.match(summarizeRuleExemptions(sample_rule), /skip moderators/);

  // Every Rust PlanStep variant renders its exact phrase and preserves all fields via planStepFor.
  const names = { roles: [{ id: "9007199254740993", name: "Moderators" }] };
  /** @type {Record<import("../frontend/api-types.d.ts").PlanStepType, string>} */
  const expectedPlanStepPhrases = {
    reply: "replies “Done {target}”",
    dm: "DMs “Heads up {target}”",
    log: "logs Plan executed",
    add_role: "gives @Moderators",
    remove_role: "removes @Moderators",
    timeout: "times out the target for 15 min",
    kick: "kicks the target",
    ban: "bans the target (deleting 1 day of messages)",
    delete_command_message: "deletes the command message",
    react: "reacts ok",
    wait: "waits 5s",
  };
  for (const step of sample_plan_steps) {
    assert.equal(planStepPhrase(step, names), expectedPlanStepPhrases[step.type]);
    assert.deepEqual(planStepFor(step.type, step), step);
  }

  // Live Rust CommandDef wire payloads (including omitted grant_roles / builtin_override) work directly.
  assert.equal(default_settings.prefix, "!");
  assert.equal(sample_settings_override.prefix, "?");
  assert.equal(commandFormError(sample_builtin_command), null);
  assert.equal(commandFormError(sample_plan_command), null);
  assert.equal(
    summarizeCommandBehavior(sample_builtin_command),
    "ban (default_reason=Rule violation, delete_days=1)",
  );
  assert.match(summarizeCommandBehavior(sample_plan_command), /^plan \(11\): reply/);
  assert.match(
    commandSummaryText(sample_builtin_command, names, default_settings.prefix),
    /^!ban <user> \[reason\]: bans the target, deletes 1 day of messages and replies “Banned \{target\}”\. Mods and up or 1 allowed role, with 1 chosen role, in 1 channel, 5s cooldown\. Logs Member ban\.$/,
  );
  assert.equal("grant_roles" in sample_plan_command, false);
  assert.equal("builtin_override" in sample_plan_command, false);
  assert.match(
    commandSummaryText(sample_plan_command, names, default_settings.prefix),
    /^!welcome <user>: .*gives @Moderators.*Logs Plan executed\.$/,
  );

  assert.deepEqual([...nickname_reconcile_states], ["pending", "dormant", "terminal", "future_state"]);
  assert.equal(sample_ok_response.ok, true);
  assert.equal(sample_guild_config.config_revision, "rev_cfg_01");
  assert.equal("bot_name" in (sample_guild_config.settings_override ?? {}), false);
  assert.equal(sample_guild_config.badwords[0]?.guild_id, "9007199254740993");
  assert.equal("error" in (sample_guild_config.badwords[0] ?? {}), false);
  assert.equal(sample_guild_config.badwords[1]?.valid, false);
  assert.equal(sample_guild_config.badwords[1]?.error, "invalid regex");
  assert.equal(sample_guild_config.known_spam[0]?.id, "9007199254740995");
  assert.equal(sample_guild_config.known_spam[0]?.guild_id, "9007199254740993");
  assert.equal(sample_guild_config.templates[0]?.event, "automod_delete");
  assert.ok((sample_guild_config.templates[0]?.cleanup_variables.length ?? 0) > 0);
  assert.equal(sample_rule_detail_response.effective.name, sample_rule.name);
  assert.equal(sample_rule_mutation_responses[0]?.config_patch?.cleared_guild_override, true);
  assert.equal("config_patch" in (sample_rule_mutation_responses[1] ?? {}), false);
  assert.equal(sample_command_list_response.guild[0]?.[0], "ban");
  assert.equal(sample_command_detail_response.effective?.name, "ban");
  assert.equal(sample_create_command_response.name, "welcome");
  assert.equal(sample_template_list_response.guild[0]?.[0], "automod_delete");
  assert.equal(sample_template_detail_response.effective, "Custom AutoMod alert for {user}");
  assert.equal(sample_log_filter_response.ignore.users[0], "123456789012345678");
  assert.equal(sample_log_channel_list_response.guild[0]?.channel_id, "345678901234567890");
  assert.equal(sample_log_channel_detail_response.effective, "345678901234567890");
  assert.equal(sample_copy_config_response.skipped_badwords, 1);
  assert.equal(sample_test_badwords_response.matches[0]?.source, "guild");
  assert.equal(sample_test_regex_response.normalized_match, true);
  assert.equal(sample_guild_stats_responses[0]?.cases, 15);
  assert.equal("cases" in (sample_guild_stats_responses[1] ?? {}), false);
  assert.equal(sample_guild_analytics_response.moderators[0]?.moderator_id, "9007199254740993");
  assert.equal(sample_guild_analytics_response.moderators[0]?.name, "Moderator");
  assert.equal("name" in (sample_guild_analytics_response.moderators[1] ?? {}), false);

  // Feed live Rust-serialized config + mutation patches directly into frontend config-patch reducer.
  const mutableConfig = /** @type {import("../frontend/config-patch.js").MutableGuildConfig} */ (
    JSON.parse(JSON.stringify(sample_guild_config))
  );
  const beforeRejectedSettings = structuredClone(mutableConfig);
  assert.equal(applyConfigMutationPatch(mutableConfig, sample_update_settings_response.config_patch), false);
  assert.deepEqual(mutableConfig, beforeRejectedSettings);
  assert.equal(
    applyConfigMutationPatch(mutableConfig, {
      ...sample_update_settings_response.config_patch,
      sync_nickname: false,
    }),
    true,
  );
  assert.equal(mutableConfig.settings?.prefix, "?");
  assert.equal(mutableConfig.settings?.bot_name, "Sentinel");

  const rulePatch = sample_rule_mutation_responses[0]?.config_patch;
  assert.ok(rulePatch);
  assert.ok(mutableConfig.rules?.[0]);
  mutableConfig.rules[0].guild_override = null;
  mutableConfig.rules[0].effective = { ...mutableConfig.rules[0].effective, dry_run: true };
  assert.equal(applyConfigMutationPatch(mutableConfig, rulePatch), true);
  assert.deepEqual(mutableConfig.rules[0]?.guild_override, rulePatch.value);
  assert.equal(mutableConfig.rules[0]?.effective.dry_run, false);
  assert.equal(
    applyConfigMutationPatch(mutableConfig, {
      ...rulePatch,
      scope: "global",
    }),
    true,
  );
  assert.equal(mutableConfig.rules[0]?.guild_override, null);

  const [singleBadwordAdd, manyBadwordAdd] = sample_add_badword_responses;
  assert.ok(singleBadwordAdd && "id" in singleBadwordAdd);
  assert.ok(manyBadwordAdd && !("id" in manyBadwordAdd));
  const beforeRejectedBadwords = structuredClone(mutableConfig);
  assert.equal(applyConfigMutationPatch(mutableConfig, manyBadwordAdd.config_patch), false);
  assert.deepEqual(mutableConfig, beforeRejectedBadwords);
  assert.deepEqual(mutableConfig.badwords?.map((row) => row.id), [41, 42]);
  assert.equal(applyConfigMutationPatch(mutableConfig, sample_delete_badword_response.config_patch), true);
  assert.deepEqual(mutableConfig.badwords?.map((row) => row.id), [42]);
  assert.equal(applyConfigMutationPatch(mutableConfig, singleBadwordAdd.config_patch), true);
  assert.deepEqual(mutableConfig.badwords?.map((row) => row.id), [42, 41]);
  assert.equal(mutableConfig.badwords?.[1]?.guild_id, "9007199254740993");

  assert.equal(applyConfigMutationPatch(mutableConfig, sample_template_mutation_response.config_patch), true);
  assert.equal(
    mutableConfig.templates?.[0]?.effective,
    "Updated AutoMod alert for {user}",
  );
});

test("administration updates and backups wire contracts match frontend administration-model and api-types.d.ts", () => {
  const {
    now_secs,
    update_components,
    update_channels,
    update_cadences,
    upgrade_phases,
    active_upgrade_phases,
    launcher_states,
    sample_launcher_statuses,
    sample_component_update,
    sample_boot_mismatch,
    sample_service_upgrade,
    sample_updates_snapshot,
    sample_update_install_queued,
    sample_recovery_status,
    sample_recovery_operation,
    backup_audit_actions,
    backup_audit_outcomes,
    sample_backup_artifact,
    sample_backup_job,
    sample_backup_job_response,
    sample_backup_audit,
    sample_backup_preview,
    sample_backup_restore_previews,
    sample_backup_restore_unlock,
    sample_backup_restore_cancel,
    sample_backups_overview,
  } = fixtures.administration;

  assertMatchesUnion(
    update_components,
    UPDATE_COMPONENT_NAME_UNION,
    "UpdateComponentName union must match Rust UPDATE_COMPONENTS",
  );
  assertMatchesUnion(
    Object.keys(COMPONENT_DESCRIPTIONS),
    UPDATE_COMPONENT_NAME_UNION,
    "COMPONENT_DESCRIPTIONS must cover every Rust update component",
  );
  assertMatchesUnion(
    update_channels,
    UPDATE_CHANNEL_UNION,
    "UpdateChannel union must match Rust UPDATE_CHANNELS",
  );
  assertMatchesUnion(
    UPDATE_CHANNELS,
    UPDATE_CHANNEL_UNION,
    "UPDATE_CHANNELS must cover every Rust update channel",
  );
  assertMatchesUnion(
    update_cadences,
    UPDATE_CADENCE_UNION,
    "UpdateCadence union must match Rust UPDATE_CADENCES",
  );
  assertMatchesUnion(
    UPDATE_CADENCES,
    UPDATE_CADENCE_UNION,
    "UPDATE_CADENCES must cover every Rust update cadence",
  );
  assertMatchesUnion(
    upgrade_phases,
    UPGRADE_PHASE_UNION,
    "UpgradePhase union must match Rust UpgradePhase variants",
  );
  assertMatchesUnion(
    Object.keys(ACTIVE_UPGRADE_PHASES),
    UPGRADE_PHASE_UNION,
    "ACTIVE_UPGRADE_PHASES must cover every Rust UpgradePhase variant",
  );
  assertMatchesUnion(
    launcher_states,
    LAUNCHER_STATUS_STATE_UNION,
    "LauncherStatusState union must match Rust launcher_status states",
  );
  assertMatchesUnion(
    sample_launcher_statuses.map((entry) => entry.state),
    LAUNCHER_STATUS_STATE_UNION,
    "sample_launcher_statuses must emit every LauncherStatusState variant",
  );
  assertMatchesUnion(
    backup_audit_actions,
    BACKUP_AUDIT_ACTION_UNION,
    "BackupAuditAction union must match Rust BackupAuditAction variants",
  );
  assertMatchesUnion(
    backup_audit_outcomes,
    BACKUP_AUDIT_OUTCOME_UNION,
    "BackupAuditOutcome union must match Rust BackupAuditOutcome variants",
  );

  // Frontend active-phase classification must match Rust UpgradePhase::active(self) on every variant.
  const rustActivePhases = new Set(active_upgrade_phases);
  for (const phase of upgrade_phases) {
    assert.equal(
      isActiveUpgradePhase(phase),
      rustActivePhases.has(phase),
      `isActiveUpgradePhase("${phase}") must match Rust UpgradePhase::active()`,
    );
  }
  assert.equal(isActiveUpgradePhase(sample_service_upgrade.phase), true);
  assert.equal(sample_service_upgrade.bot.prepared, true);
  assert.equal(sample_service_upgrade.bot.ready, false);

  // Live Rust ComponentUpdate & BootMismatchRecord wire payloads work directly with administration-model helpers.
  const nowMs = now_secs * 1000;
  assert.equal(applicationPending(sample_component_update), true);
  assert.equal(componentPending(sample_component_update), true);
  assert.equal(
    releaseText(sample_component_update.candidate),
    "v1.4.2 · 1111111111111111111111111111111111111111 · 2026-02-20T00:00:00Z",
  );
  assert.equal(formatAge(sample_component_update.checked_at, nowMs), "2 minutes ago");
  assert.equal(formatUptime(sample_component_update.observed?.started_at, nowMs), "1h 0m 0s");
  assert.equal(sample_boot_mismatch.component, "api");
  assert.equal(sample_boot_mismatch.expected.release_id, "v1.4.2");

  // Live Rust backup wire payloads work directly with administration-model helpers.
  assert.equal(formatBackupBytes(sample_backup_artifact.archive_bytes), "512.0 KiB");
  assert.equal(shortChecksum(sample_backup_artifact.archive_sha256), "eeeeeeeeeeee…");
  assert.equal(sample_backup_job.artifact?.id, sample_backup_artifact.id);
  assert.equal(sample_backup_audit.actor_user_id, "9007199254740993");
  assert.equal(shortChecksum(sample_backup_audit.archive_checksum), "eeeeeeeeeeee…");
  assert.equal(sample_backup_preview.confirmation_phrase, "RESTORE EEEEEEEE");
  assert.equal(formatBackupBytes(sample_backup_preview.evidence.total_bytes), "64.0 KiB");
  assert.equal(sample_backup_preview.guild_stores[0]?.policy.kind, "dedicated");
  if (sample_backup_preview.guild_stores[0]?.policy.kind === "dedicated") {
    assert.equal(sample_backup_preview.guild_stores[0].policy.guild_id, "9007199254740993");
  }

  // Top-level UpdatesSnapshotWire and BackupsOverviewWire payloads match administration.js expectations.
  assert.equal(sample_updates_snapshot.components.length, 1);
  assert.equal(sample_updates_snapshot.compatibility.api?.installable, true);
  assert.equal("reason" in (sample_updates_snapshot.compatibility.api ?? {}), false);
  assert.equal(sample_updates_snapshot.compatibility.bot?.installable, false);
  assert.equal(sample_updates_snapshot.compatibility.bot?.reason, "schema migration required");
  assert.equal(sample_updates_snapshot.launchers.api?.state, "optional");
  assert.equal(isActiveUpgradePhase(sample_updates_snapshot.service_upgrade?.phase), true);
  assert.equal(sample_backups_overview.deployment.configured_stores.length, 2);
  assert.equal(formatBackupBytes(sample_backups_overview.deployment.size_cap_bytes), "4.00 GiB");
  assert.equal(sample_backups_overview.audit[0]?.actor_user_id, "9007199254740993");

  assert.equal(sample_update_install_queued.queued, true);
  assert.equal(sample_update_install_queued.component, "bot");
  assert.equal(sample_recovery_status.core_schema, 20);
  assert.equal(sample_recovery_status.operation?.id, sample_service_upgrade.id);
  assert.equal(sample_recovery_status.launchers.api?.state, "optional");
  assert.equal(sample_recovery_operation.operation.phase, "starting_bot");
  assert.equal(sample_backup_job_response.job.id, sample_backup_job.id);
  assert.equal(sample_backup_restore_previews.length, 2);
  const [encryptedPreview, plainPreview] = sample_backup_restore_previews;
  assert.ok(encryptedPreview && "archive_sha256" in encryptedPreview);
  assert.equal(encryptedPreview.needs_password, true);
  assert.ok(plainPreview && "preview" in plainPreview);
  assert.equal(plainPreview.needs_password, false);
  assert.equal(sample_backup_restore_unlock.preview_id, "prev_enc_01");
  assert.equal(sample_backup_restore_unlock.needs_password, false);
  assert.equal(sample_backup_restore_unlock.preview.confirmation_phrase, "RESTORE EEEEEEEE");
  assert.equal(sample_backup_restore_cancel.cancelled, true);
});

test("members and bans wire contracts match frontend members-model and api-types.d.ts", () => {
  const {
    status_filters,
    sorts: member_sorts,
    sync_phases,
    sync_states,
    sample_profile,
    sample_list_response,
    sample_directory_totals,
    sample_clean_directory_totals,
    sample_history_page,
    sample_sync_status,
  } = fixtures.members;
  const {
    sorts: ban_sorts,
    statuses: ban_statuses,
    event_sorts,
    sample_ban,
    sample_moderator,
    sample_reason_edit,
    sample_bans_response,
  } = fixtures.bans;

  assertMatchesUnion(
    status_filters,
    MEMBER_STATUS_FILTER_UNION,
    "MemberStatusFilter union must match Rust MemberStatusFilter",
  );
  assertMatchesUnion(
    member_sorts,
    MEMBER_SORT_UNION,
    "MemberSort union must match Rust MemberSort",
  );
  assertMatchesUnion(
    sync_phases,
    MEMBER_SYNC_PHASE_UNION,
    "MemberSyncPhase union must match Rust MemberSyncPhase",
  );
  assertMatchesUnion(
    sync_states,
    MEMBER_SYNC_STATE_UNION,
    "MemberSyncState union must match Rust MEMBER_SYNC_STATES",
  );
  assertMatchesUnion(
    Object.keys(MEMBER_SYNC_STATUS_LABELS),
    MEMBER_SYNC_STATE_UNION,
    "MEMBER_SYNC_STATUS_LABELS must cover every Rust MemberSyncState",
  );
  assert.deepEqual(
    Object.keys(MEMBER_DIRECTORY_COVERAGE).sort(),
    [
      ...fixtures.platform_analytics.directory_coverages.filter((c) => c !== "complete"),
      "unavailable",
    ].sort(),
    "MEMBER_DIRECTORY_COVERAGE must cover every non-complete DirectoryCoverage plus unavailable",
  );
  assertMatchesUnion(
    ban_sorts,
    BAN_LIST_SORT_UNION,
    "BanListSort union must match Rust BanListSort",
  );
  assertMatchesUnion(
    ban_statuses,
    BAN_LIST_STATUS_UNION,
    "BanListStatus union must match Rust BanListStatus",
  );
  assertMatchesUnion(
    event_sorts,
    EVENT_LIST_SORT_UNION,
    "EventListSort union must match Rust EventListSort",
  );

  // Live Rust DirectoryTotals & MemberSyncStatus wire payloads work directly with members-model helpers.
  const uncertainBadge = formatMemberDirectoryBadge(sample_directory_totals, "9007199254740993");
  assert.ok(uncertainBadge);
  assert.equal(uncertainBadge.label, "unverified");
  assert.match(uncertainBadge.title, /planned bot restart/);
  assert.match(uncertainBadge.title, /awaiting scheduled reconciliation/);
  assert.match(uncertainBadge.title, /Next attempt:/);
  assert.equal(formatMemberDirectoryBadge(sample_clean_directory_totals, "9007199254740993"), null);
  assert.equal("reconciliation_reason" in sample_clean_directory_totals, false);

  const importingBadge = formatMemberDirectoryBadge(sample_sync_status, "9007199254740993", {
    importingLabel: "partial",
  });
  assert.ok(importingBadge);
  assert.equal(importingBadge.label, "partial");
  assert.equal(memberSyncStatusLabel(sample_sync_status.status), "Running");
  assert.equal(memberSyncStatusLabel("future_sync_state"), "future_sync_state");
  assert.equal(memberDuration((sample_sync_status.overall_remaining_seconds ?? 0) * 1000), "1 min");
  assert.equal(
    memberPageLabel(1, 0, 1, sample_directory_totals.current),
    `Page 1 · ${(1).toLocaleString()}–${(1).toLocaleString()} of ${sample_directory_totals.current.toLocaleString()}`,
  );
  assert.equal(sample_profile.user_id, "123456789012345678");
  assert.equal(sample_list_response.members[0]?.user_id, sample_profile.user_id);
  assert.equal(sample_list_response.next_cursor, "cursor_members_02");
  assert.equal(sample_list_response.total, 125);
  assert.equal(sample_history_page.entries[0]?.moderator_id, "9007199254740993");
  assert.match(memberGapCause(sample_directory_totals.reconciliation_reason, ""), /planned bot restart/);

  // Live Rust BanRow, BanListModerator, BanReasonEdit, and BotAction wire payloads.
  assert.equal(sample_ban.guild_id, "9007199254740993");
  assert.equal(sample_ban.user_id, "123456789012345678");
  assert.equal(sample_ban.moderator_id, "234567890123456789");
  assert.equal(sample_ban.reason_edited_by, "345678901234567890");
  assert.equal(sample_moderator.id, "234567890123456789");
  assert.equal(sample_reason_edit.changed, true);
  assert.equal(botActionOutcomeText(fixtures.bot_actions.sample_action), null);
  assert.equal(
    banReceiptText(fixtures.bot_actions.sample_action),
    "The bot is banning this user…",
  );
  assert.equal(
    banReceiptText({ ...fixtures.bot_actions.sample_action, state: "succeeded", outcome: "banned" }),
    "Banned in Discord.",
  );
  assert.equal(sample_bans_response.bans[0]?.user_id, sample_ban.user_id);
  assert.equal(sample_bans_response.names["123456789012345678"]?.display_name, "Alice");
  assert.equal(sample_bans_response.total, 1);
  assert.equal(sample_bans_response.next_cursor, "cursor_bans_02");
  assert.equal(sample_bans_response.moderators[0]?.id, sample_moderator.id);
});

test("audit and bunny costs wire contracts match frontend models and api-types.d.ts", () => {
  const { extra_event_types, sample_event, sample_events_responses } = fixtures.audit;
  const {
    services,
    current_statuses,
    sample_not_configured,
    sample_unavailable,
    sample_configured,
  } = fixtures.bunny_costs;

  assertMatchesUnion(
    extra_event_types,
    AUDIT_EXTRA_EVENT_UNION,
    "AuditExtraEventType union must match Rust AUDIT_EXTRA_EVENT_TYPES",
  );
  assertMatchesUnion(
    AUDIT_EXTRA_EVENT_TYPES,
    AUDIT_EXTRA_EVENT_UNION,
    "AUDIT_EXTRA_EVENT_TYPES in audit-model.js must match Rust AUDIT_EXTRA_EVENT_TYPES",
  );
  assert.deepEqual(
    Object.keys(AUDIT_EVENT_SUMMARIES).sort(),
    [...fixtures.config.event_types, ...extra_event_types].sort(),
    "AUDIT_EVENT_SUMMARIES must cover every core log event plus every Rust AUDIT_EXTRA_EVENT_TYPES entry",
  );

  // Live Rust EventRow wire payload works directly with audit-model helpers.
  assert.equal(sample_event.guild_id, "9007199254740993");
  assert.equal(sample_event.user_id, "123456789012345678");
  assert.equal(sample_events_responses.length, 2);
  const [legacyEvents, pagedEvents] = sample_events_responses;
  assert.ok(Array.isArray(legacyEvents));
  assert.equal(legacyEvents[0]?.id, sample_event.id);
  assert.ok(pagedEvents && !Array.isArray(pagedEvents) && "events" in pagedEvents);
  assert.equal(pagedEvents.events[0]?.id, sample_event.id);
  assert.equal(pagedEvents.names["123456789012345678"]?.display_name, "Alice");
  assert.equal(pagedEvents.next_cursor, "cursor_events_02");
  assert.equal(sample_event.actor_id, "234567890123456789");
  assert.deepEqual(auditEventSummary(sample_event), {
    text: "Ban reason changed from “Spam links” to “Phishing links in #general”",
    banId: 42,
  });

  assertMatchesUnion(
    services,
    BUNNY_SERVICE_UNION,
    "BunnyService union must match Rust BunnyService",
  );
  assertMatchesUnion(
    current_statuses,
    BUNNY_CURRENT_STATUS_UNION,
    "BunnyCurrentStatus union must match Rust CurrentStatus",
  );
  assert.deepEqual(
    BUNNY_COST_SERVICES.map(([key]) => key),
    ["magic_containers", "database", "storage", "cdn"],
  );

  // Live Rust Bunny Provider variants work directly with costs-model helpers.
  assert.equal(sample_not_configured.status, "not_configured");
  if (sample_not_configured.status === "not_configured") {
    assert.equal(sample_not_configured.reason, "no_scoped_read_only_key");
  }
  assert.equal(sample_unavailable.status, "unavailable");
  if (sample_unavailable.status === "unavailable") {
    assert.equal(
      bunnyUnavailableMessage(sample_unavailable.reason),
      "Check the scoped statistics keys and resource IDs, then restart the API.",
    );
  }
  assert.equal(sample_configured.status, "configured");
  if (sample_configured.status === "configured") {
    assert.equal(sample_configured.month, "2026-02");
    assert.equal(bunnyUsd(sample_configured.magic_containers?.month_to_date_usd), "$8.42");
    assert.equal(bunnyUsd(sample_configured.storage?.month_to_date_usd), "<$0.01");
    assert.equal(bunnyCpuAverageText(sample_configured.magic_cpu_hourly_averages), "0.15–0.42");
    assert.equal(bunnyRefreshStatus(sample_configured.magic_containers), null);
    assert.equal(
      bunnyRefreshStatus(sample_configured.database),
      "Some configured figures are unavailable",
    );
    assert.equal("projection_partial" in (sample_configured.magic_containers ?? {}), false);
    assert.equal(sample_configured.database?.projection_partial, true);

    const totalMtd = sumBunnyEstimates([
      sample_configured.magic_containers?.month_to_date_usd,
      sample_configured.database?.month_to_date_usd,
      sample_configured.storage?.month_to_date_usd,
      sample_configured.cdn?.month_to_date_usd,
    ]);
    assert.ok(totalMtd !== null);
    assert.equal(Number(totalMtd.toFixed(3)), 11.175);

    const rows = bunnyHistoryRows(
      sample_configured.history,
      BUNNY_COST_SERVICES,
      BUNNY_COST_SERVICES,
    );
    assert.equal(rows.length, 2);
    const jan = rows[0];
    const dec = rows[1];
    assert.ok(jan && dec);
    assert.equal(jan.month, "2026-01");
    assert.equal(jan.unknown, true);
    assert.ok(jan.subtotal !== null);
    assert.equal(Number(jan.subtotal.toFixed(2)), 14.67);
    assert.equal(jan.parts.find((p) => p.key === "magic_containers")?.partial, true);
    assert.equal(jan.parts.find((p) => p.key === "database")?.changed, true);
    assert.equal(
      jan.parts.find((p) => p.key === "storage")?.display,
      "$0.02 + unknown egress rate",
    );
    assert.equal(dec.month, "2025-12");
    assert.equal("cdn" in (sample_configured.history[1] ?? {}), false);
    assert.equal(dec.subtotal, null);
    assert.equal(dec.unknown, true);
  }
});

test("session, access roles, and server enrollments wire contracts match frontend enrollment-model and api-types.d.ts", () => {
  const {
    guild_access_levels,
    access_levels,
    preview_profiles,
    sample_me,
    sample_logout,
    sample_access_roles,
    sample_access_roles_without_delete,
    sample_access_roles_save,
    sample_access_roles_body,
  } = fixtures.session;
  const {
    enrollment_statuses,
    managed_server_statuses,
    managed_guild_roles,
    admin_reviews,
    error_codes,
    sample_enrollments,
    sample_review_queue,
    sample_admins_list,
    sample_request_bodies,
  } = fixtures.enrollments;

  assertMatchesUnion(
    guild_access_levels,
    ME_GUILD_ACCESS_UNION,
    "MeGuildAccess union must match Rust MeGuildAccess",
  );
  assertMatchesUnion(
    Object.keys(GUILD_ACCESS_RANK),
    ME_GUILD_ACCESS_UNION,
    "GUILD_ACCESS_RANK must cover every Rust MeGuildAccess variant",
  );
  assert.ok(
    GUILD_ACCESS_RANK.none < GUILD_ACCESS_RANK.dashboard &&
      GUILD_ACCESS_RANK.dashboard < GUILD_ACCESS_RANK.moderator &&
      GUILD_ACCESS_RANK.moderator < GUILD_ACCESS_RANK.settings &&
      GUILD_ACCESS_RANK.settings < GUILD_ACCESS_RANK.manage,
  );
  assertMatchesUnion(
    access_levels,
    ACCESS_LEVEL_UNION,
    "AccessLevel union must match Rust AccessLevel",
  );
  assertMatchesUnion(
    ACCESS_LEVELS.map(([level]) => level),
    ACCESS_LEVEL_UNION,
    "ACCESS_LEVELS must cover every Rust AccessLevel variant",
  );
  assertMatchesUnion(
    preview_profiles,
    PREVIEW_PROFILE_UNION,
    "PreviewProfile union must match Rust PreviewProfile",
  );

  assertMatchesUnion(
    enrollment_statuses,
    SERVER_ENROLLMENT_STATUS_UNION,
    "ServerEnrollmentStatus union must match Rust ServerEnrollmentStatus",
  );
  assertMatchesUnion(
    managed_server_statuses,
    MANAGED_SERVER_STATUS_UNION,
    "ManagedServerStatus union must match Rust ManagedServerStatus",
  );
  assertMatchesUnion(
    Object.keys(MANAGED_SERVER_STATUS),
    MANAGED_SERVER_STATUS_UNION,
    "MANAGED_SERVER_STATUS must cover every Rust ManagedServerStatus variant",
  );
  assertMatchesUnion(
    Object.keys(MANAGED_SERVER_STATUS_TONE),
    MANAGED_SERVER_STATUS_UNION,
    "MANAGED_SERVER_STATUS_TONE must cover every Rust ManagedServerStatus variant",
  );
  assertMatchesUnion(
    Object.keys(MANAGED_SERVER_STATUS_RANK),
    MANAGED_SERVER_STATUS_UNION,
    "MANAGED_SERVER_STATUS_RANK must cover every Rust ManagedServerStatus variant",
  );
  assertMatchesUnion(
    managed_guild_roles,
    MANAGED_GUILD_ROLE_UNION,
    "ManagedGuildRole union must match Rust ManagedGuildRole",
  );
  assertMatchesUnion(
    Object.keys(MANAGED_SERVER_ROLES),
    MANAGED_GUILD_ROLE_UNION,
    "MANAGED_SERVER_ROLES must cover every Rust ManagedGuildRole variant",
  );
  assertMatchesUnion(
    admin_reviews,
    ADMIN_REVIEW_UNION,
    "AdminReviewDecision union must match Rust AdminReview",
  );
  assertMatchesUnion(
    error_codes,
    SERVER_ADMIN_ERROR_CODE_UNION,
    "ServerAdminErrorCode union must match Rust ServerAdminError::code",
  );

  // Live Rust MeResponse and AccessRoles wire payloads.
  assert.equal(sample_me.user.id, "9007199254740993");
  assert.equal(sample_me.guilds[0]?.access, "manage");
  assert.equal(sample_me.enrollment_guilds[0]?.enrollment_status, "pending");
  assert.equal(sample_me.enrollment_statuses["123456789012345678"], "set_up");
  assert.equal(sample_me.preview?.profile, "moderator");
  assert.deepEqual(sample_access_roles.case_delete_roles, ["567890123456789012"]);
  assert.equal("case_delete_roles" in sample_access_roles_without_delete, false);
  assert.equal(sample_access_roles_save.roles[0]?.level, "settings");

  // Live Rust EnrollmentsResponse works directly with enrollment-model helpers.
  const ranked = rankedManagedServerPage(sample_enrollments, false, "actionable");
  assert.equal(ranked.hasMemberCounts, true);
  assert.equal(ranked.effectiveSort, "actionable");
  assert.deepEqual(
    ranked.entries.map((entry) => entry.guild.id),
    ["345678901234567890", "456789012345678901", "123456789012345678"],
  );
  const [approved, candidate, setup] = ranked.entries;
  assert.ok(approved && candidate && setup);
  assert.equal(approved.approved, true);
  assert.equal(approved.status, "bot_not_invited");
  assert.equal(approved.detail, "Enrollment approved");
  assert.equal(approved.canInstall, true);
  assert.equal(approved.canFinish, false);
  assert.equal(approved.role, "Administrator");
  assert.equal(candidate.status, "not_enrolled");
  assert.equal(candidate.canRequest, true);
  assert.equal(candidate.role, "Manage Server");
  assert.equal(candidate.memberCount, 250);
  assert.equal(setup.status, "set_up");
  assert.equal(setup.canRemove, true);
  assert.equal(setup.role, "Owner");
  assert.equal(setup.memberCount, 1420);

  for (const role of managed_guild_roles) {
    assert.ok(managedServerRoleLabel(role) !== null);
  }
  assert.equal(sample_review_queue.admin_requests[0]?.origin_guild_id, "123456789012345678");
  assert.equal(sample_admins_list.admins[0]?.user_id, "9007199254740993");
  assert.equal(sample_admins_list.admins[0]?.server_limit, 5);
  assert.equal(sample_admins_list.admins[0]?.guilds[0]?.status, "approved");

  // Request-body wire contracts preserve string snowflakes and exact field names.
  assert.equal(sample_access_roles_body.revision, "rev_access_01");
  assert.deepEqual(sample_access_roles_body.roles, [
    { role_id: "345678901234567890", level: "settings" },
  ]);
  assert.equal(sample_request_bodies.grant.user_id, "9007199254740993");
  assert.equal(sample_request_bodies.grant_revision.grant_id, "0123456789abcdef0123456789abcdef");
  assert.equal(sample_request_bodies.request_revision.request_id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
  assert.equal(sample_request_bodies.submission.grant_id, "0123456789abcdef0123456789abcdef");
  assert.equal(sample_request_bodies.remove.enrollment_id, "cccccccccccccccccccccccccccccccc");
  assert.equal(sample_request_bodies.remove.request_id, "dddddddddddddddddddddddddddddddd");
  assert.equal(sample_request_bodies.set_limit.server_limit, 5);
  assert.equal(sample_request_bodies.revoke_guild.request_id, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
  assert.equal(sample_logout.return_to, "/dashboard");
});

test("system ops, preview, and server names wire contracts match api-types.d.ts", () => {
  const {
    sample_changed,
    sample_install_url,
    sample_system_admins,
    sample_system_admin_bodies,
    sample_system_log_destinations,
    sample_system_log_bodies,
    sample_preview_launch_body,
    sample_preview_launch,
    sample_preview_exit,
    sample_legal,
    sample_directory_overview,
  } = fixtures.system_ops;
  const { channel_kinds, media_preset_channel_kinds, sample_names, sample_empty_names } =
    fixtures.server_names;

  assertMatchesUnion(
    channel_kinds,
    SERVER_CHANNEL_KIND_UNION,
    "ServerChannelKind union must match Rust SERVER_CHANNEL_KINDS",
  );
  assertMatchesUnion(
    media_preset_channel_kinds,
    MEDIA_PRESET_CHANNEL_KIND_UNION,
    "MediaPresetChannelKind union must match Rust MEDIA_PRESET_CHANNEL_KINDS",
  );

  assert.equal(sample_changed.changed, true);
  const installUrl = new URL(sample_install_url.install_url);
  assert.equal(installUrl.protocol, "https:");
  assert.equal(installUrl.hostname, "discord.com");
  assert.equal(installUrl.pathname, "/oauth2/authorize");
  assert.equal(installUrl.searchParams.get("guild_id"), "123456789012345678");
  assert.equal(installUrl.searchParams.get("disable_guild_select"), "true");
  assert.equal(sample_system_admins.admins[0]?.user_id, "9007199254740993");
  assert.equal(sample_system_admin_bodies.grant.user_id, "9007199254740993");
  assert.equal(sample_system_admin_bodies.revoke.grant_id, "0123456789abcdef0123456789abcdef");

  assert.equal(sample_system_log_destinations.destinations.length, 2);
  assert.equal(sample_system_log_destinations.destinations[0]?.guild_id, "9007199254740993");
  assert.equal(
    sample_system_log_destinations.destinations[0]?.enrollment?.joined_at_ns,
    "1740000000000000000",
  );
  assert.equal(sample_system_log_destinations.destinations[1]?.enrollment, null);
  assert.equal(sample_system_log_bodies.set.channel_id, "345678901234567890");
  assert.equal(sample_system_log_bodies.clear.channel_id, null);

  assert.equal(sample_preview_launch_body.guild_id, "123456789012345678");
  assert.equal(sample_preview_launch_body.profile, "moderator");
  assert.equal(sample_preview_launch.profile, "moderator");
  assert.equal(sample_preview_launch.expires_in, 3600);
  assert.equal(sample_preview_exit.ok, true);
  assert.equal(sample_legal.operator_name, "Example Ops");
  assert.equal(sample_legal.deletion_instructions, null);
  assert.deepEqual(sample_legal.subprocessors, ["Discord", "Bunny.net"]);
  assert.equal(sample_directory_overview.servers.length, 2);
  assert.equal(sample_directory_overview.servers[0]?.guild_id, "9007199254740993");
  assert.equal(sample_directory_overview.servers[0]?.joined_at_ns, "1740000000000000000");
  assert.equal(sample_directory_overview.servers[1]?.active, false);
  assert.equal(sample_directory_overview.servers[1]?.name, null);

  assert.equal(sample_names.roles[0]?.id, "345678901234567890");
  assert.equal(sample_names.channels[0]?.kind, "text");
  assert.deepEqual(sample_names.onboarding_trap?.roles_with_member_grants, ["890123456789012345"]);
  assert.deepEqual(sample_names.media_preset_channel_kinds, media_preset_channel_kinds);
  assert.equal("onboarding_trap" in sample_empty_names, false);
  assert.equal("observed_at_ms" in sample_empty_names, false);

  // Template variable catalog covers every Rust core + activity log event with known variable names.
  const allLogEvents = [...fixtures.config.event_types, ...fixtures.config.activity_log_events];
  assert.deepEqual(
    Object.keys(TEMPLATE_EVENT_VARIABLES).sort(),
    [...allLogEvents].sort(),
    "TEMPLATE_EVENT_VARIABLES must cover every Rust EVENT_TYPES and ACTIVITY_LOG_EVENTS entry",
  );
  const knownVarNames = new Set(TEMPLATE_VARIABLES.map((v) => v.name));
  for (const [event, names] of Object.entries(TEMPLATE_EVENT_VARIABLES)) {
    for (const name of names.split(" ").filter(Boolean)) {
      assert.ok(knownVarNames.has(name), `TEMPLATE_EVENT_VARIABLES.${event} references unknown variable ${name}`);
    }
  }
  for (const [event, gaps] of Object.entries(TEMPLATE_VARIABLE_GAPS)) {
    assert.ok(allLogEvents.includes(/** @type {typeof allLogEvents[number]} */ (event)), `unknown event ${event} in TEMPLATE_VARIABLE_GAPS`);
    const supplied = new Set(templateEventVariables(event).map((v) => v.name));
    for (const gapVar of Object.keys(gaps ?? {})) {
      assert.ok(supplied.has(gapVar), `TEMPLATE_VARIABLE_GAPS.${event} references unsupplied variable ${gapVar}`);
    }
  }
});

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const TSCONFIG_DIR = path.join(REPO_ROOT, "tools", "eslint");
const REQUIRED_STRICT_TS_OPTIONS = /** @type {const} */ ([
  "allowJs",
  "checkJs",
  "noEmit",
  "strict",
  "noUncheckedIndexedAccess",
  "noFallthroughCasesInSwitch",
]);
const STRICT_FAMILY_TS_OPTIONS = /** @type {const} */ ([
  "alwaysStrict",
  "strictNullChecks",
  "strictBindCallApply",
  "strictFunctionTypes",
  "strictPropertyInitialization",
  "noImplicitAny",
  "noImplicitThis",
  "useUnknownInCatchVariables",
]);
const ALLOWED_UNCHECKED_FRONTEND_JS = /** @type {const} */ ([]);
const TS_SUPPRESSION_RE = /@ts-(?:ignore|nocheck|expect-error)\b/i;
const TS_HARD_SUPPRESSION_RE = /@ts-(?:ignore|nocheck)\b/i;

/**
 * Recursively list repository-relative POSIX paths matching `filter`.
 * @param {string} absDir
 * @param {(relPath: string) => boolean} filter
 * @param {string} [rootDir]
 * @returns {string[]}
 */
function walkRepoFiles(absDir, filter, rootDir = REPO_ROOT) {
  /** @type {string[]} */
  const out = [];
  for (const entry of fs.readdirSync(absDir, { withFileTypes: true })) {
    if (entry.name === "node_modules" || entry.name === ".git" || entry.name === "target") {
      continue;
    }
    const absPath = path.join(absDir, entry.name);
    if (entry.isDirectory()) {
      out.push(...walkRepoFiles(absPath, filter, rootDir));
    } else if (entry.isFile()) {
      const relPath = path.relative(rootDir, absPath).split(path.sep).join("/");
      if (filter(relPath)) out.push(relPath);
    }
  }
  return out.sort();
}

/**
 * Convert a tsconfig glob pattern (relative to repo root) to a RegExp.
 * @param {string} pattern
 * @returns {RegExp}
 */
function tsconfigGlobToRegExp(pattern) {
  let re = "^";
  for (let i = 0; i < pattern.length; i++) {
    const ch = pattern[i] ?? "";
    if (ch === "*" && pattern[i + 1] === "*") {
      if (pattern[i + 2] === "/") {
        re += "(?:.*/)?";
        i += 2;
      } else {
        re += ".*";
        i += 1;
      }
    } else if (ch === "*") {
      re += "[^/]*";
    } else if (ch === "?") {
      re += "[^/]";
    } else {
      re += ch.replace(/[.+^${}()|[\]\\]/g, "\\$&");
    }
  }
  re += "$";
  return new RegExp(re);
}

/**
 * Normalize a `tsconfig.json` relative entry to a repo-relative POSIX path.
 * @param {string} entry
 * @returns {string}
 */
function normalizeTsconfigPath(entry) {
  return path.relative(REPO_ROOT, path.resolve(TSCONFIG_DIR, entry)).split(path.sep).join("/");
}

/**
 * Check whether a normalized tsconfig path (file, directory, or glob) matches `rel`.
 * Consistent with TypeScript semantics, non-glob paths match exact files or any
 * descendant beneath that directory.
 * @param {string} rel
 * @param {string} normalizedPattern
 * @returns {boolean}
 */
function matchesTsconfigPattern(rel, normalizedPattern) {
  if (/[*?[]/.test(normalizedPattern)) {
    return tsconfigGlobToRegExp(normalizedPattern).test(rel);
  }
  return rel === normalizedPattern || rel.startsWith(`${normalizedPattern}/`);
}

/**
 * @typedef {{
 *   compilerOptions?: Record<string, unknown>,
 *   include?: readonly string[],
 *   exclude?: readonly string[],
 * }} TsConfigShape
 */

/**
 * Check a `compilerOptions` object for weakened strict-mode settings.
 * @param {Record<string, unknown>} compilerOptions
 * @param {{ requireAllBaseOptions: boolean }} mode
 * @returns {string[]}
 */
function findWeakCompilerOptions(compilerOptions, { requireAllBaseOptions }) {
  /** @type {string[]} */
  const weak = [];
  for (const key of REQUIRED_STRICT_TS_OPTIONS) {
    if (requireAllBaseOptions) {
      if (compilerOptions[key] !== true) {
        weak.push(`${key}=${String(compilerOptions[key])}`);
      }
    } else if (key in compilerOptions && compilerOptions[key] !== true) {
      weak.push(`${key}=${String(compilerOptions[key])}`);
    }
  }
  for (const key of STRICT_FAMILY_TS_OPTIONS) {
    if (key in compilerOptions && compilerOptions[key] !== true) {
      weak.push(`${key}=${String(compilerOptions[key])}`);
    }
  }
  return weak;
}

/**
 * Audit that every `frontend/**\/*.js` file (except `allowedUnchecked`) is
 * covered by strict `tools/eslint/tsconfig.json` checking with no stale entries
 * or zero-match globs.
 * @param {{
 *   frontendJsFiles: readonly string[],
 *   tsconfig: TsConfigShape,
 *   existingRepoFiles: ReadonlySet<string>,
 *   allowedUnchecked: readonly string[],
 * }} params
 */
function auditFrontendTypeScriptCoverage({
  frontendJsFiles,
  tsconfig,
  existingRepoFiles,
  allowedUnchecked,
}) {
  const weakCompilerOptions = findWeakCompilerOptions(tsconfig.compilerOptions ?? {}, {
    requireAllBaseOptions: true,
  });

  const includeEntries = Array.isArray(tsconfig.include) ? tsconfig.include : [];
  const excludeEntries = Array.isArray(tsconfig.exclude) ? tsconfig.exclude : [];
  const normalizedIncludes = includeEntries.map(normalizeTsconfigPath);
  const normalizedExcludes = excludeEntries.map(normalizeTsconfigPath);

  const existingList = Array.from(existingRepoFiles);
  /** @type {string[]} */
  const staleIncludes = [];
  for (const rel of normalizedIncludes) {
    if (/[*?[]/.test(rel)) {
      const re = tsconfigGlobToRegExp(rel);
      if (!existingList.some((file) => re.test(file))) {
        staleIncludes.push(rel);
      }
    } else if (
      !existingRepoFiles.has(rel) &&
      !existingList.some((file) => file.startsWith(`${rel}/`))
    ) {
      staleIncludes.push(rel);
    }
  }

  /** @param {string} rel */
  const isCovered = (rel) => {
    const included = normalizedIncludes.some((pat) => matchesTsconfigPattern(rel, pat));
    if (!included) return false;
    const excluded = normalizedExcludes.some((pat) => matchesTsconfigPattern(rel, pat));
    return !excluded;
  };

  const allowedSet = new Set(allowedUnchecked);
  const frontendSet = new Set(frontendJsFiles);
  const missingFromTsconfig = frontendJsFiles.filter(
    (rel) => !isCovered(rel) && !allowedSet.has(rel),
  );
  const staleAllowedUnchecked = allowedUnchecked.filter(
    (rel) => !frontendSet.has(rel) || isCovered(rel),
  );

  return {
    weakCompilerOptions,
    staleIncludes,
    missingFromTsconfig,
    staleAllowedUnchecked,
  };
}

/**
 * Audit `tools/eslint/tsconfig.node.json` together with its inherited base
 * `tsconfig.json` (including inherited `exclude` entries and strict-family overrides).
 * @param {{
 *   tsconfig: TsConfigShape,
 *   tsconfigNode: TsConfigShape & { extends?: string },
 *   existingRepoFiles: ReadonlySet<string>,
 *   requiredNodeFiles: readonly string[],
 * }} params
 */
function auditNodeTsConfig({
  tsconfig,
  tsconfigNode,
  existingRepoFiles,
  requiredNodeFiles,
}) {
  const weakCompilerOptions = findWeakCompilerOptions(tsconfigNode.compilerOptions ?? {}, {
    requireAllBaseOptions: false,
  });
  const normalizedIncludes = (Array.isArray(tsconfigNode.include) ? tsconfigNode.include : []).map(
    normalizeTsconfigPath,
  );
  // TypeScript inherits `exclude` from the base config whenever the child omits `exclude`.
  const effectiveExcludeRaw = Array.isArray(tsconfigNode.exclude)
    ? tsconfigNode.exclude
    : Array.isArray(tsconfig.exclude)
      ? tsconfig.exclude
      : [];
  const normalizedExcludes = effectiveExcludeRaw.map(normalizeTsconfigPath);
  const existingList = Array.from(existingRepoFiles);
  /** @type {string[]} */
  const staleIncludes = [];
  for (const rel of normalizedIncludes) {
    if (/[*?[]/.test(rel)) {
      const re = tsconfigGlobToRegExp(rel);
      if (!existingList.some((file) => re.test(file))) {
        staleIncludes.push(rel);
      }
    } else if (
      !existingRepoFiles.has(rel) &&
      !existingList.some((file) => file.startsWith(`${rel}/`))
    ) {
      staleIncludes.push(rel);
    }
  }

  const missingRequiredFiles = requiredNodeFiles.filter(
    (rel) => !normalizedIncludes.some((pat) => matchesTsconfigPattern(rel, pat)),
  );
  const excludedRequiredFiles = requiredNodeFiles.filter((rel) =>
    normalizedExcludes.some((pat) => matchesTsconfigPattern(rel, pat)),
  );

  return {
    extendsValid: tsconfigNode.extends === "./tsconfig.json",
    weakCompilerOptions,
    staleIncludes,
    missingRequiredFiles,
    excludedRequiredFiles,
  };
}

/**
 * Scan JS/TS source comments for TypeScript suppression directives
 * (ts-ignore, ts-nocheck, or ts-expect-error) while ignoring string literals,
 * template text, and regex literals.
 * @param {string} source
 * @param {{ pattern?: RegExp }} [options]
 * @returns {Array<{ line: number, directive: string }>}
 */
function findTsSuppressionDirectives(source, { pattern = TS_SUPPRESSION_RE } = {}) {
  /** @type {Array<{ line: number, directive: string }>} */
  const hits = [];
  /** @type {number[]} */
  const templateBraceStack = [];
  let line = 1;
  let braceDepth = 0;
  /** @type {"expr" | "value"} */
  let slashMode = "expr";

  /**
   * @param {string} commentText
   * @param {number} startLine
   */
  const recordComment = (commentText, startLine) => {
    const commentLines = commentText.split("\n");
    for (let idx = 0; idx < commentLines.length; idx++) {
      const m = pattern.exec(commentLines[idx] ?? "");
      if (m) {
        hits.push({ line: startLine + idx, directive: m[0] });
      }
    }
  };

  const n = source.length;
  for (let i = 0; i < n; i++) {
    const ch = source[i] ?? "";
    const next = source[i + 1] ?? "";
    if (ch === "\n") {
      line++;
      continue;
    }
    if (/\s/.test(ch)) continue;

    // Line comment
    if (ch === "/" && next === "/") {
      const start = i + 2;
      const nl = source.indexOf("\n", start);
      const end = nl === -1 ? n : nl;
      recordComment(source.slice(start, end), line);
      i = end - 1;
      continue;
    }

    // Block comment
    if (ch === "/" && next === "*") {
      const startLine = line;
      const start = i + 2;
      const close = source.indexOf("*/", start);
      const end = close === -1 ? n : close;
      const text = source.slice(start, end);
      recordComment(text, startLine);
      for (let k = 0; k < text.length; k++) {
        if (text[k] === "\n") line++;
      }
      i = close === -1 ? n - 1 : close + 1;
      continue;
    }

    // Quoted string literal
    if (ch === "'" || ch === '"') {
      const quote = ch;
      i++;
      while (i < n) {
        const sc = source[i] ?? "";
        if (sc === "\\") {
          if (source[i + 1] === "\n") line++;
          i += 2;
          continue;
        }
        if (sc === "\n") line++;
        if (sc === quote) break;
        i++;
      }
      slashMode = "value";
      continue;
    }

    // Template literal (or resuming one after closing `${...}`)
    if (ch === "`") {
      i++;
      while (i < n) {
        const tc = source[i] ?? "";
        if (tc === "\\") {
          if (source[i + 1] === "\n") line++;
          i += 2;
          continue;
        }
        if (tc === "\n") line++;
        if (tc === "`") {
          slashMode = "value";
          break;
        }
        if (tc === "$" && source[i + 1] === "{") {
          braceDepth++;
          templateBraceStack.push(braceDepth);
          slashMode = "expr";
          i++;
          break;
        }
        i++;
      }
      continue;
    }

    // Regex literal when `/` appears in expression position
    if (ch === "/" && slashMode === "expr") {
      let inClass = false;
      i++;
      while (i < n) {
        const rc = source[i] ?? "";
        if (rc === "\\") {
          i += 2;
          continue;
        }
        if (rc === "[") inClass = true;
        else if (rc === "]") inClass = false;
        else if (rc === "/" && !inClass) break;
        else if (rc === "\n") {
          line++;
          break;
        }
        i++;
      }
      slashMode = "value";
      continue;
    }

    if (ch === "{") {
      braceDepth++;
      slashMode = "expr";
      continue;
    }

    if (ch === "}") {
      const topTemplateDepth = templateBraceStack[templateBraceStack.length - 1];
      if (topTemplateDepth !== undefined && braceDepth === topTemplateDepth) {
        templateBraceStack.pop();
        braceDepth--;
        // Resume template literal scanning right after `}`
        i++;
        while (i < n) {
          const tc = source[i] ?? "";
          if (tc === "\\") {
            if (source[i + 1] === "\n") line++;
            i += 2;
            continue;
          }
          if (tc === "\n") line++;
          if (tc === "`") {
            slashMode = "value";
            break;
          }
          if (tc === "$" && source[i + 1] === "{") {
            braceDepth++;
            templateBraceStack.push(braceDepth);
            slashMode = "expr";
            i++;
            break;
          }
          i++;
        }
        continue;
      }
      if (braceDepth > 0) braceDepth--;
      slashMode = "expr";
      continue;
    }

    if (/[A-Za-z_$0-9]/.test(ch)) {
      const start = i;
      while (i + 1 < n && /[A-Za-z_$0-9]/.test(source[i + 1] ?? "")) i++;
      const word = source.slice(start, i + 1);
      slashMode = /^(?:return|case|throw|in|instanceof|typeof|void|delete|new|of|yield|await|else|do)$/.test(word)
        ? "expr"
        : "value";
      continue;
    }

    if ((ch === "+" && next === "+") || (ch === "-" && next === "-")) {
      i++;
      continue;
    }

    if (ch === ")" || ch === "]") {
      slashMode = "value";
    } else {
      slashMode = "expr";
    }
  }
  return hits;
}

test("frontend TypeScript coverage and suppression ratchets", () => {
  const frontendJsFiles = walkRepoFiles(
    path.join(REPO_ROOT, "frontend"),
    (rel) => /\.[cm]?js$/.test(rel),
  );
  const frontendTypedFiles = walkRepoFiles(
    path.join(REPO_ROOT, "frontend"),
    (rel) => /\.(?:[cm]?[jt]s|[jt]sx)$/.test(rel),
  );
  const tsconfig = /** @type {TsConfigShape} */ (
    JSON.parse(fs.readFileSync(path.join(TSCONFIG_DIR, "tsconfig.json"), "utf8"))
  );
  const tsconfigNode = /** @type {TsConfigShape & { extends?: string }} */ (
    JSON.parse(fs.readFileSync(path.join(TSCONFIG_DIR, "tsconfig.node.json"), "utf8"))
  );

  const allIncludePaths = [
    ...(tsconfig.include ?? []),
    ...(tsconfigNode.include ?? []),
  ].map(normalizeTsconfigPath);
  const existingRepoFiles = new Set([
    ...frontendTypedFiles,
    ...allIncludePaths.filter((rel) => !/[*?[]/.test(rel) && fs.existsSync(path.join(REPO_ROOT, rel))),
  ]);

  const audit = auditFrontendTypeScriptCoverage({
    frontendJsFiles,
    tsconfig,
    existingRepoFiles,
    allowedUnchecked: ALLOWED_UNCHECKED_FRONTEND_JS,
  });

  assert.deepEqual(
    audit.weakCompilerOptions,
    [],
    "tools/eslint/tsconfig.json must keep strict checkJs compiler options enabled",
  );
  assert.deepEqual(
    audit.staleIncludes,
    [],
    "tools/eslint/tsconfig.json include entries and globs must all match existing files",
  );
  assert.deepEqual(
    audit.missingFromTsconfig,
    [],
    "every extracted frontend/**/*.js module must be listed in tools/eslint/tsconfig.json",
  );
  assert.deepEqual(
    audit.staleAllowedUnchecked,
    [],
    "remove files from ALLOWED_UNCHECKED_FRONTEND_JS once they are covered by tsconfig.json",
  );

  const nodeAudit = auditNodeTsConfig({
    tsconfig,
    tsconfigNode,
    existingRepoFiles,
    requiredNodeFiles: [
      "scripts/frontend-api-contract-test.mjs",
      "tools/webui/build.mjs",
    ],
  });
  assert.equal(nodeAudit.extendsValid, true, "tools/eslint/tsconfig.node.json must extend ./tsconfig.json");
  assert.deepEqual(
    nodeAudit.weakCompilerOptions,
    [],
    "tools/eslint/tsconfig.node.json must not disable strict compiler options",
  );
  assert.deepEqual(
    nodeAudit.staleIncludes,
    [],
    "tools/eslint/tsconfig.node.json include entries must all match existing files",
  );
  assert.deepEqual(
    nodeAudit.missingRequiredFiles,
    [],
    "tools/eslint/tsconfig.node.json must check required contract and build scripts",
  );
  assert.deepEqual(
    nodeAudit.excludedRequiredFiles,
    [],
    "tools/eslint/tsconfig.node.json (including inherited base excludes) must not exclude required scripts",
  );

  // Enforce zero ts-ignore/ts-nocheck/ts-expect-error in frontend sources and webui build/shim files.
  const zeroSuppressionFiles = Array.from(
    new Set([
      ...frontendTypedFiles,
      "tools/webui/mantine.js",
      "tools/webui/build.mjs",
    ]),
  ).sort();
  /** @type {string[]} */
  const suppressionHits = [];
  for (const rel of zeroSuppressionFiles) {
    const source = fs.readFileSync(path.join(REPO_ROOT, rel), "utf8");
    for (const hit of findTsSuppressionDirectives(source)) {
      suppressionHits.push(`${rel}:${hit.line}: ${hit.directive}`);
    }
  }
  // Contract test itself uses intentional ts-expect-error negative type canaries,
  // but must never use ts-ignore or ts-nocheck.
  const contractTestSource = fs.readFileSync(
    path.join(REPO_ROOT, "scripts/frontend-api-contract-test.mjs"),
    "utf8",
  );
  for (const hit of findTsSuppressionDirectives(contractTestSource, {
    pattern: TS_HARD_SUPPRESSION_RE,
  })) {
    suppressionHits.push(`scripts/frontend-api-contract-test.mjs:${hit.line}: ${hit.directive}`);
  }
  assert.deepEqual(
    suppressionHits,
    [],
    "checked TypeScript/JavaScript sources must not use ts-ignore, ts-nocheck, or unexpected ts-expect-error directives",
  );
});

test("frontend TypeScript ratchet negative canaries reject regressions", () => {
  const baseTsconfig = {
    compilerOptions: {
      allowJs: true,
      checkJs: true,
      noEmit: true,
      strict: true,
      noUncheckedIndexedAccess: true,
      noFallthroughCasesInSwitch: true,
    },
    include: [
      "../../frontend/**/*.d.ts",
      "../../frontend/state.js",
    ],
  };

  // 1. New frontend JS module omitted from tsconfig.json is caught.
  const unregistered = auditFrontendTypeScriptCoverage({
    frontendJsFiles: ["frontend/app.js", "frontend/state.js", "frontend/new-helper.js"],
    tsconfig: baseTsconfig,
    existingRepoFiles: new Set([
      "frontend/api-types.d.ts",
      "frontend/app.js",
      "frontend/state.js",
      "frontend/new-helper.js",
    ]),
    allowedUnchecked: ["frontend/app.js"],
  });
  assert.deepEqual(unregistered.missingFromTsconfig, ["frontend/new-helper.js"]);

  // 2. Stale explicit include entry AND zero-match include glob are caught.
  const stale = auditFrontendTypeScriptCoverage({
    frontendJsFiles: ["frontend/app.js", "frontend/state.js"],
    tsconfig: {
      ...baseTsconfig,
      include: [
        ...baseTsconfig.include,
        "../../frontend/deleted.js",
        "../../frontend/**/*.tsx",
      ],
    },
    existingRepoFiles: new Set(["frontend/api-types.d.ts", "frontend/app.js", "frontend/state.js"]),
    allowedUnchecked: ["frontend/app.js"],
  });
  assert.deepEqual(stale.staleIncludes, ["frontend/deleted.js", "frontend/**/*.tsx"]);

  // 3. Weakening a required compiler option OR overriding a strict-family flag is caught.
  const weakened = auditFrontendTypeScriptCoverage({
    frontendJsFiles: ["frontend/app.js", "frontend/state.js"],
    tsconfig: {
      ...baseTsconfig,
      compilerOptions: {
        ...baseTsconfig.compilerOptions,
        strict: true,
        checkJs: false,
        strictNullChecks: false,
        noImplicitAny: false,
      },
    },
    existingRepoFiles: new Set(["frontend/api-types.d.ts", "frontend/app.js", "frontend/state.js"]),
    allowedUnchecked: ["frontend/app.js"],
  });
  assert.deepEqual(weakened.weakCompilerOptions, [
    "checkJs=false",
    "strictNullChecks=false",
    "noImplicitAny=false",
  ]);

  // 4. Tightening reminder fires once frontend/app.js is added to tsconfig.json.
  const tightened = auditFrontendTypeScriptCoverage({
    frontendJsFiles: ["frontend/app.js", "frontend/state.js"],
    tsconfig: { ...baseTsconfig, include: [...baseTsconfig.include, "../../frontend/app.js"] },
    existingRepoFiles: new Set(["frontend/api-types.d.ts", "frontend/app.js", "frontend/state.js"]),
    allowedUnchecked: ["frontend/app.js"],
  });
  assert.deepEqual(tightened.staleAllowedUnchecked, ["frontend/app.js"]);

  // 5. Explicitly excluding a file OR its parent directory catches the coverage gap.
  const excludedFile = auditFrontendTypeScriptCoverage({
    frontendJsFiles: ["frontend/app.js", "frontend/state.js"],
    tsconfig: { ...baseTsconfig, exclude: ["../../frontend/state.js"] },
    existingRepoFiles: new Set(["frontend/api-types.d.ts", "frontend/app.js", "frontend/state.js"]),
    allowedUnchecked: ["frontend/app.js"],
  });
  assert.deepEqual(excludedFile.missingFromTsconfig, ["frontend/state.js"]);

  const excludedDir = auditFrontendTypeScriptCoverage({
    frontendJsFiles: ["frontend/app.js", "frontend/state.js"],
    tsconfig: { ...baseTsconfig, exclude: ["../../frontend"] },
    existingRepoFiles: new Set(["frontend/api-types.d.ts", "frontend/app.js", "frontend/state.js"]),
    allowedUnchecked: ["frontend/app.js"],
  });
  assert.deepEqual(excludedDir.missingFromTsconfig, ["frontend/state.js"]);

  // 6. Base tsconfig.json exclude inherited by tsconfig.node.json is caught.
  const inheritedNodeExclude = auditNodeTsConfig({
    tsconfig: { ...baseTsconfig, exclude: ["../../scripts"] },
    tsconfigNode: {
      extends: "./tsconfig.json",
      compilerOptions: { strictFunctionTypes: false },
      include: ["../webui/build.mjs", "../../scripts/frontend-api-contract-test.mjs"],
    },
    existingRepoFiles: new Set([
      "tools/webui/build.mjs",
      "scripts/frontend-api-contract-test.mjs",
    ]),
    requiredNodeFiles: [
      "scripts/frontend-api-contract-test.mjs",
      "tools/webui/build.mjs",
    ],
  });
  assert.deepEqual(inheritedNodeExclude.excludedRequiredFiles, [
    "scripts/frontend-api-contract-test.mjs",
  ]);
  assert.deepEqual(inheritedNodeExclude.weakCompilerOptions, ["strictFunctionTypes=false"]);

  // 7. Comment suppression scanner catches real directives and ignores strings/regexes.
  const sample = [
    'const s = "// @ts-ignore";',
    "const r = /\\/\\/ @ts-nocheck/;",
    "const tpl = `/* @ts-expect-error */ ${/* @ts-ignore */ 1}`;",
    "const div = a++ / b; // @ts-expect-error real suppression",
    "/* multi-line",
    " * @ts-nocheck",
    " */",
  ].join("\n");
  assert.deepEqual(findTsSuppressionDirectives(sample), [
    { line: 3, directive: "@ts-ignore" },
    { line: 4, directive: "@ts-expect-error" },
    { line: 6, directive: "@ts-nocheck" },
  ]);
});
