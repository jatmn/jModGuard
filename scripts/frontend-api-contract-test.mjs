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
  commandDoesRows,
  commandFormError,
  commandSummaryText,
  planStepFor,
  planStepPhrase,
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
  spamThresholds,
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
import { DISCOVERY_REASONS, discoveryFailureLines, discoveryRecheckMs } from "../frontend/workspace-model.js";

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

/** @typedef {import("../frontend/api-types.d.ts").ApiContractFixtures} ApiContractFixtures */
/** @typedef {import("../frontend/api-types.d.ts").DatabaseUsageDetails} DatabaseUsageDetails */

/** @type {WidenStrings<ApiContractFixtures>} */
const structuralCheck = contractFixtures;

/** @type {RequireAllTrue<AssertNoExtraKeys<ApiContractFixtures, typeof contractFixtures>>} */
const noExtraKeysCheck = true;
void noExtraKeysCheck;

/** @type {ApiContractFixtures} */
const fixtures = /** @type {ApiContractFixtures} */ (/** @type {unknown} */ (structuralCheck));

/**
 * @param {string} label
 * @param {readonly unknown[]} actual
 * @param {readonly unknown[]} expected
 */
function assertSameMembers(label, actual, expected) {
  assert.deepEqual([...actual].sort(), [...expected].sort(), `${label} must list exactly the same members`);
}

/**
 * Prove that `values` and the keys of `members` are the same set, twice:
 * `bun check --noEmit` requires `members` to declare exactly the union `U` that
 * `frontend/api-types.d.ts` gives the wire list (no missing, optional or extra key,
 * and no list widened to `string`), and the runtime check compares the live Rust
 * values with those keys. `members` is a frontend model table where one is keyed by
 * the union, otherwise a literal.
 *
 * @template {string} U
 * @template {Record<U, unknown>} T
 * @param {string} label
 * @param {readonly U[]} values
 * @param {string extends U ? never : T & Record<Exclude<keyof T, U>, never>} members
 */
function assertUnion(label, values, members) {
  assertSameMembers(label, values, Object.keys(members));
}

// Compile-time negative canaries: if `AssertNoExtraKeys`, `WidenStrings`, `assertUnion`,
// or `UsageDatabaseRecord` ever become vacuous, `bun check --noEmit` fails with TS2578
// ("Unused '@ts-expect-error' directive").
/**
 * @typedef {typeof contractFixtures & { readonly unexpected_top_level_key: number }} ExtraTopLevelFixture
 * @typedef {Omit<DatabaseUsageDetails, "categories"> & {
 *   readonly categories: DatabaseUsageDetails["categories"] & { readonly unexpected_category_bytes: number },
 * }} NestedExtraUsageDetails
 * @typedef {readonly [
 *   { readonly kind: "ban", readonly user_id: string, readonly reason: string, readonly delete_message_days: number, readonly unexpected_field: boolean }
 * ]} ExtraUnionArrayPayload
 */
/** @type {RequireAllTrue<AssertNoExtraKeys<ApiContractFixtures, ExtraTopLevelFixture>>} */
// @ts-expect-error AssertNoExtraKeys must reject an undeclared top-level key
const canaryExtraTopLevel = true;
/** @type {RequireAllTrue<AssertNoExtraKeys<DatabaseUsageDetails, NestedExtraUsageDetails>>} */
// @ts-expect-error AssertNoExtraKeys must recursively reject an undeclared deeply nested key
const canaryExtraNested = true;
/** @type {RequireAllTrue<AssertNoExtraKeys<readonly import("../frontend/api-types.d.ts").BotActionPayload[], ExtraUnionArrayPayload>>} */
// @ts-expect-error AssertNoExtraKeys must reject an undeclared key inside a union-array element
const canaryExtraUnionElement = true;
/** @type {WidenStrings<import("../frontend/api-types.d.ts").CaseSummary>} */
// @ts-expect-error WidenStrings must reject missing required fields
const canaryMissingField = { action: "ban" };
/** @type {import("../frontend/usage-model.js").UsageDatabaseRecord} */
// @ts-expect-error UsageDatabaseRecord must reject unsupported DatabaseUsageKind values
const canaryInvalidDbKind = { kind: "unsupported_db_kind" };
const canaryUnions = () => {
  const { sort_directions } = fixtures.list_controls;
  // @ts-expect-error assertUnion must reject an omitted SortDirection variant
  assertUnion("missing", sort_directions, { asc: true });
  // @ts-expect-error assertUnion must reject an unknown SortDirection variant
  assertUnion("extra", sort_directions, { asc: true, desc: true, fabricated: true });
  // @ts-expect-error assertUnion must reject a model table keyed by another union
  assertUnion("wrong model", fixtures.cases.outcomes, CASE_ACTIONS);
  // @ts-expect-error assertUnion must reject a wire list widened to plain strings
  assertUnion("widened", Object.keys(CASE_ACTIONS), CASE_ACTIONS);
};
void [
  canaryExtraTopLevel,
  canaryExtraNested,
  canaryExtraUnionElement,
  canaryMissingField,
  canaryInvalidDbKind,
  canaryUnions,
];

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

test("deletions wire contract matches frontend deletions-model and api-types.d.ts", () => {
  const { deletions } = fixtures;
  assertUnion("DeletionOrigin", deletions.origins, { guild: true, operator: true });
  assertUnion("DELETION_STATES", deletions.states, DELETION_STATES);
  assertUnion("VerificationMethod", deletions.verification_methods, {
    discord_dm: true,
    server_message: true,
    signed_in_ticket: true,
    other_channel: true,
  });
  assertSameMembers("DELETION_METHODS", DELETION_METHODS.map(([key]) => key), deletions.verification_methods);
  assertSameMembers(
    "DELETION_COUNTS + retained_active_bans and Rust ErasureCounts",
    [...DELETION_COUNTS.map(([key]) => key), "retained_active_bans"],
    Object.keys(deletions.sample_complete_request.result),
  );

  assert.equal(deletions.sample_complete_request.origin, "guild");
  assert.equal(deletions.sample_complete_request.subject_id, null);
  assert.equal(deletions.sample_complete_request.created_by, "9007199254740993");
  assert.equal(deletions.sample_active_request.origin, "operator");
  assert.equal(deletions.sample_active_request.subject_id, "123456789012345678");
  assert.ok(
    deletions.sample_active_request.attention !== null &&
      deletions.sample_active_request.attention in DELETION_ATTENTION,
    "active request attention code must exist in DELETION_ATTENTION",
  );

  const summary = deletionResultText(deletions.sample_complete_request, "Example Server");
  assert.match(summary, /reference 01234567/);
  assert.match(summary, /1 member-directory entries/);
  assert.match(summary, /7 warnings, ban list and audit log records/);
  assert.match(summary, /An active ban keeps only your Discord ID/);

  assert.equal(deletions.sample_guild_list_response.enrollment_id, "enr_01");
  assert.equal(deletions.sample_guild_list_response.requests.length, 2);
  assert.ok(deletions.sample_guild_list_response.retention.unconfirmed_days > 0);
  assert.ok(deletions.sample_guild_list_response.retention.completed_days > 0);
  assert.equal(deletions.sample_request_response.request.request_id, "fedcba9876543210fedcba9876543210");
  assert.equal(deletions.sample_step_responses.length, 2);
  assert.equal(deletions.sample_step_responses[0]?.request?.request_id, "fedcba9876543210fedcba9876543210");
  assert.equal(deletions.sample_step_responses[1]?.request, null);
  assert.equal(deletions.sample_preview_response.subject_id, "123456789012345678");
  assert.equal(deletions.sample_preview_response.core.active_bans, 1);
  assert.equal(deletions.sample_owner_list_response.requests[0]?.recovery_open, true);
  assert.equal(deletions.sample_owner_list_response.hosted_guilds[0]?.guild_id, "123456789012345678");
  assert.deepEqual(deletions.sample_owner_list_response.unavailable_guilds, ["234567890123456789"]);
  assert.equal(deletions.sample_owner_create_responses.length, 2);
  const [createdResp, unreadableResp] = deletions.sample_owner_create_responses;
  assert.ok(createdResp && !("written" in createdResp));
  assert.equal(createdResp.guilds.length, 3);
  assert.ok(createdResp.guilds[0] && "ok" in createdResp.guilds[0]);
  assert.ok(createdResp.guilds[1] && "error" in createdResp.guilds[1] && createdResp.guilds[1].code === "deletion_request_active");
  assert.ok(createdResp.guilds[2] && "error" in createdResp.guilds[2] && !("code" in createdResp.guilds[2]));
  assert.ok(unreadableResp && "written" in unreadableResp && unreadableResp.written === false);
  assert.equal(deletions.sample_owner_step_response.guilds.length, 3);
  assert.ok(deletions.sample_owner_preview_response.guilds[0] && "ok" in deletions.sample_owner_preview_response.guilds[0]);
});

