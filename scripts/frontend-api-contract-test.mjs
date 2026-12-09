import assert from "node:assert/strict";
import test from "node:test";
import contractFixtures from "../crates/api/src/web/api_contract_fixtures.json" with { type: "json" };
import { botActionPhase, saveFailureState } from "../frontend/api-client.js";
import {
  DELETION_ATTENTION,
  DELETION_COUNTS,
  DELETION_METHODS,
  DELETION_STATES,
  deletionResultText,
} from "../frontend/deletions-model.js";
import {
  cpuScale,
  memoryLimitBytes,
  resourceFreshness,
} from "../frontend/resource-format.js";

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
