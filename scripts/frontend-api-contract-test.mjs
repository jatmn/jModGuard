import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import contractFixtures from "../crates/api/src/web/api_contract_fixtures.json" with { type: "json" };
import { botActionPhase, saveFailureState } from "../frontend/api-client.js";
import { CASE_ACTIONS } from "../frontend/case-format.js";
import {
  ACCESS_LEVELS,
  GUILD_ACCESS_RANK,
  MANAGED_SERVER_ROLES,
  MANAGED_SERVER_STATUS,
  MANAGED_SERVER_STATUS_RANK,
  managedServerRoleLabel,
  rankedManagedServerPage,
} from "../frontend/enrollment-model.js";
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
  assert.equal(enrollments.sample_review_queue.names["9007199254740993"]?.display_name, "Moderator");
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