test("bot action states, payloads, and save errors match frontend api-client and api-types.d.ts", () => {
  const { bot_actions, save_errors } = fixtures;
  assertUnion("BOT_ACTION_EXPECTED_PHASE", bot_actions.states, BOT_ACTION_EXPECTED_PHASE);
  assertUnion("MemberSyncOperation", bot_actions.member_sync_operations, {
    pause: true,
    resume: true,
    retry: true,
    reconcile: true,
  });
  assertUnion("BotActionPayload['kind']", bot_actions.sample_action_payloads.map((payload) => payload.kind), {
    ban: true,
    unban: true,
    set_log_channel: true,
    member_sync: true,
    leave_guild: true,
  });

  for (const state of bot_actions.states) {
    assert.equal(
      botActionPhase({ state }),
      BOT_ACTION_EXPECTED_PHASE[state],
      `botActionPhase must classify Rust BotAction state "${state}" as "${BOT_ACTION_EXPECTED_PHASE[state]}"`,
    );
  }
  assert.equal(botActionPhase({ state: "future_unknown_state" }), "invalid");
  assert.equal(bot_actions.sample_action.action.kind, "ban");
  assert.equal(botActionPhase(bot_actions.sample_action), "active");
  assert.equal(bot_actions.sample_action.guild_id, "123456789012345678");
  assert.equal(bot_actions.sample_action.actor_id, "9007199254740993");
  assert.equal("claim" in bot_actions.sample_action, false);
  assert.equal("server_admin_request_id" in bot_actions.sample_action, false);

  assertUnion("SaveErrorCode", Object.values(save_errors).map((entry) => entry.body.code), {
    save_pending: true,
    save_unknown: true,
    save_expired: true,
  });
  assert.equal(save_errors.pending.status, 202);
  assert.equal(saveFailureState(save_errors.pending.body), "pending");
  assert.equal(save_errors.unknown.status, 409);
  assert.equal(saveFailureState(save_errors.unknown.body), "unknown");
  assert.equal(save_errors.expired.status, 409);
  assert.equal(saveFailureState(save_errors.expired.body), "expired");
});

test("resources wire contract matches frontend resource-format helpers and api-types.d.ts", () => {
  const { resources } = fixtures;

  assertUnion("MemorySource", resources.memory_sources, { CgroupStat: true, CgroupUsage: true });

  assert.deepEqual(cpuScale(resources.cpu_limits[0]), {
    divisor: 1.5,
    of: "of 1.50 CPU limit",
    max: 100,
  });
  assert.deepEqual(cpuScale(resources.cpu_limits[1]), {
    divisor: 1,
    of: "of one CPU (no CPU limit)",
    max: null,
  });

  assert.equal(memoryLimitBytes({ limit: resources.memory_limits[0] }), 536_870_912);
  assert.equal(memoryLimitBytes({ limit: resources.memory_limits[1] }), null);

  assert.equal(resources.current_available.availability, "available");
  assert.equal(resources.current_available.memory?.source, "CgroupStat");
  assert.equal(resources.current_stale.memory?.source, "CgroupUsage");
  assert.equal(resources.current_unavailable.availability, "unavailable");
  assert.equal(resourceFreshness(resources.current_available, resources.now_ms, resources.now_ms), "fresh");
  assert.equal(resourceFreshness(resources.current_available, resources.now_ms, resources.now_ms + 20_000), "stale");
  assert.equal(resourceFreshness(resources.current_stale, resources.now_ms, resources.now_ms), "stale");
  assert.equal(resourceFreshness(resources.current_unavailable, resources.now_ms, resources.now_ms), "unavailable");
  assert.equal(memoryLimitBytes(resources.current_available.memory), 536_870_912);
  assert.equal(memoryLimitBytes(resources.current_stale.memory), null);
});

test("list controls sort directions wire contract matches frontend ListSortDir and api-types.d.ts", () => {
  const { list_controls } = fixtures;
  assertUnion("SortDirection", list_controls.sort_directions, { asc: true, desc: true });
});

test("cases wire contract matches frontend case-format helpers and api-types.d.ts", () => {
  const { cases } = fixtures;

  assertUnion("CASE_ACTIONS", cases.actions, CASE_ACTIONS);
  assertUnion("CASE_OUTCOMES", cases.outcomes, CASE_OUTCOMES);
  assertUnion("CASE_SOURCES", cases.source_kinds, CASE_SOURCES);
  assertUnion("CaseSort", cases.sorts, {
    date: true,
    case: true,
    action: true,
    subject: true,
    actor: true,
    outcome: true,
  });

  assertSameMembers(
    "caseSourceKind results",
    cases.sample_sources.map((source) => caseSourceKind(source)),
    cases.source_kinds,
  );

  for (const source of cases.sample_sources) {
    const kind = caseSourceKind(source);
    assert.equal(
      caseAutomatic(null, kind),
      kind === "application",
      `caseAutomatic(null, ${kind}) must be true only for application cases`,
    );
  }

  assert.equal("ban_attempt_tag" in cases.sample_case, false);
  assert.ok(caseEntry(CASE_ACTIONS, cases.sample_summary.action) !== null);
  assert.ok(caseEntry(CASE_OUTCOMES, cases.sample_summary.outcome) !== null);
  assert.equal(cases.sample_summary.subject_id, "234567890123456789");
  assert.equal(cases.sample_summary.actor_id, "9007199254740993");
  assert.equal(cases.sample_redacted_summary.subject_id, "0");
  assert.equal(cases.sample_redacted_summary.subject_redacted, true);
  assert.equal(cases.sample_redacted_summary.actor_redacted, true);
  assert.equal(caseAutomatic(cases.sample_case.actor_id, caseSourceKind(cases.sample_case.source)), true);
  assert.deepEqual(banReasonParts(cases.sample_case.reason), {
    rule: "spam",
    text: "repeated invite flood",
    placeholder: null,
  });
  assert.equal(cases.sample_redacted_case.evidence, "unavailable");
  assert.equal(cases.sample_redacted_case.redacted?.mentions, true);

  assert.equal(cases.reason_corrections[0], "clear");
  assert.ok(
    cases.reason_corrections[1] &&
      typeof cases.reason_corrections[1] === "object" &&
      "set" in cases.reason_corrections[1],
  );
  assert.equal(cases.sample_list_response.cases[0], "0123456789abcdef0123456789abcdef");
  assert.equal(cases.sample_list_response.names["123456789012345678"]?.display_name, "Alice");
  assert.equal(cases.sample_list_response.total, 42);
  assert.equal(cases.sample_detail_response.id, "0123456789abcdef0123456789abcdef");
  assert.equal(cases.sample_detail_response.can_delete, true);
  assert.deepEqual(
    cases.sample_history_response.history.map((item) => Object.keys(item.entry.body)[0]),
    ["note", "correction", "policy", "removed"],
  );
  assert.equal("actor_removed" in (cases.sample_history_response.history[0]?.entry ?? {}), false);
  assert.equal(cases.sample_history_response.history[3]?.entry.actor_removed, true);
  assert.equal(cases.sample_note_response.result, "created");
  assert.equal(cases.sample_remove_response.removed, true);
  assert.equal(cases.sample_remove_response.cleanup_pending, true);
  assert.equal(cases.sample_remove_response.discord_action_reversed, false);
  assert.equal(cases.sample_evidence_list_response.evidence[0]?.attachment_id, "567890123456789012");
  assert.deepEqual(cases.sample_delete_roles_response.roles, ["678901234567890123"]);
  assert.equal(cases.sample_delete_roles_revision_response.revision, "rev_case_del_02");
});

test("database usage wire contract matches frontend usage-model helpers and api-types.d.ts", () => {
  const { database_usage: usage } = fixtures;

  assertUnion("DatabaseUsageKind", usage.database_kinds, {
    core: true,
    guild: true,
  });

  assertUnion("USAGE_HEALTH", usage.health_statuses, USAGE_HEALTH);
  assertUnion("BreakdownQuality", usage.breakdown_qualities, {
    measured: true,
    estimated: true,
    unavailable: true,
  });
  assertUnion("DatabaseStorePolicy['kind']", usage.policies.map((policy) => policy.kind), {
    shared: true,
    dedicated: true,
  });

  assert.deepEqual(
    {
      limit: usage.sample_measured_guild.policy_limits.provider_hard_limit_bytes,
      pressure: usage.sample_measured_guild.policy_limits.pressure_bytes,
      capture: usage.sample_measured_guild.policy_limits.capture_pause_bytes,
      growth: usage.sample_measured_guild.policy_limits.growth_stop_bytes,
      snapshots: usage.sample_measured_guild.policy_limits.snapshot_budget_bytes,
    },
    USAGE_DEFAULT_LIMITS,
    "USAGE_DEFAULT_LIMITS must match Rust capacity policy_limits constants",
  );

  assert.ok(usage.sample_measured_guild.usage !== null);
  assertUnion(
    "USAGE_CATEGORIES and Rust UsageCategories",
    USAGE_CATEGORIES.map(([, key]) => key),
    usage.sample_measured_guild.usage.categories,
  );

  const guildLimits = usageLimits(usage.sample_measured_guild);
  assert.equal(usageTitle(usage.sample_measured_guild), "Guild database · 9007199254740993");
  const guildFacts = usageFacts(
    usage.sample_measured_guild,
    USAGE_HEALTH[usage.sample_measured_guild.status],
    guildLimits,
    usage.now_ms,
  );
  assert.ok(guildFacts.some(([k, v]) => k === "Snapshot table" && v.startsWith("40.00 MB")));
  assert.ok(!guildFacts.some(([k]) => k === "Bot growth guard"));

  const coreLimits = usageLimits(usage.sample_unavailable_core);
  assert.equal(usageTitle(usage.sample_unavailable_core), "Core database");
  const coreFacts = usageFacts(
    usage.sample_unavailable_core,
    USAGE_HEALTH[usage.sample_unavailable_core.status],
    coreLimits,
    usage.now_ms,
  );
  assert.ok(coreFacts.some(([k, v]) => k === "Measurement" && v === "Timed out"));
  assert.ok(!coreFacts.some(([k]) => k === "Breakdown"));
  assert.deepEqual(usage.sample_overview.databases[1]?.allocation_history, [{
    sampled_at: usage.sample_measured_guild.usage.sampled_at,
    allocated_bytes: usage.sample_measured_guild.usage.allocated_bytes,
  }]);

  assert.equal(usage.sample_overview.catalog_status, "complete");
  assert.equal(usage.sample_overview.generated_at, usage.now_ms);
  assert.deepEqual(
    usage.sample_overview.databases.map((db) => db.id),
    ["core", "guild_01"],
  );
});

