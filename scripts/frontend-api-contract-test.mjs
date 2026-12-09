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
 * Compile-time structural contract check: `tsc --noEmit` verifies that every
 * property name, nesting level, and primitive/null/array shape in the real
 * Rust-serialized `api_contract_fixtures.json` matches `frontend/api-types.d.ts`.
 * (JSON imports widen string literals to `string`; exact enum values and
 * exhaustiveness are verified by the runtime assertions below.)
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

/** @type {WidenStrings<import("../frontend/api-types.d.ts").ApiContractFixtures>} */
const structuralCheck = contractFixtures;

/** @type {import("../frontend/api-types.d.ts").ApiContractFixtures} */
const fixtures = /** @type {import("../frontend/api-types.d.ts").ApiContractFixtures} */ (
  /** @type {unknown} */ (structuralCheck)
);

test("deletions wire contract matches frontend deletions-model", () => {
  assert.deepEqual(fixtures.deletions.origins, ["guild", "operator"]);

  const frontendStates = Object.keys(DELETION_STATES);
  assert.deepEqual(
    [...fixtures.deletions.states].sort(),
    [...frontendStates].sort(),
    "DELETION_STATES must cover every Rust DeletionState variant",
  );

  const frontendMethods = DELETION_METHODS.map(([key]) => key);
  assert.deepEqual(
    [...fixtures.deletions.verification_methods].sort(),
    [...frontendMethods].sort(),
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

test("bot action states and save error wire contracts match frontend api-client", () => {
  assert.deepEqual(fixtures.bot_actions.member_sync_operations, [
    "pause",
    "resume",
    "retry",
    "reconcile",
  ]);
  for (const state of fixtures.bot_actions.states) {
    const phase = botActionPhase({ state });
    assert.notEqual(phase, "invalid", `botActionPhase must classify Rust BotAction state "${state}"`);
  }
  assert.equal(fixtures.bot_actions.sample_action.action.kind, "ban");
  assert.equal(botActionPhase(fixtures.bot_actions.sample_action), "active");
  assert.equal(fixtures.bot_actions.sample_action.guild_id, "123456789012345678");
  assert.equal(fixtures.bot_actions.sample_action.actor_id, "9007199254740993");
  assert.equal("claim" in fixtures.bot_actions.sample_action, false);
  assert.equal("server_admin_request_id" in fixtures.bot_actions.sample_action, false);

  assert.equal(fixtures.save_errors.pending.status, 202);
  assert.equal(saveFailureState(fixtures.save_errors.pending.body), "pending");
  assert.equal(fixtures.save_errors.unknown.status, 409);
  assert.equal(saveFailureState(fixtures.save_errors.unknown.body), "unknown");
  assert.equal(fixtures.save_errors.expired.status, 409);
  assert.equal(saveFailureState(fixtures.save_errors.expired.body), "expired");
});

test("resources wire contract matches frontend resource-format helpers", () => {
  const { now_ms, current_available, current_stale, current_unavailable, cpu_limits, memory_limits } =
    fixtures.resources;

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

test("list controls sort directions wire contract matches frontend ListSortDir", () => {
  assert.deepEqual(fixtures.list_controls.sort_directions, ["asc", "desc"]);
});
