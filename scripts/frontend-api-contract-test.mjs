import assert from "node:assert/strict";
import test from "node:test";
import contractFixtures from "../crates/api/src/web/api_contract_fixtures.json" with { type: "json" };
import { botActionPhase, saveFailureState } from "../frontend/api-client.js";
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
  DELETION_ATTENTION,
  DELETION_COUNTS,
  DELETION_METHODS,
  DELETION_STATES,
  deletionResultText,
} from "../frontend/deletions-model.js";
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
 *   : T extends readonly (infer U)[]
 *     ? readonly WidenStrings<U>[]
 *     : T extends object
 *       ? { readonly [K in keyof T]: WidenStrings<T[K]> }
 *       : T} WidenStrings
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
// `Record<Union, true>`, or `UsageDatabaseRecord` ever become vacuous, `tsc --noEmit`
// fails with TS2578 ("Unused '@ts-expect-error' directive").
/**
 * @typedef {{
 *   readonly deletions: typeof contractFixtures.deletions,
 *   readonly bot_actions: typeof contractFixtures.bot_actions,
 *   readonly save_errors: typeof contractFixtures.save_errors,
 *   readonly resources: typeof contractFixtures.resources,
 *   readonly list_controls: typeof contractFixtures.list_controls,
 *   readonly cases: typeof contractFixtures.cases,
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
 * literal typed `Record<UnionType, true>`, `tsc --noEmit` proves that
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
    sample_sources,
    sample_summary,
    sample_redacted_summary,
    sample_case,
    sample_redacted_case,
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
  assert.ok(guildFacts.known.some(([k, v]) => k === "Snapshot table" && v.startsWith("40.00 MB")));
  assert.ok(guildFacts.unknown.includes("Bot growth guard"));

  const coreLimits = usageLimits(sample_unavailable_core);
  assert.equal(usageTitle(sample_unavailable_core), "Core database");
  const coreFacts = usageFacts(
    sample_unavailable_core,
    USAGE_HEALTH[sample_unavailable_core.status],
    coreLimits,
    now_ms,
  );
  assert.ok(coreFacts.known.some(([k, v]) => k === "Probe status" && v === "timeout"));
  assert.ok(coreFacts.unknown.includes("Breakdown"));
});

test("platform analytics wire contract matches frontend platform-model helpers and api-types.d.ts", () => {
  const { ranges, directory_coverages, sample_analytics } = fixtures.platform_analytics;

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
});