test("platform analytics wire contract matches frontend platform-model helpers and api-types.d.ts", () => {
  const { platform_analytics: platform } = fixtures;

  assert.deepEqual([...platform.ranges], [7, 30, 90]);
  assertUnion("DirectoryCoverage", platform.directory_coverages, {
    complete: true,
    not_started: true,
    importing: true,
    stalled: true,
    reconciling: true,
    uncertain: true,
  });
  const point = platform.sample_analytics.series[0];
  assert.ok(point !== undefined);
  const { day: _day, ...pointMetrics } = point;
  const metricKeys = PLATFORM_METRICS.map(([key]) => key);
  assertUnion("PLATFORM_METRICS and Rust AnalyticsPoint", metricKeys, pointMetrics);
  assertUnion("PLATFORM_METRICS and Rust PreviousTotals", metricKeys, platform.sample_analytics.previous);

  /**
   * @param {Parameters<typeof platformRows>[1]} members
   * @param {{ loading?: boolean, hosted?: string }} [options]
   */
  const rowsFor = (members, { loading = false, hosted = "9007199254740993" } = {}) =>
    platformRows(platform.sample_analytics, members, loading, new Set([hosted]));
  /** @param {typeof platform.directory_coverages[number]} coverage */
  const rowsWithCoverage = (coverage) =>
    rowsFor({
      status: coverage === "complete" ? "complete" : "partial",
      servers: 1,
      guilds_counted: 1,
      by_guild: { "9007199254740993": { current: 50, coverage } },
    });

  const rows = rowsWithCoverage("complete");
  assert.equal(rows.length, 2);
  assert.equal(rows[0]?.actions, platformActions(platform.sample_analytics.guilds[0]));
  assert.equal(rows[0]?.actions, 8);
  assert.equal(rows[0]?.members, 50);
  assert.equal(rows[0]?.coverage, null);
  assert.equal(rows[1]?.name, null);
  assert.equal(rows[1]?.previous?.joins, null);

  for (const coverage of platform.directory_coverages) {
    assert.equal(
      rowsWithCoverage(coverage)[0]?.coverage,
      coverage === "complete" ? null : coverage,
      `platformRows must project Rust DirectoryCoverage "${coverage}" cleanly`,
    );
  }
  assert.equal(rowsFor({ by_guild: {} }, { hosted: "111" })[0]?.coverage, "outside_snapshot");
  assert.equal(rowsFor({ by_guild: {} })[0]?.coverage, "unavailable");
  assert.equal(rowsFor({ by_guild: {} }, { loading: true, hosted: "111" })[0]?.coverage, null);

  const rankings = platformRankings(rows, { warns: 4, bans: 2, automod: 5, mod_actions: 3, timeouts: 1, joins: 12, leaves: 3 });
  assert.equal(rankings.most[0]?.key, "9007199254740993");
  assert.equal(rankings.movers[0]?.text, "+3");

  assert.deepEqual(
    platform.sample_members_responses.map((r) => r.status),
    ["unavailable", "complete", "partial"],
  );
  const partialMembers = platform.sample_members_responses[2];
  assert.ok(partialMembers && partialMembers.status === "partial");
  assert.equal(partialMembers.by_guild["9007199254740993"]?.coverage, "uncertain");
  assert.deepEqual(partialMembers.snapshot_guild_ids, ["9007199254740993"]);
  assert.equal(platform.sample_analytics_with_members.members?.status, "complete");
  assert.equal("members" in platform.sample_analytics_without_members, false);
  assert.equal(platform.sample_analytics_without_members.window_days, 30);
});

test("config rules, commands, behaviors, plan steps, and settings match frontend models and api-types.d.ts", () => {
  const { config } = fixtures;

  assertUnion("RULE_TRIGGERS + ONBOARDING_TRAP_RULE", config.rule_ids, {
    ...RULE_TRIGGERS,
    [ONBOARDING_TRAP_RULE]: true,
  });
  assert.equal(ONBOARDING_TRAP_RULE in RULE_TRIGGERS, false);
  assertUnion("CoreLogEventType", config.event_types, {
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
  });
  assertUnion("ActivityLogEventType", config.activity_log_events, {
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
  });
  assertUnion("COMMAND_BEHAVIORS + plan", config.sample_behaviors.map((behavior) => behavior.kind), {
    ...COMMAND_BEHAVIORS,
    plan: true,
  });
  assert.equal("plan" in COMMAND_BEHAVIORS, false);
  assertUnion("PLAN_STEP_LABELS", config.sample_plan_steps.map((step) => step.type), PLAN_STEP_LABELS);

  // Automod bounds in rule-model.js must match Rust constants.
  const velocityField = RULE_TRIGGERS.velocity.fields?.[0];
  assert.equal(velocityField?.max, config.automod_velocity_max_messages);
  for (const [extraSecs, valid] of /** @type {const} */ ([[0, true], [1, false]])) {
    const window_secs = config.automod_window_max_secs + extraSecs;
    assert.equal(
      spamThresholds({ mode: "exact_text", window_secs, min_channels: 2, min_length: 1 }, "repeat_text"),
      valid,
      `spamThresholds must ${valid ? "accept" : "reject"} a ${window_secs} second window`,
    );
  }

  // Live Rust RuleDef wire payload works directly with rule-model helpers.
  assert.equal(
    describeRuleActions(config.sample_rule),
    "Strike 1: Warn · Strike 3: Timeout 10 min",
  );
  assert.deepEqual(canonicalRuleExemptions(config.sample_rule), {
    whitelist_roles: ["9007199254740993"],
    whitelist_channels: ["123456789012345678"],
    whitelist_users: ["234567890123456789"],
    include_channels: ["345678901234567890"],
    skip_moderators: true,
  });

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
  for (const step of config.sample_plan_steps) {
    assert.equal(planStepPhrase(step, names), expectedPlanStepPhrases[step.type]);
    assert.deepEqual(planStepFor(step.type, step), step);
  }

  // Live Rust CommandDef wire payloads (including omitted grant_roles / builtin_override) work directly.
  assert.equal(config.default_settings.prefix, "!");
  assert.equal(config.sample_settings_override.prefix, "?");
  assert.equal(commandFormError(config.sample_builtin_command), null);
  assert.equal(commandFormError(config.sample_plan_command), null);
  assert.deepEqual(
    commandDoesRows(config.sample_builtin_command).slice(0, 3).map((row) => [row.label, row.text]),
    [["Bans the target", undefined], ["Default reason", "Rule violation"], ["Delete messages", "Delete 1 day"]],
  );
  assert.equal(commandDoesRows(config.sample_plan_command).filter((row) => /^\d+\. /.test(row.label)).length, 11);
  assert.match(
    commandSummaryText(config.sample_builtin_command, names, config.default_settings.prefix),
    /^!ban <user> \[reason\]: bans the target, deletes 1 day of messages and replies “Banned \{target\}”\. Mods and up or 1 allowed role, with 1 chosen role, in 1 channel, 5s cooldown\. Logs Member ban\.$/,
  );
  assert.equal("grant_roles" in config.sample_plan_command, false);
  assert.equal("builtin_override" in config.sample_plan_command, false);
  assert.match(
    commandSummaryText(config.sample_plan_command, names, config.default_settings.prefix),
    /^!welcome <user>: .*gives @Moderators.*Logs Plan executed\.$/,
  );

  assert.deepEqual([...config.nickname_reconcile_states], ["pending", "dormant", "terminal", "future_state"]);
  assert.equal(config.sample_ok_response.ok, true);
  assert.equal(config.sample_guild_config.config_revision, "rev_cfg_01");
  assert.equal("bot_name" in (config.sample_guild_config.settings_override ?? {}), false);
  assert.equal(config.sample_guild_config.badwords[0]?.guild_id, "9007199254740993");
  assert.equal("error" in (config.sample_guild_config.badwords[0] ?? {}), false);
  assert.equal(config.sample_guild_config.badwords[1]?.valid, false);
  assert.equal(config.sample_guild_config.badwords[1]?.error, "invalid regex");
  assert.equal(config.sample_guild_config.known_spam[0]?.id, "9007199254740995");
  assert.equal(config.sample_guild_config.known_spam[0]?.guild_id, "9007199254740993");
  assert.equal(config.sample_guild_config.templates[0]?.event, "automod_delete");
  assert.ok((config.sample_guild_config.templates[0]?.cleanup_variables.length ?? 0) > 0);
  assert.equal(config.sample_rule_detail_response.effective.name, config.sample_rule.name);
  assert.equal(config.sample_rule_mutation_responses[0]?.config_patch?.cleared_guild_override, true);
  assert.equal("config_patch" in (config.sample_rule_mutation_responses[1] ?? {}), false);
  assert.equal(config.sample_command_list_response.guild[0]?.[0], "ban");
  assert.equal(config.sample_command_detail_response.effective?.name, "ban");
  assert.equal(config.sample_create_command_response.name, "welcome");
  assert.equal(config.sample_template_list_response.guild[0]?.[0], "automod_delete");
  assert.equal(config.sample_template_detail_response.effective, "Custom AutoMod alert for {user}");
  assert.equal(config.sample_log_filter_response.ignore.users[0], "123456789012345678");
  assert.equal(config.sample_log_channel_list_response.guild[0]?.channel_id, "345678901234567890");
  assert.equal(config.sample_log_channel_detail_response.effective, "345678901234567890");
  assert.equal(config.sample_copy_config_response.skipped_badwords, 1);
  assert.equal(config.sample_test_badwords_response.matches[0]?.source, "guild");
  assert.equal(config.sample_test_regex_response.normalized_match, true);
  assert.equal(config.sample_guild_stats_responses[0]?.cases, 15);
  assert.equal("cases" in (config.sample_guild_stats_responses[1] ?? {}), false);
  assert.equal(config.sample_guild_analytics_response.moderators[0]?.moderator_id, "9007199254740993");
  assert.equal(config.sample_guild_analytics_response.moderators[0]?.name, "Moderator");
  assert.equal("name" in (config.sample_guild_analytics_response.moderators[1] ?? {}), false);

  // Feed live Rust-serialized config + mutation patches directly into frontend config-patch reducer.
  const mutableConfig = /** @type {import("../frontend/config-patch.js").MutableGuildConfig} */ (
    JSON.parse(JSON.stringify(config.sample_guild_config))
  );
  const beforeRejectedSettings = structuredClone(mutableConfig);
  assert.equal(applyConfigMutationPatch(mutableConfig, config.sample_update_settings_response.config_patch), false);
  assert.deepEqual(mutableConfig, beforeRejectedSettings);
  assert.equal(
    applyConfigMutationPatch(mutableConfig, {
      ...config.sample_update_settings_response.config_patch,
      sync_nickname: false,
    }),
    true,
  );
  assert.equal(mutableConfig.settings?.prefix, "?");
  assert.equal(mutableConfig.settings?.bot_name, "Sentinel");

  const rulePatch = config.sample_rule_mutation_responses[0]?.config_patch;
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

  const [singleBadwordAdd, manyBadwordAdd] = config.sample_add_badword_responses;
  assert.ok(singleBadwordAdd && "id" in singleBadwordAdd);
  assert.ok(manyBadwordAdd && !("id" in manyBadwordAdd));
  const beforeRejectedBadwords = structuredClone(mutableConfig);
  assert.equal(applyConfigMutationPatch(mutableConfig, manyBadwordAdd.config_patch), false);
  assert.deepEqual(mutableConfig, beforeRejectedBadwords);
  assert.deepEqual(mutableConfig.badwords?.map((row) => row.id), [41, 42]);
  assert.equal(applyConfigMutationPatch(mutableConfig, config.sample_delete_badword_response.config_patch), true);
  assert.deepEqual(mutableConfig.badwords?.map((row) => row.id), [42]);
  assert.equal(applyConfigMutationPatch(mutableConfig, singleBadwordAdd.config_patch), true);
  assert.deepEqual(mutableConfig.badwords?.map((row) => row.id), [42, 41]);
  assert.equal(mutableConfig.badwords?.[1]?.guild_id, "9007199254740993");

  assert.equal(applyConfigMutationPatch(mutableConfig, config.sample_template_mutation_response.config_patch), true);
  assert.equal(
    mutableConfig.templates?.[0]?.effective,
    "Updated AutoMod alert for {user}",
  );
});

test("administration updates and backups wire contracts match frontend administration-model and api-types.d.ts", () => {
  const { administration: admin } = fixtures;

  assertUnion("COMPONENT_DESCRIPTIONS", admin.update_components, COMPONENT_DESCRIPTIONS);
  assertUnion("UpdateChannel", admin.update_channels, { latest: true, stable: true, nightly: true });
  assertSameMembers("UPDATE_CHANNELS", UPDATE_CHANNELS, admin.update_channels);
  assertUnion("UpdateCadence", admin.update_cadences, { off: true, daily: true, weekly: true, monthly: true });
  assertSameMembers("UPDATE_CADENCES", UPDATE_CADENCES, admin.update_cadences);
  assertUnion("ACTIVE_UPGRADE_PHASES", admin.upgrade_phases, ACTIVE_UPGRADE_PHASES);
  assertUnion("LauncherStatusState", admin.launcher_states, {
    unknown: true,
    blocked: true,
    required_first: true,
    optional: true,
    satisfied: true,
  });
  assertSameMembers(
    "sample_launcher_statuses",
    admin.sample_launcher_statuses.map((entry) => entry.state),
    admin.launcher_states,
  );
  assertUnion("BackupAuditAction", admin.backup_audit_actions, {
    export_created: true,
    export_downloaded: true,
    restore_previewed: true,
    restore_started: true,
    restore_succeeded: true,
    restore_failed: true,
    restore_cancelled: true,
  });
  assertUnion("BackupAuditOutcome", admin.backup_audit_outcomes, {
    success: true,
    failed: true,
    cancelled: true,
  });

  // Frontend active-phase classification must match Rust UpgradePhase::active(self) on every variant.
  const rustActivePhases = new Set(admin.active_upgrade_phases);
  for (const phase of admin.upgrade_phases) {
    assert.equal(
      isActiveUpgradePhase(phase),
      rustActivePhases.has(phase),
      `isActiveUpgradePhase("${phase}") must match Rust UpgradePhase::active()`,
    );
  }
  assert.equal(isActiveUpgradePhase(admin.sample_service_upgrade.phase), true);
  assert.equal(admin.sample_service_upgrade.bot.prepared, true);
  assert.equal(admin.sample_service_upgrade.bot.ready, false);

  // Live Rust ComponentUpdate & BootMismatchRecord wire payloads work directly with administration-model helpers.
  const nowMs = admin.now_secs * 1000;
  assert.equal(applicationPending(admin.sample_component_update), true);
  assert.equal(componentPending(admin.sample_component_update), true);
  assert.equal(
    releaseText(admin.sample_component_update.candidate),
    "v1.4.2 · 1111111111111111111111111111111111111111 · 2026-02-20T00:00:00Z",
  );
  assert.equal(formatAge(admin.sample_component_update.checked_at, nowMs), "2 minutes ago");
  assert.equal(formatUptime(admin.sample_component_update.observed?.started_at, nowMs), "1h 0m 0s");
  assert.equal(admin.sample_boot_mismatch.component, "api");
  assert.equal(admin.sample_boot_mismatch.expected.release_id, "v1.4.2");

  // Live Rust backup wire payloads work directly with administration-model helpers.
  assert.equal(formatBackupBytes(admin.sample_backup_artifact.archive_bytes), "512.0 KiB");
  assert.equal(shortChecksum(admin.sample_backup_artifact.archive_sha256), "eeeeeeeeeeee…");
  assert.equal(admin.sample_backup_job.artifact?.id, admin.sample_backup_artifact.id);
  assert.equal(admin.sample_backup_audit.actor_user_id, "9007199254740993");
  assert.equal(shortChecksum(admin.sample_backup_audit.archive_checksum), "eeeeeeeeeeee…");
  assert.equal(admin.sample_backup_preview.confirmation_phrase, "RESTORE EEEEEEEE");
  assert.equal(formatBackupBytes(admin.sample_backup_preview.evidence.total_bytes), "64.0 KiB");
  assert.deepEqual(admin.sample_backup_preview.guild_stores[0]?.policy, {
    kind: "dedicated",
    guild_id: "9007199254740993",
  });

  // Top-level UpdatesSnapshotWire and BackupsOverviewWire payloads match administration.js expectations.
  assert.equal(admin.sample_updates_snapshot.components.length, 1);
  assert.equal(admin.sample_updates_snapshot.compatibility.api?.installable, true);
  assert.equal("reason" in (admin.sample_updates_snapshot.compatibility.api ?? {}), false);
  assert.equal(admin.sample_updates_snapshot.compatibility.bot?.installable, false);
  assert.equal(admin.sample_updates_snapshot.compatibility.bot?.reason, "schema migration required");
  assert.equal(admin.sample_updates_snapshot.launchers.api?.state, "optional");
  assert.equal(isActiveUpgradePhase(admin.sample_updates_snapshot.service_upgrade?.phase), true);
  assert.equal(admin.sample_backups_overview.deployment.configured_stores.length, 2);
  assert.equal(formatBackupBytes(admin.sample_backups_overview.deployment.size_cap_bytes), "4.00 GiB");
  assert.equal(admin.sample_backups_overview.audit[0]?.actor_user_id, "9007199254740993");

  assert.equal(admin.sample_update_install_queued.queued, true);
  assert.equal(admin.sample_update_install_queued.component, "bot");
  assert.equal(admin.sample_recovery_status.core_schema, 20);
  assert.equal(admin.sample_recovery_status.operation?.id, admin.sample_service_upgrade.id);
  assert.equal(admin.sample_recovery_status.launchers.api?.state, "optional");
  assert.equal(admin.sample_recovery_operation.operation.phase, "starting_bot");
  assert.equal(admin.sample_backup_job_response.job.id, admin.sample_backup_job.id);
  assert.equal(admin.sample_backup_restore_previews.length, 2);
  const [encryptedPreview, plainPreview] = admin.sample_backup_restore_previews;
  assert.ok(encryptedPreview && "archive_sha256" in encryptedPreview);
  assert.equal(encryptedPreview.needs_password, true);
  assert.ok(plainPreview && "preview" in plainPreview);
  assert.equal(plainPreview.needs_password, false);
  assert.equal(admin.sample_backup_restore_unlock.preview_id, "prev_enc_01");
  assert.equal(admin.sample_backup_restore_unlock.needs_password, false);
  assert.equal(admin.sample_backup_restore_unlock.preview.confirmation_phrase, "RESTORE EEEEEEEE");
  assert.equal(admin.sample_backup_restore_cancel.cancelled, true);
});

test("members and bans wire contracts match frontend members-model and api-types.d.ts", () => {
  const { members, bans, platform_analytics, bot_actions } = fixtures;

  assertUnion("MemberStatusFilter", members.status_filters, {
    current: true,
    banned: true,
    previously_banned: true,
    all: true,
  });
  assertUnion("MemberSort", members.sorts, {
    name: true,
    user_id: true,
    joined: true,
    status: true,
  });
  assertUnion("MemberSyncPhase", members.sync_phases, {
    members: true,
    bans: true,
    verify: true,
    audit: true,
    complete: true,
  });
  assertUnion("MEMBER_SYNC_STATUS_LABELS", members.sync_states, MEMBER_SYNC_STATUS_LABELS);
  assertSameMembers(
    "MEMBER_DIRECTORY_COVERAGE and every non-complete DirectoryCoverage plus unavailable",
    Object.keys(MEMBER_DIRECTORY_COVERAGE),
    [...platform_analytics.directory_coverages.filter((c) => c !== "complete"), "unavailable"],
  );
  assertUnion("BanListSort", bans.sorts, {
    subject: true,
    id: true,
    reason: true,
    actor: true,
    date: true,
    status: true,
  });
  assertUnion("BanListStatus", bans.statuses, {
    active: true,
    unbanned: true,
  });
  assertUnion("EventListSort", bans.event_sorts, {
    date: true,
    event: true,
    user: true,
    actor: true,
  });

  // Live Rust DirectoryTotals & MemberSyncStatus wire payloads work directly with members-model helpers.
  const uncertainBadge = formatMemberDirectoryBadge(members.sample_directory_totals, "9007199254740993");
  assert.ok(uncertainBadge);
  assert.equal(uncertainBadge.label, "unverified");
  assert.match(uncertainBadge.title, /planned bot restart/);
  assert.match(uncertainBadge.title, /awaiting scheduled reconciliation/);
  assert.match(uncertainBadge.title, /Next attempt:/);
  assert.equal(formatMemberDirectoryBadge(members.sample_clean_directory_totals, "9007199254740993"), null);
  assert.equal("reconciliation_reason" in members.sample_clean_directory_totals, false);

  const importingBadge = formatMemberDirectoryBadge(members.sample_sync_status, "9007199254740993", {
    importingLabel: "partial",
  });
  assert.ok(importingBadge);
  assert.equal(importingBadge.label, "partial");
  assert.equal(memberSyncStatusLabel(members.sample_sync_status.status), "Running");
  assert.equal(memberSyncStatusLabel("future_sync_state"), "future_sync_state");
  assert.equal(memberDuration((members.sample_sync_status.overall_remaining_seconds ?? 0) * 1000), "1 min");
  assert.equal(
    memberPageLabel(1, 0, 1, members.sample_directory_totals.current),
    `Page 1 · ${(1).toLocaleString()}–${(1).toLocaleString()} of ${members.sample_directory_totals.current.toLocaleString()}`,
  );
  assert.equal(members.sample_profile.user_id, "123456789012345678");
  assert.equal(members.sample_list_response.members[0]?.user_id, members.sample_profile.user_id);
  assert.equal(members.sample_list_response.next_cursor, "cursor_members_02");
  assert.equal(members.sample_list_response.total, 125);
  assert.equal(members.sample_history_page.entries[0]?.moderator_id, "9007199254740993");
  assert.match(memberGapCause(members.sample_directory_totals.reconciliation_reason, ""), /planned bot restart/);

  // Live Rust BanRow, BanListModerator, BanReasonEdit, and BotAction wire payloads.
  assert.equal(bans.sample_ban.guild_id, "9007199254740993");
  assert.equal(bans.sample_ban.user_id, "123456789012345678");
  assert.equal(bans.sample_ban.moderator_id, "234567890123456789");
  assert.equal(bans.sample_ban.reason_edited_by, "345678901234567890");
  assert.equal(bans.sample_moderator.id, "234567890123456789");
  assert.equal(bans.sample_reason_edit.changed, true);
  assert.equal(botActionOutcomeText(bot_actions.sample_action), null);
  assert.equal(
    banReceiptText(bot_actions.sample_action),
    "The bot is banning this user…",
  );
  assert.equal(
    banReceiptText({ ...bot_actions.sample_action, state: "succeeded", outcome: "banned" }),
    "Banned in Discord.",
  );
  assert.equal(bans.sample_bans_response.bans[0]?.user_id, bans.sample_ban.user_id);
  assert.equal(bans.sample_bans_response.names["123456789012345678"]?.display_name, "Alice");
  assert.equal(bans.sample_bans_response.total, 1);
  assert.equal(bans.sample_bans_response.next_cursor, "cursor_bans_02");
  assert.equal(bans.sample_bans_response.moderators[0]?.id, bans.sample_moderator.id);
});

test("audit and bunny costs wire contracts match frontend models and api-types.d.ts", () => {
  const { audit, bunny_costs, config } = fixtures;

  assertUnion("AuditExtraEventType", audit.extra_event_types, {
    ban_reason_edit: true,
    command_enabled: true,
    server_admin_requested: true,
    server_admin_approved: true,
    server_admin_denied: true,
    server_enrollment_requested: true,
    server_enrollment_approved: true,
    server_enrollment_denied: true,
    server_enrollment_removed: true,
  });
  assertSameMembers("AUDIT_EXTRA_EVENT_TYPES", AUDIT_EXTRA_EVENT_TYPES, audit.extra_event_types);
  assertSameMembers(
    "AUDIT_EVENT_SUMMARIES and core log events plus Rust AUDIT_EXTRA_EVENT_TYPES",
    Object.keys(AUDIT_EVENT_SUMMARIES),
    [...config.event_types, ...audit.extra_event_types],
  );

  // Live Rust EventRow wire payload works directly with audit-model helpers.
  assert.equal(audit.sample_event.guild_id, "9007199254740993");
  assert.equal(audit.sample_event.user_id, "123456789012345678");
  assert.equal(audit.sample_events_responses.length, 2);
  const [legacyEvents, pagedEvents] = audit.sample_events_responses;
  assert.ok(Array.isArray(legacyEvents));
  assert.equal(legacyEvents[0]?.id, audit.sample_event.id);
  assert.ok(pagedEvents && !Array.isArray(pagedEvents) && "events" in pagedEvents);
  assert.equal(pagedEvents.events[0]?.id, audit.sample_event.id);
  assert.equal(pagedEvents.names["123456789012345678"]?.display_name, "Alice");
  assert.equal(pagedEvents.next_cursor, "cursor_events_02");
  assert.equal(audit.sample_event.actor_id, "234567890123456789");
  assert.deepEqual(auditEventSummary(audit.sample_event), {
    text: "Ban reason changed from “Spam links” to “Phishing links in #general”",
    banId: 42,
  });

  assertUnion("BunnyService", bunny_costs.services, {
    magic_containers: true,
    core_database: true,
    guild_database: true,
    storage: true,
    cdn: true,
  });
  assertUnion("BunnyCurrentStatus", bunny_costs.current_statuses, {
    available: true,
    partial: true,
    unavailable: true,
  });
  assert.deepEqual(
    BUNNY_COST_SERVICES.map(([key]) => key),
    ["magic_containers", "database", "storage", "cdn"],
  );

  // Live Rust Bunny Provider variants work directly with costs-model helpers.
  assert.equal(bunny_costs.sample_not_configured.status, "not_configured");
  assert.equal(bunny_costs.sample_not_configured.reason, "no_scoped_read_only_key");
  assert.equal(bunny_costs.sample_unavailable.status, "unavailable");
  assert.equal(
    bunnyUnavailableMessage(bunny_costs.sample_unavailable.reason),
    "Check the scoped statistics keys and resource IDs, then restart the API.",
  );
  const configured = bunny_costs.sample_configured;
  assert.equal(configured.status, "configured");
  assert.equal(configured.month, "2026-02");
  assert.equal(bunnyUsd(configured.magic_containers?.month_to_date_usd), "$8.42");
  assert.equal(bunnyUsd(configured.storage?.month_to_date_usd), "<$0.01");
  assert.equal(bunnyCpuAverageText(configured.magic_cpu_hourly_averages), "0.15–0.42");
  assert.equal(bunnyRefreshStatus(configured.magic_containers), null);
  assert.equal(bunnyRefreshStatus(configured.database), "Some configured figures are unavailable");
  assert.equal("projection_partial" in (configured.magic_containers ?? {}), false);
  assert.equal(configured.database?.projection_partial, true);

  const totalMtd = sumBunnyEstimates([
    configured.magic_containers?.month_to_date_usd,
    configured.database?.month_to_date_usd,
    configured.storage?.month_to_date_usd,
    configured.cdn?.month_to_date_usd,
  ]);
  assert.equal(totalMtd?.toFixed(3), "11.175");

  const rows = bunnyHistoryRows(configured.history, BUNNY_COST_SERVICES, BUNNY_COST_SERVICES);
  assert.equal(rows.length, 2);
  const [jan, dec] = rows;
  assert.ok(jan && dec);
  assert.equal(jan.month, "2026-01");
  assert.equal(jan.unknown, true);
  assert.equal(jan.subtotal?.toFixed(2), "14.67");
  assert.equal(jan.parts.find((p) => p.key === "magic_containers")?.partial, true);
  assert.equal(jan.parts.find((p) => p.key === "database")?.changed, true);
  assert.equal(jan.parts.find((p) => p.key === "storage")?.display, "$0.02 + unknown egress rate");
  assert.equal(dec.month, "2025-12");
  assert.equal("cdn" in (configured.history[1] ?? {}), false);
  assert.equal(dec.subtotal, null);
  assert.equal(dec.unknown, true);
});

test("session, access roles, and server enrollments wire contracts match frontend enrollment-model and api-types.d.ts", () => {
  const { session, enrollments } = fixtures;

  assertUnion("GUILD_ACCESS_RANK", session.guild_access_levels, GUILD_ACCESS_RANK);
  assert.ok(
    GUILD_ACCESS_RANK.none < GUILD_ACCESS_RANK.dashboard &&
      GUILD_ACCESS_RANK.dashboard < GUILD_ACCESS_RANK.moderator &&
      GUILD_ACCESS_RANK.moderator < GUILD_ACCESS_RANK.settings &&
      GUILD_ACCESS_RANK.settings < GUILD_ACCESS_RANK.manage,
  );
  assertUnion("AccessLevel", session.access_levels, {
    dashboard: true,
    moderator: true,
    settings: true,
  });
  assertSameMembers("ACCESS_LEVELS", ACCESS_LEVELS.map(([level]) => level), session.access_levels);
  assertUnion("PreviewProfile", session.preview_profiles, {
    administrator: true,
    moderator: true,
    settings: true,
    member: true,
  });

  assertUnion("DiscoveryCheck", session.discovery_checks, { server_list: true, role_access: true });
  assertUnion("DISCOVERY_REASONS", session.discovery_failure_reasons, DISCOVERY_REASONS);

  assertUnion("ServerEnrollmentStatus", enrollments.enrollment_statuses, {
    pending: true,
    approved: true,
    active: true,
    ended: true,
    denied: true,
  });
  assertUnion("MANAGED_SERVER_STATUS", enrollments.managed_server_statuses, MANAGED_SERVER_STATUS);
  assertUnion("MANAGED_SERVER_STATUS_TONE", enrollments.managed_server_statuses, MANAGED_SERVER_STATUS_TONE);
  assertUnion("MANAGED_SERVER_STATUS_RANK", enrollments.managed_server_statuses, MANAGED_SERVER_STATUS_RANK);
  assertUnion("MANAGED_SERVER_ROLES", enrollments.managed_guild_roles, MANAGED_SERVER_ROLES);
  assertUnion("AdminReviewDecision", enrollments.admin_reviews, {
    approve: true,
    deny: true,
  });
  assertUnion("ServerAdminErrorCode", enrollments.error_codes, {
    server_admin_grant_required: true,
    server_admin_changed: true,
    server_admin_guild_in_use: true,
    server_admin_limit: true,
    server_admin_awaiting_membership: true,
    server_admin_approval_required: true,
    server_enrollment_rate_limited: true,
  });

  // Live Rust MeResponse and AccessRoles wire payloads.
  assert.equal(session.sample_me.user.id, "9007199254740993");
  assert.equal(session.sample_me.guilds[0]?.access, "manage");
  assert.equal(session.sample_me.enrollment_guilds[0]?.enrollment_status, "pending");
  assert.equal(session.sample_me.enrollment_statuses["123456789012345678"], "set_up");
  assert.equal(session.sample_me.preview?.profile, "moderator");
  const failures = session.sample_me.discovery_failures;
  assert.deepEqual(discoveryFailureLines(failures), ["Your roles in Role Server: Discord is limiting requests."]);
  assert.equal(discoveryRecheckMs(failures), 30_000, "a rate-limited check waits as long as Discord asks");
  assert.deepEqual(session.sample_access_roles.case_delete_roles, ["567890123456789012"]);
  assert.equal("case_delete_roles" in session.sample_access_roles_without_delete, false);
  assert.equal(session.sample_access_roles_save.roles[0]?.level, "settings");

  // Live Rust EnrollmentsResponse works directly with enrollment-model helpers.
  const ranked = rankedManagedServerPage(enrollments.sample_enrollments, false, "actionable");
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

  for (const role of enrollments.managed_guild_roles) {
    assert.ok(managedServerRoleLabel(role) !== null);
  }
  assert.equal(enrollments.sample_review_queue.admin_requests[0]?.origin_guild_id, "123456789012345678");
  assert.equal(enrollments.sample_admins_list.admins[0]?.user_id, "9007199254740993");
  assert.equal(enrollments.sample_admins_list.admins[0]?.server_limit, 5);
  assert.equal(enrollments.sample_admins_list.admins[0]?.guilds[0]?.status, "approved");

  // Request-body wire contracts preserve string snowflakes and exact field names.
  assert.equal(session.sample_access_roles_body.revision, "rev_access_01");
  assert.deepEqual(session.sample_access_roles_body.roles, [
    { role_id: "345678901234567890", level: "settings" },
  ]);
  assert.equal(enrollments.sample_request_bodies.grant.user_id, "9007199254740993");
  assert.equal(enrollments.sample_request_bodies.grant_revision.grant_id, "0123456789abcdef0123456789abcdef");
  assert.equal(enrollments.sample_request_bodies.request_revision.request_id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
  assert.equal(enrollments.sample_request_bodies.submission.grant_id, "0123456789abcdef0123456789abcdef");
  assert.equal(enrollments.sample_request_bodies.remove.enrollment_id, "cccccccccccccccccccccccccccccccc");
  assert.equal(enrollments.sample_request_bodies.remove.request_id, "dddddddddddddddddddddddddddddddd");
  assert.equal(enrollments.sample_request_bodies.set_limit.server_limit, 5);
  assert.equal(enrollments.sample_request_bodies.revoke_guild.request_id, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
  assert.equal(session.sample_logout.return_to, "/dashboard");
});

test("system ops, preview, and server names wire contracts match api-types.d.ts", () => {
  const { system_ops, server_names, config } = fixtures;

  assertUnion("ServerChannelKind", server_names.channel_kinds, {
    text: true,
    voice: true,
    category: true,
    announcement: true,
    stage: true,
    forum: true,
    media: true,
    other: true,
  });
  assertUnion("MediaPresetChannelKind", server_names.media_preset_channel_kinds, {
    text: true,
    announcement: true,
    voice: true,
    stage: true,
  });

  assert.equal(system_ops.sample_changed.changed, true);
  const installUrl = new URL(system_ops.sample_install_url.install_url);
  assert.equal(installUrl.protocol, "https:");
  assert.equal(installUrl.hostname, "discord.com");
  assert.equal(installUrl.pathname, "/oauth2/authorize");
  assert.equal(installUrl.searchParams.get("guild_id"), "123456789012345678");
  assert.equal(installUrl.searchParams.get("disable_guild_select"), "true");
  assert.equal(system_ops.sample_system_admins.admins[0]?.user_id, "9007199254740993");
  assert.equal(system_ops.sample_system_admin_bodies.grant.user_id, "9007199254740993");
  assert.equal(system_ops.sample_system_admin_bodies.revoke.grant_id, "0123456789abcdef0123456789abcdef");

  assert.equal(system_ops.sample_system_log_destinations.destinations.length, 2);
  assert.equal(system_ops.sample_system_log_destinations.destinations[0]?.guild_id, "9007199254740993");
  assert.equal(
    system_ops.sample_system_log_destinations.destinations[0]?.enrollment?.joined_at_ns,
    "1740000000000000000",
  );
  assert.equal(system_ops.sample_system_log_destinations.destinations[1]?.enrollment, null);
  assert.equal(system_ops.sample_system_log_bodies.set.channel_id, "345678901234567890");
  assert.equal(system_ops.sample_system_log_bodies.clear.channel_id, null);

  assert.equal(system_ops.sample_preview_launch_body.guild_id, "123456789012345678");
  assert.equal(system_ops.sample_preview_launch_body.profile, "moderator");
  assert.equal(system_ops.sample_preview_launch.profile, "moderator");
  assert.equal(system_ops.sample_preview_launch.expires_in, 3600);
  assert.equal(system_ops.sample_preview_exit.ok, true);
  assert.equal(system_ops.sample_legal.operator_name, "Example Ops");
  assert.equal(system_ops.sample_legal.deletion_instructions, null);
  assert.deepEqual(system_ops.sample_legal.subprocessors, ["Discord", "Bunny.net"]);
  assert.equal(system_ops.sample_directory_overview.servers.length, 2);
  assert.equal(system_ops.sample_directory_overview.servers[0]?.guild_id, "9007199254740993");
  assert.equal(system_ops.sample_directory_overview.servers[0]?.joined_at_ns, "1740000000000000000");
  assert.equal(system_ops.sample_directory_overview.servers[1]?.active, false);
  assert.equal(system_ops.sample_directory_overview.servers[1]?.name, null);

  assert.equal(server_names.sample_names.roles[0]?.id, "345678901234567890");
  assert.equal(server_names.sample_names.channels[0]?.kind, "text");
  assert.deepEqual(server_names.sample_names.onboarding_trap?.roles_with_member_grants, ["890123456789012345"]);
  assert.deepEqual(server_names.sample_names.media_preset_channel_kinds, server_names.media_preset_channel_kinds);
  assert.equal("onboarding_trap" in server_names.sample_empty_names, false);
  assert.equal("observed_at_ms" in server_names.sample_empty_names, false);

  // Template variable catalog covers every Rust core + activity log event with known variable names.
  const allLogEvents = [...config.event_types, ...config.activity_log_events];
  assertUnion("TEMPLATE_EVENT_VARIABLES", allLogEvents, TEMPLATE_EVENT_VARIABLES);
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
const CONTRACT_TEST = "scripts/frontend-api-contract-test.mjs";
const REQUIRED_NODE_FILES = [CONTRACT_TEST, "tools/webui/build.mjs"];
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
const GLOB_RE = /[*?[]/;
const GLOB_TOKENS = new Map([["**/", "(?:.*/)?"], ["**", ".*"], ["*", "[^/]*"], ["?", "[^/]"]]);

/**
 * @typedef {{
 *   extends?: string,
 *   compilerOptions?: Record<string, unknown>,
 *   include?: readonly string[],
 *   exclude?: readonly string[],
 * }} TsConfigShape
 */

/** @param {string} absPath */
function toRepoPath(absPath) {
  return path.relative(REPO_ROOT, absPath).split(path.sep).join("/");
}

/** Sorted repository-relative POSIX paths of every JavaScript and TypeScript file under `frontend/`. */
function listFrontendSources() {
  return fs
    .readdirSync(path.join(REPO_ROOT, "frontend"), { recursive: true, withFileTypes: true })
    .filter((entry) => entry.isFile())
    .map((entry) => toRepoPath(path.join(entry.parentPath, entry.name)))
    .filter((rel) => /\.(?:[cm]?[jt]s|[jt]sx)$/.test(rel) && !/\/(?:node_modules|\.git|target)\//.test(rel))
    .sort();
}

/**
 * Resolve `include` or `exclude` entries to repository-relative POSIX paths.
 * TypeScript reads an explicit `null` as an omitted list.
 * @param {readonly string[] | null} [entries]
 */
function normalizeTsconfigPaths(entries) {
  return (entries ?? []).map((entry) => toRepoPath(path.resolve(TSCONFIG_DIR, entry)));
}

/**
 * Check whether `rel` matches any normalized tsconfig path (file, directory, or glob).
 * Consistent with TypeScript semantics, non-glob paths match exact files or any
 * descendant beneath that directory.
 * @param {string} rel
 * @param {readonly string[]} patterns
 */
function matchesTsconfigPatterns(rel, patterns) {
  return patterns.some((pattern) => {
    if (!GLOB_RE.test(pattern)) return rel === pattern || rel.startsWith(`${pattern}/`);
    const re = pattern.replace(/\*\*\/?|[*?.+^${}()|[\]\\]/g, (token) => GLOB_TOKENS.get(token) ?? `\\${token}`);
    return new RegExp(`^${re}$`).test(rel);
  });
}

/**
 * Include entries and globs that match no existing file.
 * @param {readonly string[]} includes
 * @param {readonly string[]} existingRepoFiles
 */
function findStaleTsconfigIncludes(includes, existingRepoFiles) {
  return includes.filter((pattern) => !existingRepoFiles.some((rel) => matchesTsconfigPatterns(rel, [pattern])));
}

/**
 * Strict-mode settings that `compilerOptions` weakens, or omits when listed in `required`.
 * @param {Record<string, unknown>} compilerOptions
 * @param {readonly string[]} [required]
 */
function findWeakCompilerOptions(compilerOptions, required = []) {
  return [...REQUIRED_STRICT_TS_OPTIONS, ...STRICT_FAMILY_TS_OPTIONS]
    .filter((key) => (key in compilerOptions || required.includes(key)) && compilerOptions[key] !== true)
    .map((key) => `${key}=${String(compilerOptions[key])}`);
}

/**
 * Audit that every `frontend/**\/*.js` file (except `allowedUnchecked`) is
 * covered by strict `tools/eslint/tsconfig.json` checking with no stale entries
 * or zero-match globs.
 * @param {{
 *   frontendJsFiles: readonly string[],
 *   tsconfig: TsConfigShape,
 *   existingRepoFiles: readonly string[],
 *   allowedUnchecked: readonly string[],
 * }} params
 */
function auditFrontendTypeScriptCoverage({ frontendJsFiles, tsconfig, existingRepoFiles, allowedUnchecked }) {
  const includes = normalizeTsconfigPaths(tsconfig.include);
  const excludes = normalizeTsconfigPaths(tsconfig.exclude);
  /** @param {string} rel */
  const isCovered = (rel) => matchesTsconfigPatterns(rel, includes) && !matchesTsconfigPatterns(rel, excludes);
  return {
    weakCompilerOptions: findWeakCompilerOptions(tsconfig.compilerOptions ?? {}, REQUIRED_STRICT_TS_OPTIONS),
    staleIncludes: findStaleTsconfigIncludes(includes, existingRepoFiles),
    missingFromTsconfig: frontendJsFiles.filter((rel) => !isCovered(rel) && !allowedUnchecked.includes(rel)),
    staleAllowedUnchecked: allowedUnchecked.filter((rel) => !frontendJsFiles.includes(rel) || isCovered(rel)),
  };
}

/**
 * Audit `tools/eslint/tsconfig.node.json` together with its inherited base
 * `tsconfig.json` (including inherited `exclude` entries and strict-family overrides).
 * @param {{
 *   tsconfig: TsConfigShape,
 *   tsconfigNode: TsConfigShape,
 *   existingRepoFiles: readonly string[],
 * }} params
 */
function auditNodeTsConfig({ tsconfig, tsconfigNode, existingRepoFiles }) {
  const includes = normalizeTsconfigPaths(tsconfigNode.include);
  // TypeScript inherits `exclude` from the base config whenever the child omits `exclude`.
  const excludes = normalizeTsconfigPaths(tsconfigNode.exclude ?? tsconfig.exclude);
  return {
    extendsValid: tsconfigNode.extends === "./tsconfig.json",
    weakCompilerOptions: findWeakCompilerOptions(tsconfigNode.compilerOptions ?? {}),
    staleIncludes: findStaleTsconfigIncludes(includes, existingRepoFiles),
    missingRequiredFiles: REQUIRED_NODE_FILES.filter((rel) => !matchesTsconfigPatterns(rel, includes)),
    excludedRequiredFiles: REQUIRED_NODE_FILES.filter((rel) => matchesTsconfigPatterns(rel, excludes)),
  };
}

/**
 * Scan JS/TS source comments for TypeScript suppression directives
 * (ts-ignore, ts-nocheck, or ts-expect-error) while ignoring string literals,
 * template text, and regex literals.
 * @param {string} source
 * @param {RegExp} [pattern]
 */
function findTsSuppressionDirectives(source, pattern = TS_SUPPRESSION_RE) {
  /** @type {Array<{ line: number, directive: string }>} */
  const hits = [];
  /** @type {number[]} */
  const templateBraceStack = [];
  let i = 0;
  let braceDepth = 0;
  /** @type {"expr" | "value"} */
  let slashMode = "expr";

  /**
   * @param {number} start
   * @param {number} end
   */
  const recordComment = (start, end) => {
    let offset = start;
    for (const text of source.slice(start, end).split("\n")) {
      const directive = pattern.exec(text)?.[0];
      if (directive) hits.push({ line: source.slice(0, offset).split("\n").length, directive });
      offset += text.length + 1;
    }
  };

  /** Skip template text from the delimiter at `i` to the closing backtick or the next `${`. */
  const skipTemplateText = () => {
    for (i++; i < source.length; i++) {
      if (source[i] === "\\") {
        i++;
      } else if (source[i] === "`") {
        slashMode = "value";
        return;
      } else if (source[i] === "$" && source[i + 1] === "{") {
        braceDepth++;
        templateBraceStack.push(braceDepth);
        slashMode = "expr";
        i++;
        return;
      }
    }
  };

  for (; i < source.length; i++) {
    const ch = source[i] ?? "";
    const next = source[i + 1];
    if (/\s/.test(ch)) continue;

    if (ch === "/" && (next === "/" || next === "*")) {
      const close = source.indexOf(next === "/" ? "\n" : "*/", i + 2);
      const end = close === -1 ? source.length : close;
      recordComment(i + 2, end);
      i = next === "/" ? end - 1 : end + 1;
    } else if (ch === "'" || ch === '"') {
      for (i++; i < source.length && source[i] !== ch; i++) {
        if (source[i] === "\\") i++;
      }
      slashMode = "value";
    } else if (ch === "`") {
      skipTemplateText();
    } else if (ch === "/" && slashMode === "expr") {
      // Regex literal: `/` appears in expression position.
      let inClass = false;
      for (i++; i < source.length; i++) {
        const rc = source[i];
        if (rc === "\\") i++;
        else if (rc === "\n" || (rc === "/" && !inClass)) break;
        else if (rc === "[") inClass = true;
        else if (rc === "]") inClass = false;
      }
      slashMode = "value";
    } else if (ch === "{") {
      braceDepth++;
      slashMode = "expr";
    } else if (ch === "}" && templateBraceStack.at(-1) === braceDepth) {
      templateBraceStack.pop();
      braceDepth--;
      skipTemplateText();
    } else if (ch === "}") {
      if (braceDepth > 0) braceDepth--;
      slashMode = "expr";
    } else if (/[\w$]/.test(ch)) {
      const start = i;
      while (/[\w$]/.test(source[i + 1] ?? "")) i++;
      const word = source.slice(start, i + 1);
      slashMode = /^(?:return|case|throw|in|instanceof|typeof|void|delete|new|of|yield|await|else|do)$/.test(word)
        ? "expr"
        : "value";
    } else if ((ch === "+" || ch === "-") && next === ch) {
      i++;
    } else {
      slashMode = ch === ")" || ch === "]" ? "value" : "expr";
    }
  }
  return hits;
}

test("frontend TypeScript coverage and suppression ratchets", () => {
  const frontendSources = listFrontendSources();
  /**
   * @param {string} name
   * @returns {TsConfigShape}
   */
  const readTsconfig = (name) => JSON.parse(fs.readFileSync(path.join(TSCONFIG_DIR, name), "utf8"));
  const tsconfig = readTsconfig("tsconfig.json");
  const tsconfigNode = readTsconfig("tsconfig.node.json");
  const existingRepoFiles = [
    ...frontendSources,
    ...normalizeTsconfigPaths([...(tsconfig.include ?? []), ...(tsconfigNode.include ?? [])]).filter(
      (rel) => !GLOB_RE.test(rel) && fs.existsSync(path.join(REPO_ROOT, rel)),
    ),
  ];

  assert.deepEqual(
    auditFrontendTypeScriptCoverage({
      frontendJsFiles: frontendSources.filter((rel) => /\.[cm]?js$/.test(rel)),
      tsconfig,
      existingRepoFiles,
      allowedUnchecked: ALLOWED_UNCHECKED_FRONTEND_JS,
    }),
    { weakCompilerOptions: [], staleIncludes: [], missingFromTsconfig: [], staleAllowedUnchecked: [] },
    "tools/eslint/tsconfig.json must keep strict checkJs options, include only existing files, and list every " +
      "frontend/**/*.js module; remove modules from ALLOWED_UNCHECKED_FRONTEND_JS once it covers them",
  );
  assert.deepEqual(
    auditNodeTsConfig({ tsconfig, tsconfigNode, existingRepoFiles }),
    {
      extendsValid: true,
      weakCompilerOptions: [],
      staleIncludes: [],
      missingRequiredFiles: [],
      excludedRequiredFiles: [],
    },
    "tools/eslint/tsconfig.node.json must extend ./tsconfig.json, keep strict options, include only existing " +
      "files, and check the required contract and build scripts despite inherited base excludes",
  );

  // Frontend sources and webui build/shim files allow no directive. This contract test uses
  // intentional ts-expect-error type canaries, but must never use ts-ignore or ts-nocheck.
  /**
   * @param {string} rel
   * @param {RegExp} [pattern]
   */
  const suppressionHits = (rel, pattern) =>
    findTsSuppressionDirectives(fs.readFileSync(path.join(REPO_ROOT, rel), "utf8"), pattern).map(
      (hit) => `${rel}:${hit.line}: ${hit.directive}`,
    );
  assert.deepEqual(
    [
      ...[...frontendSources, "tools/webui/mantine.js", "tools/webui/build.mjs"].flatMap((rel) => suppressionHits(rel)),
      ...suppressionHits(CONTRACT_TEST, TS_HARD_SUPPRESSION_RE),
    ],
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
    include: ["../../frontend/**/*.d.ts", "../../frontend/state.js"],
  };

  /**
   * Each regression must produce exactly its own finding and no other.
   * @type {ReadonlyArray<{
   *   regression: string,
   *   newModules?: readonly string[],
   *   tsconfig?: TsConfigShape,
   *   finding: Partial<ReturnType<typeof auditFrontendTypeScriptCoverage>>,
   * }>}
   */
  const coverageCanaries = [
    {
      regression: "a new frontend module omitted from tsconfig.json",
      newModules: ["frontend/new-helper.js"],
      finding: { missingFromTsconfig: ["frontend/new-helper.js"] },
    },
    {
      regression: "a stale include entry and a zero-match include glob",
      tsconfig: { include: [...baseTsconfig.include, "../../frontend/deleted.js", "../../frontend/**/*.tsx"] },
      finding: { staleIncludes: ["frontend/deleted.js", "frontend/**/*.tsx"] },
    },
    {
      regression: "a weakened required option and overridden strict-family flags",
      tsconfig: {
        compilerOptions: {
          ...baseTsconfig.compilerOptions,
          checkJs: false,
          strictNullChecks: false,
          noImplicitAny: false,
        },
      },
      finding: { weakCompilerOptions: ["checkJs=false", "strictNullChecks=false", "noImplicitAny=false"] },
    },
    {
      regression: "an allowlisted module that tsconfig.json now covers",
      tsconfig: { include: [...baseTsconfig.include, "../../frontend/app.js"] },
      finding: { staleAllowedUnchecked: ["frontend/app.js"] },
    },
    {
      regression: "an excluded module",
      tsconfig: { exclude: ["../../frontend/state.js"] },
      finding: { missingFromTsconfig: ["frontend/state.js"] },
    },
    {
      regression: "an excluded parent directory",
      tsconfig: { exclude: ["../../frontend"] },
      finding: { missingFromTsconfig: ["frontend/state.js"] },
    },
  ];
  for (const { regression, newModules = [], tsconfig, finding } of coverageCanaries) {
    const frontendJsFiles = ["frontend/app.js", "frontend/state.js", ...newModules];
    assert.deepEqual(
      auditFrontendTypeScriptCoverage({
        frontendJsFiles,
        tsconfig: { ...baseTsconfig, ...tsconfig },
        existingRepoFiles: ["frontend/api-types.d.ts", ...frontendJsFiles],
        allowedUnchecked: ["frontend/app.js"],
      }),
      { weakCompilerOptions: [], staleIncludes: [], missingFromTsconfig: [], staleAllowedUnchecked: [], ...finding },
      `the audit must report ${regression}`,
    );
  }

  // Base tsconfig.json exclude inherited by tsconfig.node.json is caught.
  assert.deepEqual(
    auditNodeTsConfig({
      tsconfig: { ...baseTsconfig, exclude: ["../../scripts"] },
      tsconfigNode: {
        extends: "./tsconfig.json",
        compilerOptions: { strictFunctionTypes: false },
        include: ["../webui/build.mjs", "../../scripts/frontend-api-contract-test.mjs"],
      },
      existingRepoFiles: ["tools/webui/build.mjs", "scripts/frontend-api-contract-test.mjs"],
    }),
    {
      extendsValid: true,
      weakCompilerOptions: ["strictFunctionTypes=false"],
      staleIncludes: [],
      missingRequiredFiles: [],
      excludedRequiredFiles: ["scripts/frontend-api-contract-test.mjs"],
    },
  );

  // Comment suppression scanner catches real directives and ignores strings/regexes.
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
