#!/usr/bin/env node
// Direct ES-module unit tests for extracted frontend modules — no regex
// stripping, no vm.runInContext, and no global DOM setup required.
import assert from "./frontend-test-assert.mjs";
import test from "node:test";
import {
  applicationPending,
  componentPending,
  formatAge,
  formatBackupBytes,
  formatUptime,
  isActiveUpgradePhase,
  releaseText,
  shortChecksum,
} from "../frontend/administration-model.js";
import {
  apiBase,
  apiError,
  apiErrorCode,
  apiErrorMessage,
  apiErrorRetryAfterMs,
  apiErrorStatus,
  apiUrl,
  authUrl,
  botActionPhase,
  canonicalSaveBody,
  isApiWarmup,
  isDiscordRateLimited,
  isOriginStarting,
  isUnauthenticated,
  originGaveUpMessage,
  pageEnrollmentFor,
  parseRetryAfterMs,
  saveFailureState,
} from "../frontend/api-client.js";
import {
  auditEventSummary,
  auditReason,
  auditSource,
  auditText,
  auditTime,
} from "../frontend/audit-model.js";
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
  deletionDate,
  deletionReference,
  deletionResultText,
  newDeletionRequestId,
} from "../frontend/deletions-model.js";
import {
  advanceRoleRevision,
  managedServerMemberCount,
  managedServerRoleLabel,
  managedServerRows,
  rankedManagedServerPage,
} from "../frontend/enrollment-model.js";
import { formatCount, formatDelta, formatExact } from "../frontend/format-numbers.js";
import {
  USAGE_HEALTH,
  thresholdMB,
  usageAge,
  usageAgeMs,
  usageFacts,
  usageLimits,
  usageMB,
  usageTitle,
} from "../frontend/usage-model.js";
import {
  platformActions,
  platformMemberStatus,
  platformRankings,
  platformRows,
  sharePercentText,
} from "../frontend/platform-model.js";
import {
  clipEmbedText,
  renderEmbedText,
  templateEmbedPreview,
} from "../frontend/template-preview.js";
import {
  CLEANUP_VARIABLE_NAMES,
  TEMPLATE_RENDERING_NOTES,
  TEMPLATE_VARIABLES,
  templateEventVariables,
} from "../frontend/template-variables.js";
import {
  WORKSPACE_HUBS,
  actionCanCancelFor,
  actionCancelLabel,
  actionCancelNeedsConfirm,
  actionIsLogChannel,
  actionReconcileDelays,
  canQuickSwitchRuleFor,
  hubForTab,
  isGuildTab,
  quickRuleState,
  runningNetShape,
  setupProgress,
  tabAccess,
  toTrendPoints,
  workspaceNavigation,
  workspaceRoleBadgeFor,
  workspaceStatusFor,
} from "../frontend/workspace-model.js";
import { applyConfigMutationPatch, applySpamListPatch } from "../frontend/config-patch.js";
import {
  READ_CACHE_ENTRIES,
  READ_CACHE_PREFIX,
  READ_CACHE_STORAGE_LIMIT,
  createReadCache,
  isReadObject,
  readAccessFailed,
  setSessionItemWithReadCacheFallback,
  storedReadKeys,
  validDisplayRead,
  waitForReadVisibility,
} from "../frontend/read-cache.js";
import {
  BANS_LIST,
  CASE_LIST,
  EVENTS_LIST,
  MEMBERS_LIST,
  WORKSPACE_LISTS,
  caseTimeline,
} from "../frontend/workspace-lists.js";
import {
  CASE_ACTIONS,
  banPerson,
  banPersonText,
  banReasonParts,
  caseAutomatic,
  caseCleanupState,
  caseEntry,
  casePersonText,
  caseSourceKind,
  evidenceSize,
  sniffImageType,
} from "../frontend/case-format.js";
import {
  commandFormError,
  commandDoesRows,
  commandSummaryText,
  deleteDaysLabel,
  planStepFor,
} from "../frontend/command-model.js";
import { previewInline, previewMarkdown } from "../frontend/markdown-preview.js";
import {
  banReceiptText,
  botActionOutcomeText,
  formatMemberDirectoryBadge,
  memberDuration,
  memberGapCause,
  memberInstant,
  memberPageLabel,
  memberSyncStatusLabel,
  memberTime,
} from "../frontend/members-model.js";
import {
  CHANNEL_REPLY_DEFAULT,
  MEDIA_RULE_PRESET,
  ONBOARDING_TRAP_RULE,
  automodLogSamples,
  buildCustomRuleSaveBody,
  canonicalEqual,
  canonicalRuleExemptions,
  describeRuleActions,
  isCustomRuleId,
  newCustomRuleDraft,
  newMediaRuleDraft,
  ruleParamRows,
  setSpamRuleMode,
  spamConfigured,
  spamRuleBan,
} from "../frontend/rule-model.js";
import {
  cpuPercent,
  cpuScale,
  formatBytes,
  formatDuration,
  formatMemoryMiB,
  formatRate,
  formatResourcePercent,
  memoryLimitBytes,
  resourceFreshness,
} from "../frontend/resource-format.js";
import { parseLogFilterId, parseSnowflake, splitIds } from "../frontend/snowflake.js";

test("api-client builds API and cross-origin auth URLs cleanly", () => {
  assert.equal(apiBase({ JMODGUARD_API_BASE: "" }), "");
  assert.equal(apiBase({ JMODGUARD_API_BASE: "https://api.example.test///" }), "https://api.example.test//");
  assert.equal(apiBase({ JMODGUARD_API_BASE: "https://api.example.test/" }), "https://api.example.test");
  assert.equal(apiUrl("/api/me", { JMODGUARD_API_BASE: "https://api.example.test/" }), "https://api.example.test/api/me");
  assert.equal(apiUrl("/api/me", { JMODGUARD_API_BASE: "" }), "/api/me");

  assert.equal(authUrl("/login", { JMODGUARD_API_BASE: "", location: { origin: "https://ui.example.test" } }), "/login");
  assert.equal(
    authUrl("/login", { JMODGUARD_API_BASE: "https://api.example.test/", location: { origin: "https://ui.example.test" } }),
    "https://api.example.test/login?return_to=https%3A%2F%2Fui.example.test",
  );
});

test("api-client classifies auth, rate-limit, warmup, and origin failures deterministically", () => {
  assert.equal(isUnauthenticated(apiError("nope", 401)), true);
  assert.equal(isUnauthenticated(Object.assign(apiError("lost", 400), { code: "auth_lost" })), true);
  assert.equal(isUnauthenticated(apiError("session expired", 400)), true);
  assert.equal(isUnauthenticated(apiError("deletion reference 401 failed", 500)), false);
  assert.equal(isUnauthenticated(null), false);

  assert.equal(apiErrorStatus(apiError("conflict", 409)), 409);
  assert.equal(apiErrorStatus(apiError("no status")), null);
  assert.equal(apiErrorStatus("nope"), null);
  assert.equal(apiErrorCode(Object.assign(apiError("dup", 409), { code: "deletion_duplicate" })), "deletion_duplicate");
  assert.equal(apiErrorCode(apiError("plain", 400)), null);
  assert.equal(apiErrorRetryAfterMs(apiError("slow", 429, 1500)), 1500);
  assert.equal(apiErrorRetryAfterMs(apiError("slow", 500)), 0);
  assert.equal(apiErrorMessage(apiError("session expired", 401)), "session expired");
  assert.equal(apiErrorMessage(apiError("", 500)), "");
  assert.equal(apiErrorMessage(null), null);
  assert.equal(isDiscordRateLimited(apiError("slow down", 429)), true);
  assert.equal(isDiscordRateLimited(Object.assign(apiError("slow down", 503), { code: "discord_rate_limited" })), true);
  assert.equal(isDiscordRateLimited(apiError("slow down", 503)), false);

  assert.equal(isApiWarmup(apiError("not ready", 503)), true);
  assert.equal(isApiWarmup(apiError("HTTP 503", 503)), false);
  assert.equal(isOriginStarting(apiError("HTTP 502", 502)), true);
  assert.equal(isOriginStarting(apiError("Failed to fetch")), true);
  assert.equal(isOriginStarting(apiError("slow down", 429)), false);
  assert.match(originGaveUpMessage(apiError("not ready", 503)), /migrate=true/);
  assert.match(originGaveUpMessage(apiError("HTTP 502", 502)), /Pull Zone OriginUrl/);

  assert.equal(parseRetryAfterMs("12"), 12000);
  assert.equal(parseRetryAfterMs("999", 30), 30000);
  assert.equal(parseRetryAfterMs("-5"), 0);
  assert.equal(parseRetryAfterMs("abc"), 0);
});

test("api-client canonicalizes save bodies, scopes enrollment headers, and classifies save/job states", () => {
  assert.deepEqual(
    JSON.stringify(canonicalSaveBody({ b: 1, a: { z: 2, y: [3, { d: 4, c: 5 }] } })),
    JSON.stringify({ a: { y: [3, { c: 5, d: 4 }], z: 2 }, b: 1 }),
  );

  assert.equal(pageEnrollmentFor("/api/guilds/123/rules", "GET", "123", "enr-1"), "enr-1");
  assert.equal(pageEnrollmentFor("/api/guilds/123/settings", "GET", "123", "enr-1"), null);
  assert.equal(pageEnrollmentFor("/api/guilds/123/settings", "PUT", "123", "enr-1"), "enr-1");
  assert.equal(pageEnrollmentFor("/api/guilds/999/rules", "GET", "123", "enr-1"), null);
  assert.equal(pageEnrollmentFor("/api/guilds/0/rules", "POST", "0", "enr-1"), null);

  assert.equal(saveFailureState({ code: "save_expired" }), "expired");
  assert.equal(saveFailureState({ code: "save_unknown" }), "unknown");
  assert.equal(saveFailureState({ code: "save_pending" }), "pending");
  assert.equal(saveFailureState(new Error("boom")), "unresolved");

  assert.equal(botActionPhase({ state: "pending" }), "active");
  assert.equal(botActionPhase({ state: "claimed" }), "active");
  assert.equal(botActionPhase({ state: "running" }), "active");
  assert.equal(botActionPhase({ state: "succeeded" }), "succeeded");
  assert.equal(botActionPhase({ state: "failed" }), "terminal");
  assert.equal(botActionPhase({ state: "uncertain" }), "terminal");
  assert.equal(botActionPhase({ state: "mystery" }), "invalid");
  assert.equal(botActionPhase(null), "invalid");
});

test("snowflake parses raw IDs, mentions, channel URLs, and comma-separated lists", () => {
  assert.equal(parseSnowflake(" 1234567890 "), "1234567890");
  assert.equal(parseSnowflake("<@!987654321>"), "987654321");
  assert.equal(parseSnowflake("<#555666777>"), "555666777");
  assert.equal(parseSnowflake("<@&444333222>"), "444333222");
  assert.equal(parseSnowflake("https://discord.com/channels/111/222333"), "222333");
  assert.equal(parseSnowflake("not-an-id"), "");

  assert.equal(parseLogFilterId("<@!123>", "user"), "123");
  assert.equal(parseLogFilterId("<#123>", "user"), "");
  assert.equal(parseLogFilterId("https://ptb.discord.com/channels/1/999/", "channel"), "999");
  assert.equal(parseLogFilterId("0000", "user"), "");

  assert.deepEqual(splitIds("111, <@222>, https://discord.com/channels/1/333 , "), ["111", "222", "333"]);
  assert.throws(() => splitIds("111, nope"), /Enter Discord IDs/);
});

test("resource-format computes scaling, freshness and memory units", () => {
  assert.equal(formatBytes(null), null);
  assert.equal(formatBytes(512), "512 B");
  assert.equal(formatBytes(2_500_000), "2.5 MB");
  assert.equal(formatRate(0), "0");
  assert.equal(formatRate(1234.4), "1,234");
  assert.equal(formatRate(12.34), "12.3");
  assert.equal(formatRate(1.234), "1.23");
  assert.equal(formatDuration(-1), null);
  assert.equal(formatDuration(45_000), "45 s");
  assert.equal(formatDuration(90 * 60_000), "1 h 30 min");
  assert.equal(formatDuration(50 * 3600_000), "2 d 2 h");

  assert.deepEqual(cpuScale({ Millicores: 2000 }), { divisor: 2, of: "of 2.00 CPU limit", max: 100 });
  assert.deepEqual(cpuScale("Unlimited"), { divisor: 1, of: "of one CPU (no CPU limit)", max: null });
  assert.equal(cpuPercent(250, 2), 12.5);
  assert.equal(cpuPercent(null, 2), null);
  assert.equal(formatResourcePercent(null), "—");
  assert.equal(formatResourcePercent(12.5), "12.5%");
  assert.equal(memoryLimitBytes({ limit: { Bytes: 4096 } }), 4096);
  assert.equal(memoryLimitBytes({ limit: "Unlimited" }), null);

  assert.equal(resourceFreshness(null, 1000, 1500), "unavailable");
  assert.equal(
    resourceFreshness({ availability: "available", age_ms: 1000, stale_after_ms: 5000 }, 10000, 12000),
    "fresh",
  );
  assert.equal(
    resourceFreshness({ availability: "available", age_ms: 4000, stale_after_ms: 5000 }, 10000, 12000),
    "stale",
  );

  assert.equal(formatMemoryMiB(1024), "<0.01 MiB");
  assert.equal(formatMemoryMiB(2 * 1024 * 1024), "2 MiB");
});

test("deletions-model generates requester summaries without leaking private identifiers", () => {
  const id = newDeletionRequestId({ randomUUID: () => "ab401cde-1234-4567-89ab-0123456789ab" });
  assert.equal(id, "ab401cde1234456789ab0123456789ab");
  assert.equal(deletionReference(id), "AB401CDE");
  assert.equal(deletionDate(null), "an unknown date");

  const summary = deletionResultText(
    {
      request_id: id,
      completed_at_ms: Date.UTC(2026, 4, 15),
      result: { directory_entries: 2, cases_redacted: 1, retained_active_bans: 1 },
    },
    "Example Guild",
  );
  assert.match(summary, /reference AB401CDE/);
  assert.match(summary, /2 member-directory entries, 1 moderation cases edited/);
  assert.match(summary, /An active ban keeps only your Discord ID/);

  const banOnly = deletionResultText(
    {
      request_id: id,
      completed_at_ms: null,
      result: { retained_active_bans: 1 },
    },
    "Example Guild",
  );
  assert.match(banOnly, /Apart from the active ban described below/);
  assert.match(banOnly, /an unknown date/);
});

test("format-numbers formats exact, compact counts, and period deltas", () => {
  assert.equal(formatExact(-1234567), "\u22121,234,567");
  assert.equal(formatCount(9999), "9,999");
  assert.equal(formatCount(10417), "10.4k");
  assert.equal(formatCount(2e12), "2T");
  assert.equal(formatDelta(5, null), null);
  assert.deepEqual(formatDelta(2e6, 1e6), {
    diff: 1e6,
    text: "+1M",
    exact: "up 1,000,000",
    direction: "up",
  });
  assert.deepEqual(formatDelta(5, 5), {
    diff: 0,
    text: "±0",
    exact: "no change",
    direction: "flat",
  });
});

test("usage-model formats limits, ages, titles, and omits unmeasured facts", () => {
  const nowMs = 1_740_000_000_000;
  assert.equal(usageMB(null), null);
  assert.equal(usageMB(12_500_000), "12.50 MB");
  assert.equal(thresholdMB(700_000_000), "700 MB");
  assert.equal(usageAge(Math.floor(nowMs / 1000) - 30, nowMs), "just now");
  assert.equal(usageAge(Math.floor(nowMs / 1000) - 180, nowMs), "3 min ago");
  assert.equal(usageAgeMs(nowMs - 7_200_000, nowMs), "2 h ago");

  assert.equal(usageTitle({ kind: "core" }), "Core database");
  assert.equal(usageTitle({ kind: "guild", policy: { kind: "dedicated", guild_id: "123" } }), "Guild database · 123");
  assert.equal(usageTitle({ kind: "guild" }), "Shared guild database");

  const db = {
    id: "core",
    kind: "core",
    role: "primary",
    availability: "available",
    headroom_bytes: null,
    measurement: { source: "sqlite_pragma", error_code: "timeout" },
    usage: { allocated_bytes: 50_000_000, breakdown_quality: "estimated", snapshot_logical_bytes: 5_000_000 },
  };
  const limits = usageLimits(db);
  assert.equal(limits.limit, 1_000_000_000);
  const facts = usageFacts(db, USAGE_HEALTH.normal, limits, nowMs);
  const knownMap = Object.fromEntries(facts);
  assert.equal(knownMap["Measurement source"], undefined);
  assert.equal(knownMap.Measurement, "Timed out");
  assert.equal(knownMap["Snapshot payload estimate"], "5.00 MB");
  assert.equal(knownMap["Headroom to hard limit"], undefined);
  assert.equal(knownMap.Indexes, undefined);
});

test("platform-model computes member status, row coverage, shares, and rankings", () => {
  assert.equal(platformMemberStatus(null), "Member totals are unavailable.");
  assert.match(
    platformMemberStatus({ status: "partial", guilds_unavailable: 1, guilds_counted: 2, servers: 3, guilds_incomplete: 1 }),
    /2 of 3 servers.*1 counted server has incomplete/,
  );
  assert.equal(platformActions({ automod: 3, mod_actions: 4 }), 7);
  assert.equal(sharePercentText(1, 0), "0%");
  assert.equal(sharePercentText(1, 3), "33%");
  assert.equal(sharePercentText(1, 20), "5%");

  const rows = platformRows(
    {
      guilds: [
        { guild_id: "1", name: "Alpha", active: true, automod: 4, mod_actions: 1, warns: 2, previous: { automod: 1, mod_actions: 0 } },
        { guild_id: "2", name: "Beta", active: true, automod: 0, mod_actions: 0, warns: 0, previous: { automod: 2, mod_actions: 0 } },
      ],
    },
    { by_guild: { "1": { current: 100, coverage: "complete" } } },
    false,
    new Set(["1", "2"]),
  );
  assert.equal(rows[0]?.coverage, null);
  assert.equal(rows[1]?.coverage, "unavailable");
  const rankings = platformRankings(rows, { warns: 2 });
  assert.equal(rankings.most[0]?.key, "1");
  assert.equal(rankings.least[0]?.key, "2");
  assert.equal(rankings.movers[0]?.text, "+4");
  assert.equal(rankings.share("warns")[0]?.text, "100%");
});

test("template-preview clips emoji safely and renders custom and shipped embeds", () => {
  assert.equal(clipEmbedText("\u{1F9D1}\u200d\u2696\ufe0f Moderator", 4), "…");
  assert.equal(clipEmbedText("abc", 3), "abc");
  assert.equal(renderEmbedText("Hello {user} {missing}", { user: "Alice" }, 64), "Hello Alice {missing}");

  const preview = templateEmbedPreview(
    {
      shipped: "Member banned\n\n**Reason:** {reason}",
      embed_style: { title: "Member banned", color: 0xffb347, action_colors: { ban: 0xff6666 } },
      preview_emoji: { title: "🔨", labels: { Reason: "📝" } },
    },
    "Member banned\n\n**Reason:** {reason}",
    { action: "ban", reason: "spam" },
  );
  assert.equal(preview.color, 0xff6666);
  assert.equal(preview.title, "🔨 Member banned");
  assert.deepEqual(preview.fields, [{ name: "📝 Reason", value: "spam" }]);
});

test("case-format classifies cases, sniffs evidence signatures, and formats bans", () => {
  assert.equal(caseCleanupState(true), "pending");
  assert.equal(caseCleanupState(false), "complete");
  assert.equal(caseEntry(CASE_ACTIONS, "ban")?.label, "Ban");
  assert.equal(caseEntry(CASE_ACTIONS, "constructor"), null);
  assert.equal(casePersonText("42", { "42": { display_name: "Alice" } }), "Alice");
  assert.equal(casePersonText("42", {}), "user 42");
  assert.equal(caseSourceKind({ application: {} }), "application");
  assert.equal(caseAutomatic(null, "application"), true);
  assert.equal(caseAutomatic("99", "application"), false);

  assert.equal(sniffImageType(new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d])), "image/png");
  assert.equal(sniffImageType(new Uint8Array([0xff, 0xd8, 0xff, 0xe0])), "image/jpeg");
  assert.equal(sniffImageType(new Uint8Array([0x47, 0x49, 0x46, 0x38])), "image/gif");
  assert.equal(
    sniffImageType(new Uint8Array([0x52, 0x49, 0x46, 0x46, 0, 0, 0, 0, 0x57, 0x45, 0x42, 0x50])),
    "image/webp",
  );
  assert.equal(sniffImageType(new Uint8Array([0x00, 0x01, 0x02, 0x03])), null);
  assert.equal(evidenceSize(512), "1 KB");
  assert.equal(evidenceSize(2 * 1024 * 1024), "2.0 MB");
  assert.equal(evidenceSize(0), "");

  assert.deepEqual(banReasonParts("[automod:spam] flooding"), {
    rule: "spam",
    text: "flooding",
    placeholder: null,
  });
  assert.deepEqual(banReasonParts("No reason provided"), {
    rule: null,
    text: "",
    placeholder: "No reason given",
  });
  assert.equal(banPersonText(banPerson("123", "alice", "Alice", {})), "Alice (@alice)");
  assert.equal(banPersonText(banPerson("123", null, null, {})), "user 123");
});

test("rule-model builds drafts, validates spam rules, and formats plain-language summaries", () => {
  const custom = newCustomRuleDraft();
  assert.equal(isCustomRuleId(custom.rule_id), true);
  assert.equal(isCustomRuleId("custom:short"), false);
  assert.equal(isCustomRuleId("invite"), false);
  assert.deepEqual(
    { ...custom, rule_id: "custom:0123456789abcdef" },
    {
      rule_id: "custom:0123456789abcdef",
      name: "Custom rule",
      description: "",
      effective: {
        name: "Custom rule",
        description: "",
        enabled: true,
        dry_run: true,
        params: { kind: "pattern", pattern: "" },
        actions: [{ at: 1, action: "delete", duration_minutes: 0, delete_days: 0, reason: "" }],
        whitelist_roles: [],
        whitelist_channels: [],
        whitelist_users: [],
        skip_moderators: false,
        include_channels: [],
        log_automod: true,
        open_case: true,
      },
      guild_override: null,
      global: null,
    },
  );

  const media = newMediaRuleDraft();
  assert.equal(isCustomRuleId(media.rule_id), true);
  assert.deepEqual(
    { ...media, rule_id: "custom:0123456789abcdef" },
    {
      rule_id: "custom:0123456789abcdef",
      name: "No links or media",
      description: "Delete links and media in selected channels.",
      effective: {
        name: "No links or media",
        description: "Delete links and media in selected channels.",
        enabled: false,
        dry_run: true,
        params: {
          kind: "channel_content",
          preset: MEDIA_RULE_PRESET,
          links: true,
          attachments: true,
          gifs: true,
          stickers: true,
          channel_reply: { ...CHANNEL_REPLY_DEFAULT },
        },
        actions: [{ at: 1, action: "delete" }, { at: 1, action: "log" }],
        whitelist_roles: [],
        whitelist_channels: [],
        whitelist_users: [],
        skip_moderators: true,
        include_channels: [],
        log_automod: false,
        open_case: false,
      },
      guild_override: null,
      global: null,
    },
  );

  const savedMedia = buildCustomRuleSaveBody(
    {
      ...media.effective,
      enabled: true,
      include_channels: [],
      actions: [{ at: 1, action: "channel_reply" }],
      params: { kind: "channel_content", preset: MEDIA_RULE_PRESET },
    },
    true,
  );
  assert.equal(savedMedia.dry_run, true);
  assert.equal(savedMedia.enabled, false);
  assert.deepEqual(savedMedia.params?.channel_reply, CHANNEL_REPLY_DEFAULT);

  assert.equal(canonicalEqual({ b: 2, a: [1, 2] }, { a: [1, 2], b: 2 }), true);
  assert.deepEqual(
    canonicalRuleExemptions({
      whitelist_roles: ["2", "1", "2"],
      whitelist_channels: [],
      whitelist_users: [],
      include_channels: ["9"],
      skip_moderators: true,
    }),
    {
      whitelist_roles: ["1", "2"],
      whitelist_channels: [],
      whitelist_users: [],
      include_channels: ["9"],
      skip_moderators: true,
    },
  );

  /** @type {import("../frontend/rule-model.js").RuleConfig} */
  const spamRuleObj = { actions: [{ at: 1, action: "ban", purge_last_hour: true }] };
  setSpamRuleMode(
    spamRuleObj,
    "attachment_flood",
    true,
    (k) => (k === "min_channels" ? 3 : k === "min_attachments" ? 2 : 60),
    spamRuleBan(spamRuleObj),
  );
  assert.equal(spamConfigured("attachment_flood", spamRuleObj), true);
  assert.equal(
    describeRuleActions({
      actions: [
        { at: 1, action: "warn" },
        { at: 3, action: "timeout", duration_minutes: 10 },
      ],
    }),
    "Strike 1: Warn · Strike 3: Timeout 10 min",
  );
  assert.deepEqual(spamRuleObj.actions?.map((a) => [a.at, a.action, a.purge_last_hour, a.reason]), [[1, "delete", undefined, "spam match"], [1, "ban", true, "spam match"]]);

  // Every trigger setting a rule can store reads as a labelled value, never as JSON.
  /** @param {import("../frontend/rule-model.js").RuleParams} params */
  const settings = (params) => ruleParamRows(params).map(({ label, text, roleIds }) => `${label} = ${roleIds ? `@${roleIds.join(" @")}` : text}`);
  assert.deepEqual(settings(spamRuleObj.params ?? {}),
    ["Matches = Identical images", "Window (seconds) = 60", "Common distinct images per message = 2", "Distinct channels = 3"]);
  assert.deepEqual(settings(newMediaRuleDraft().effective.params ?? {}), ["Type = Channel content", "Preset = No links or media", "Links = On", "Attachments and images = On",
    "GIF picker links = On", "Stickers = On", `Channel reply: text = ${CHANNEL_REPLY_DEFAULT.template}`, "Channel reply: delete after (seconds) = 10"]);
  assert.deepEqual(settings({ kind: "honeypot_role", role_id: "20" }), ["Type = Honeypot role", "Honeypot role = @20"]);
  assert.deepEqual(settings({ remove_role_ids: ["22", "21"], role_id: null, join_window_minutes: 0 }),
    ["Trap role = (not set)", "Join window (minutes) = 0", "Roles to remove before kicking = @22 @21"]);
  assert.deepEqual(settings({ operator_key: { deep: [1, { on: true }] }, allowlist_guilds: [], window_secs: "5", allowlist_codes: ["None"], words: [{ toString: 1 }], role_id: [{ toString: 1 }] }),
    ["Window (seconds) = “5”", "Allowed invite codes = None", "Allowed servers (old setting, not used) = (none)", "Words = ToString: 1", "Trap role = ToString: 1", "Operator key: Deep = 1, On: On"], "legacy, unknown and mistyped settings still show");

  // Automod log samples repeat what the bot's emitters write for the rule's own name, mode and first step.
  /** @param {string} rule_id @param {import("../frontend/rule-model.js").RuleConfig} effective */
  const logged = (rule_id, effective) =>
    automodLogSamples({ rule_id, effective: { name: "My rule", enabled: true, ...effective } })
      .map((vars) => [vars.rule, vars.action, vars.reason, vars.channel].join(" | "));
  const imageReason = "Verified identical image bytes: at least 2 common distinct images across 3 channels in 1m | #general";
  const spamTest = structuredClone(spamRuleObj);
  setSpamRuleMode(spamTest, "attachment_flood", false, (k) => Number(spamRuleObj.params?.[k]), spamRuleBan(spamRuleObj));
  const ladder = [{ at: 4, action: "ban", reason: "Last" }, { at: 2, action: "warn", reason: "{user} in {source_channel_id} at strike {strikes}" }];
  const trap = { params: { remove_role_ids: ["7"], cleanup_window_minutes: 5 }, actions: [{ action: "kick", reason: "Bot" }] };
  const steps = [{ action: "delete", reason: "Gone" }, { action: "ban", delete_days: 1, reason: "Out" }];
  assert.deepEqual([
    ["attachment_flood", spamRuleObj], ["attachment_flood", spamTest],
    ["badword", { actions: ladder }], ["badword", { actions: ladder, dry_run: true }], ["badword", { actions: ladder, enabled: false }],
    ["onboarding_bot_trap", trap], ["onboarding_bot_trap", { ...trap, dry_run: true }],
    [custom.rule_id, { actions: steps }], [custom.rule_id, { actions: steps, dry_run: true }], [custom.rule_id, { actions: steps, log_automod: false }],
    [custom.rule_id, { actions: [...steps, { action: "log", reason: "Noted" }], log_automod: false }],
  ].map(([id, rule]) => logged(id, rule)), [
    [`Exact image spam | ban Succeeded, deleted 3 messages | ${imageReason}`], [`Exact image spam test | log only; no punishment | ${imageReason}`],
    ["My rule | warn | Alice in 987654321098765430 at strike 2 | "], ["My rule | [DRY RUN] would warn: {user} in {source_channel_id} at strike {strikes} | Alice in 987654321098765430 at strike 2 | "], [],
    ["My rule | roles removed (1), unconfirmed or skipped (0); kick, tracked messages deleted (3) | Bot | "],
    ["My rule | [DRY RUN] would attempt to remove selected roles, then would kick: Bot and would clean tracked messages from the last 5 minutes | Bot | "],
    ["My rule | delete | Gone | ", "My rule | ban, deleted 3 tracked messages | Out | "], ["My rule | [DRY RUN] would delete: Gone, ban: Out | Out | "], [],
    ["My rule | delete (succeeded), ban (succeeded) | delete: Gone; ban: Out; log: Noted | "],
  ]);
});

test("command-model validates forms, projects plan steps, and formats command summaries", () => {
  assert.equal(deleteDaysLabel(0), "Keep messages");
  assert.equal(deleteDaysLabel(1), "Delete 1 day");
  assert.equal(deleteDaysLabel(3), "Delete 3 days");

  assert.deepEqual(
    commandDoesRows({
      behavior: { kind: "plan", params: { steps: [{ type: "add_role", role_id: "7" }, { type: "wait", secs: 5 }] } },
    }),
    [{ label: "1. Add role", ids: ["7"], empty: "Not set" }, { label: "2. Wait", text: "5s" }],
  );

  assert.deepEqual(planStepFor("timeout", { minutes: 0 }), { type: "timeout", minutes: 60 });
  assert.deepEqual(planStepFor("timeout", { minutes: 15 }), { type: "timeout", minutes: 15 });
  assert.deepEqual(planStepFor("log", { template: "ok" }), { type: "log", event: "plan_executed", template: "ok" });

  assert.equal(
    commandSummaryText(
      {
        name: "ban",
        usage: "!ban <user> [reason]",
        response: "Banned {target}",
        permission: "mod",
        enabled: true,
        cooldown_secs: 5,
        log_event: "member_ban",
        roles: [],
        grant_roles: ["10"],
        channels: [],
        behavior: { kind: "ban", params: { delete_days: 1 } },
      },
      { roles: [] },
      "!",
    ),
    "!ban <user> [reason]: bans the target, deletes 1 day of messages and replies “Banned {target}”. Mods and up or 1 allowed role, 5s cooldown. Logs Member ban.",
  );

  assert.equal(
    commandFormError({
      cooldown_secs: -1,
      roles: [],
      grant_roles: [],
      channels: [],
    }),
    "Cooldown must be a whole number of seconds.",
  );
  assert.equal(
    commandFormError({
      cooldown_secs: 0,
      roles: [],
      grant_roles: [],
      channels: [],
      behavior: { kind: "plan", params: { steps: [{ type: "add_role", role_id: "" }] } },
    }),
    "Step 1: choose a role.",
  );
  assert.equal(
    commandFormError({
      cooldown_secs: 0,
      roles: [],
      grant_roles: [],
      channels: [],
      behavior: { kind: "ban", params: { delete_days: 1 } },
    }),
    null,
  );
});

test("markdown-preview renders headings, fences, links, spoilers, and keeps unsafe links literal", () => {
  /** @type {import("../frontend/markdown-preview.js").ElementFactory} */
  const h = (tag, props, ...children) => ({ tag, props: props ?? null, children });
  const inline = previewInline("**bold** `code` [ok](https://example.test) [bad](javascript:alert(1)) ||secret||", h);
  assert.deepEqual(
    inline.map((node) => (typeof node === "string" ? node : /** @type {{ tag: string }} */ (node).tag)),
    ["strong", " ", "code", " ", "a", " [bad](javascript:alert(1)) ", "details"],
  );
  const blocks = previewMarkdown("# Heading\n> quote\n```js\nconst x = 1;\n```\n1. first\n2. second", h);
  assert.deepEqual(
    blocks.map((node) => /** @type {{ tag: string }} */ (node).tag),
    ["h1", "blockquote", "pre", "ol"],
  );
});

test("administration-model classifies pending updates, active upgrade phases, and backup formats", () => {
  assert.equal(isActiveUpgradePhase(null), false);
  assert.equal(isActiveUpgradePhase("complete"), false);
  assert.equal(isActiveUpgradePhase("aborted"), false);
  assert.equal(isActiveUpgradePhase("starting_bot"), true);
  assert.equal(isActiveUpgradePhase("future_phase"), true);

  const releaseA = { release_id: "v1.0.0", source_sha: "a".repeat(40), digest: `sha256:${"a".repeat(64)}`, published_at: "2026-01-01T00:00:00Z" };
  const releaseB = { release_id: "v1.0.1", source_sha: "b".repeat(40), digest: `sha256:${"b".repeat(64)}`, published_at: "2026-01-02T00:00:00Z" };

  assert.equal(
    applicationPending({ component: "webui", channel: "stable", cadence: "off", state: "failed", desired: releaseB, installed: releaseA }),
    false,
  );
  assert.equal(
    applicationPending({ component: "api", channel: "stable", cadence: "off", state: "failed", desired: releaseB, installed: releaseA }),
    true,
  );
  assert.equal(
    componentPending({
      component: "api",
      channel: "stable",
      cadence: "off",
      state: "idle",
      desired: releaseA,
      installed: releaseA,
      desired_launcher: releaseB,
      installed_launcher: releaseA,
    }),
    true,
  );
  assert.equal(releaseText(null), "No checked candidate");
  assert.equal(releaseText(releaseA), `v1.0.0 · ${"a".repeat(40)} · 2026-01-01T00:00:00Z`);

  assert.equal(formatBackupBytes(null), "unknown");
  assert.equal(formatBackupBytes(512), "512 B");
  assert.equal(formatBackupBytes(2048), "2.0 KiB");
  assert.equal(formatBackupBytes(5 * 1024 * 1024), "5.0 MiB");
  assert.equal(formatBackupBytes(2 * 1024 * 1024 * 1024), "2.00 GiB");

  assert.equal(shortChecksum(null), "—");
  assert.equal(shortChecksum("short"), "short");
  assert.equal(shortChecksum("0123456789abcdef0123"), "0123456789ab…");

  const nowMs = 1_800_000_000 * 1000;
  assert.equal(formatAge(null, nowMs), "unknown");
  assert.equal(formatAge(1_800_000_000 - 30, nowMs), "just now");
  assert.equal(formatAge(1_800_000_000 - 180, nowMs), "3 minutes ago");
  assert.equal(formatAge(1_800_000_000 - 7200, nowMs), "2 hours ago");
  assert.equal(formatAge(1_800_000_000 - 172800, nowMs), "2 days ago");
  assert.equal(formatUptime(null, nowMs), "unknown");
  assert.equal(formatUptime(1_800_000_000 - 94418, nowMs), "1d 2h 13m 38s");
});

test("members-model formats coverage badges, gap causes, durations, paging, and ban receipts", () => {
  assert.equal(memberGapCause("bot restarted", " at noon"), "The bot was offline or reconnected at noon (planned bot restart)");
  assert.equal(memberGapCause("db timeout", ""), "The bot could not save a member or ban change (db timeout)");
  assert.equal(memberGapCause(null, ""), "The bot recorded a coverage gap");

  assert.equal(memberInstant(""), null);
  assert.equal(memberInstant("not-a-date"), null);
  assert.equal(memberInstant("1740000000000")?.getTime(), 1740000000000);
  assert.equal(memberTime(null), "Unknown");

  assert.equal(memberDuration(10_000), "under 1 min");
  assert.equal(memberDuration(15 * 60_000), "15 min");
  assert.equal(memberDuration(90 * 60_000), "1 h 30 min");
  assert.equal(memberDuration(120 * 60_000), "2 h");

  assert.equal(memberPageLabel(1, 0, 0, 0), "No results");
  assert.equal(memberPageLabel(2, 50, 0, null), "Page 2 · no results");
  assert.equal(
    memberPageLabel(2, 50, 25, 100),
    `Page 2 · ${(51).toLocaleString()}–${(75).toLocaleString()} of ${(100).toLocaleString()}`,
  );
  assert.equal(memberSyncStatusLabel("running"), "Running");
  assert.equal(memberSyncStatusLabel(null), "Needs attention");
  assert.equal(memberSyncStatusLabel("legacy_state"), "legacy_state");

  const notStarted = formatMemberDirectoryBadge({ coverage: "not_started" }, "123", { canOpenImport: true });
  assert.deepEqual(notStarted, {
    label: "not imported",
    tone: "warn",
    title: "Open Members to check initial import availability.",
    importLink: "?list=members&guild=123",
  });
  const stalled = formatMemberDirectoryBadge({ coverage: "stalled" }, "123", { canOpenImport: true });
  assert.ok(stalled);
  assert.equal(stalled.importLink, null);
  assert.match(stalled.title, /Next attempt: not scheduled/);
  assert.equal(formatMemberDirectoryBadge({ coverage: "complete" }, "123"), null);

  assert.equal(botActionOutcomeText({ outcome: "cannot_ban_owner" }), "Refused: the server owner can't be banned.");
  assert.equal(botActionOutcomeText({ outcome: "custom_code" }), "custom_code");
  assert.equal(botActionOutcomeText({ outcome: null }), null);
  assert.equal(banReceiptText({ state: "pending", outcome: null }), "Queued. Waiting for the bot to pick it up…");
  assert.equal(banReceiptText({ state: "running", outcome: null }), "The bot is banning this user…");
  assert.equal(banReceiptText({ state: "succeeded", outcome: null }), "Banned in Discord.");
  assert.equal(banReceiptText({ state: "uncertain", outcome: null }), "The result is unknown. Check Discord.");
  assert.equal(banReceiptText({ state: "failed", outcome: "unknown_user" }), "Refused: Discord has no user with this ID.");
  assert.equal(banReceiptText({ state: "expired", outcome: null }), "Ban expired.");
});

test("audit-model formats audit text, sources, timestamps, and event summaries", () => {
  assert.equal(auditText("  spam  "), "spam");
  assert.equal(auditText("   "), null);
  assert.equal(auditText(42), "42");
  assert.equal(auditText(null), null);

  assert.equal(auditReason("Kicked", { reason: "flooding" }), "Kicked: flooding");
  assert.equal(auditReason("Kicked", {}), "Kicked: No reason given");
  assert.equal(auditReason("Banned", {}, "Reason unavailable"), "Banned: Reason unavailable");

  assert.equal(auditSource({ source: "discord" }), "via Discord");
  assert.equal(auditSource({ source: "webui" }), "via the Web UI");
  assert.equal(auditSource({ source: "api" }), null);

  assert.equal(auditTime("not-a-date"), null);
  const sampleIso = "2026-02-20T00:05:00Z";
  assert.equal(
    auditTime(sampleIso),
    new Date(sampleIso).toLocaleString(undefined, { month: "numeric", day: "numeric", hour: "numeric", minute: "2-digit" }),
  );

  assert.equal(auditEventSummary({ event_type: "unknown_event", data: "{}" }), null);
  assert.equal(auditEventSummary({ event_type: "member_join", data: "{invalid" }), null);
  assert.equal(auditEventSummary({ event_type: "member_join", data: "[1,2,3]" }), null);

  assert.deepEqual(
    auditEventSummary({
      event_type: "mod_action",
      data: JSON.stringify({ action: "timeout", reason: "cooling off", ban_id: 7 }),
    }),
    { text: "Timeout changed: cooling off · via command", banId: 7 },
  );
  assert.deepEqual(
    auditEventSummary({
      event_type: "mod_action",
      data: JSON.stringify({ action: "toString", reason: "proto guard" }),
    }),
    { text: "Moderation command: proto guard · via command", banId: null },
  );
  assert.deepEqual(
    auditEventSummary({
      event_type: "command_enabled",
      data: JSON.stringify({ command: "ban", enabled: false, scope: "global" }),
    }),
    { text: "Command ban turned off · for every server", banId: null },
  );
  assert.deepEqual(
    auditEventSummary({
      event_type: "command_enabled",
      data: JSON.stringify({ command: "warn", enabled: true, scope: "guild" }),
    }),
    { text: "Command warn turned on · for this server", banId: null },
  );
  assert.deepEqual(
    auditEventSummary({
      event_type: "plan_executed",
      data: JSON.stringify({ command: "raid", steps: 1 }),
    }),
    { text: "Ran command raid · 1 step", banId: null },
  );
  assert.deepEqual(
    auditEventSummary({
      event_type: "plan_executed",
      data: JSON.stringify({ command: "raid", steps: 3 }),
    }),
    { text: "Ran command raid · 3 steps", banId: null },
  );
  assert.deepEqual(
    auditEventSummary({
      event_type: "member_unban",
      data: JSON.stringify({ source: "webui", outcome: "already_unbanned" }),
    }),
    { text: "Unbanned · via the Web UI · Already unbanned", banId: null },
  );
  assert.deepEqual(
    auditEventSummary({
      event_type: "automod",
      data: JSON.stringify({ action: "warn", reason: "links", rule: "anti_invite" }),
    }),
    { text: "Automod warn action: links · Rule: anti_invite", banId: null },
  );
  assert.deepEqual(
    auditEventSummary({
      event_type: "timeout_add",
      data: JSON.stringify({ until: "invalid" }),
    }),
    { text: "Timed out", banId: null },
  );
});

test("costs-model formats USD estimates, CPU ranges, refresh states, and history rows", () => {
  assert.equal(bunnyUsd(null), "Not available");
  assert.equal(bunnyUsd(undefined), "Not available");
  assert.equal(bunnyUsd(Number.NaN), "Not available");
  assert.equal(bunnyUsd(-0.01), "Not available");
  assert.equal(bunnyUsd(0), "$0.00");
  assert.equal(bunnyUsd(0.004), "<$0.01");
  assert.equal(bunnyUsd(12.5), "$12.50");
  assert.equal(bunnyUsd(1234.567), "$1,234.57");

  assert.equal(bunnyCpuAverageText(null), "Not available");
  assert.equal(bunnyCpuAverageText({ min: 0.25, max: 0.25, sampled_at: "2026-02-20T00:00:00Z" }), "0.25");
  assert.equal(bunnyCpuAverageText({ min: 0.1, max: 1.5, sampled_at: "2026-02-20T00:00:00Z" }), "0.1–1.5");

  assert.equal(sumBunnyEstimates([]), null);
  assert.equal(sumBunnyEstimates([null, undefined, Number.NaN]), null);
  assert.equal(sumBunnyEstimates([1.25, null, 2.5, undefined]), 3.75);

  assert.equal(bunnyRefreshStatus({ status: "available", last_updated_secs: 100 }), null);
  assert.equal(
    bunnyRefreshStatus({ status: "partial", last_updated_secs: 100 }),
    "Some configured figures are unavailable",
  );
  assert.equal(
    bunnyRefreshStatus({ status: "unavailable", last_updated_secs: 100 }),
    "Not available · last successful figures shown",
  );
  assert.equal(bunnyRefreshStatus({ status: "unavailable", last_updated_secs: null }), "Not available");
  assert.equal(bunnyRefreshStatus(null), "Not available");

  assert.equal(
    bunnyUnavailableMessage("invalid_collector_configuration"),
    "Check the scoped statistics keys and resource IDs, then restart the API.",
  );
  assert.equal(
    bunnyUnavailableMessage("collector_start_failed"),
    "The Bunny statistics collector could not start. Check the API logs.",
  );
  assert.equal(
    bunnyUnavailableMessage("toString"),
    "Bunny statistics could not be read. Check the API logs.",
  );
  assert.equal(
    bunnyUnavailableMessage(null),
    "Bunny statistics could not be read. Check the API logs.",
  );

  const storageSpec = BUNNY_COST_SERVICES.filter(([key]) => key === "storage");
  const rows = bunnyHistoryRows(
    [
      {
        month: "2026-01",
        magic_containers: { usd: 4.5, partial: false, egress_rate_unknown: false },
        database: { usd: 1.25, partial: false, egress_rate_unknown: false, resource_changed: true },
        storage: { usd: null, partial: false, egress_rate_unknown: true },
        cdn: { usd: 0.003, partial: false, egress_rate_unknown: false },
      },
    ],
    BUNNY_COST_SERVICES,
    storageSpec,
  );
  assert.equal(rows.length, 1);
  const row = rows[0];
  assert.ok(row);
  assert.equal(row.month, "2026-01");
  assert.equal(Number((row.subtotal ?? 0).toFixed(3)), 5.753);
  assert.equal(row.unknown, true);
  assert.equal(row.parts.find((p) => p.key === "magic_containers")?.partial, true);
  assert.equal(row.parts.find((p) => p.key === "database")?.changed, true);
  assert.equal(row.parts.find((p) => p.key === "storage")?.display, "Unknown egress rate");
  assert.equal(row.parts.find((p) => p.key === "cdn")?.display, "<$0.01");
});

test("enrollment-model normalizes legacy rows, ranks managed servers, and advances role revisions", () => {
  assert.equal(managedServerRoleLabel("owner"), "Owner");
  assert.equal(managedServerRoleLabel("administrator"), "Administrator");
  assert.equal(managedServerRoleLabel("manage_server"), "Manage Server");
  assert.equal(managedServerRoleLabel("toString"), null);
  assert.equal(managedServerRoleLabel(null), null);

  assert.equal(managedServerMemberCount(0), 0);
  assert.equal(managedServerMemberCount(42), 42);
  assert.equal(managedServerMemberCount(-1), null);
  assert.equal(managedServerMemberCount(Number.NaN), null);
  assert.equal(managedServerMemberCount(null), null);

  // Legacy API fallback (no managed_servers array) derives rows from guilds + requests.
  const legacyRows = managedServerRows(
    {
      guilds: [
        { id: "1", name: "Alpha" },
        { id: "2", name: "Beta" },
        { id: "3", name: "Gamma" },
      ],
    },
    [
      {
        guild_id: "1",
        user_id: "9",
        request_id: "r1",
        guild_name: "Alpha",
        status: "active",
        needs_install: false,
        needs_admin_approval: false,
      },
      {
        guild_id: "2",
        user_id: "9",
        request_id: "r2",
        guild_name: "Beta",
        status: "pending",
        needs_install: false,
        needs_admin_approval: true,
      },
      {
        guild_id: "3",
        user_id: "9",
        request_id: "r3",
        guild_name: "Gamma",
        status: "denied",
        needs_install: false,
        needs_admin_approval: false,
      },
    ],
  );
  assert.deepEqual(
    legacyRows.map((row) => [row.id, row.status, row.can_request]),
    [
      ["1", "set_up", false],
      ["2", "pending", false],
      ["3", "not_enrolled", true],
    ],
  );

  // Ranking falls back from members -> actionable when no member counts are present,
  // and blocks new requests when unavailable_reservations > 0 without a grant.
  const noCountsProfile = {
    grant: null,
    admin_request: null,
    unavailable_reservations: 1,
    guilds: [],
    requests: [
      {
        guild_id: "10",
        user_id: "9",
        request_id: "r10",
        guild_name: "Zeta",
        status: "approved",
        needs_install: false,
        needs_admin_approval: false,
      },
      {
        guild_id: "20",
        user_id: "9",
        request_id: "r20",
        guild_name: "Alpha",
        status: "pending",
        needs_install: false,
        needs_admin_approval: true,
      },
    ],
    managed_servers: [
      { id: "30", name: "Candidate", status: "not_enrolled", can_request: true },
      { id: "20", name: "Alpha", status: "pending", can_request: false },
      { id: "10", name: "Zeta", status: "pending", can_request: false },
    ],
  };
  const rankedNoCounts = rankedManagedServerPage(noCountsProfile, false, "members");
  assert.equal(rankedNoCounts.hasMemberCounts, false);
  assert.equal(rankedNoCounts.effectiveSort, "actionable");
  assert.deepEqual(
    rankedNoCounts.entries.map((entry) => entry.guild.id),
    ["10", "20", "30"],
  );
  assert.equal(rankedNoCounts.entries[0]?.canFinish, true);
  assert.equal(rankedNoCounts.entries[0]?.status, "not_enrolled");
  assert.equal(rankedNoCounts.entries[1]?.detail, "Awaiting server admin approval");
  assert.equal(rankedNoCounts.entries[2]?.canRequest, false);

  // Errors preserve all server rows while disabling every interactive action flag.
  const errored = rankedManagedServerPage(noCountsProfile, true, "status");
  assert.deepEqual(
    errored.entries.map((entry) => entry.guild.id),
    ["20", "30", "10"],
  );
  assert.equal(errored.entries.every((e) => !e.canRequest && !e.canInstall && !e.canFinish && !e.canRemove), true);

  // advanceRoleRevision carries forward sibling only when its baseline matched previous.
  const revMatched = { access: "rev1", caseRemoval: "rev1" };
  advanceRoleRevision(revMatched, "access", "rev1", "rev2");
  assert.deepEqual(revMatched, { access: "rev2", caseRemoval: "rev2" });

  const revDiverged = { access: "rev1", caseRemoval: "rev0" };
  advanceRoleRevision(revDiverged, "caseRemoval", "rev0", "rev2");
  assert.deepEqual(revDiverged, { access: "rev1", caseRemoval: "rev2" });

  const revRecovered = { access: "rev1", caseRemoval: "rev1" };
  advanceRoleRevision(revRecovered, "caseRemoval", null, "rev2");
  assert.deepEqual(revRecovered, { access: "rev1", caseRemoval: "rev2" });
});

test("template-variables lists event variables, gap notes, and guards unknown/prototype keys", () => {
  assert.ok(TEMPLATE_VARIABLES.length >= 50);
  assert.ok(CLEANUP_VARIABLE_NAMES.includes("cleanup_action"));
  assert.ok(TEMPLATE_RENDERING_NOTES.length >= 5);

  const banVars = templateEventVariables("member_ban");
  assert.ok(banVars.some((v) => v.name === "guild" && v.gap === null));
  assert.ok(banVars.some((v) => v.name === "actor" && v.gap !== null && v.gap.includes("View Audit Log")));
  assert.ok(banVars.some((v) => v.name === "reason" && v.gap !== null && v.gap.includes("No reason provided")));

  const unknownVars = templateEventVariables("toString");
  assert.deepEqual(
    unknownVars.map((v) => v.name),
    ["guild", "time", "emoji"],
  );
  assert.equal(unknownVars.every((v) => v.gap === null), true);
});

test("workspace-model covers navigation hubs, rule quick-switch, analytics, and bot-action cancels", () => {
  const navTabs = workspaceNavigation.flatMap(([, items]) => items.map(([tab]) => tab));
  const hubTabs = WORKSPACE_HUBS.flatMap((hub) => hub.tabs);
  assert.deepEqual([...navTabs].sort(), [...hubTabs].sort());
  assert.equal(tabAccess.size, navTabs.length);
  assert.equal(hubForTab("cases"), "records");
  assert.equal(hubForTab("unknown-tab"), "command");
  assert.equal(isGuildTab("rules"), true);
  assert.equal(isGuildTab("deletions"), true);
  assert.equal(isGuildTab("resources"), false);
  assert.equal(isGuildTab(null), false);
  assert.ok(actionReconcileDelays.length >= 10);

  assert.equal(workspaceRoleBadgeFor({ preview: true, botOwner: true, access: "manage", systemAdmin: true }), "Preview");
  assert.equal(workspaceRoleBadgeFor({ preview: false, botOwner: true, access: "none", systemAdmin: false }), "Owner");
  assert.equal(workspaceRoleBadgeFor({ preview: false, botOwner: false, access: "settings", systemAdmin: false }), "Settings");
  assert.equal(workspaceRoleBadgeFor({ preview: false, botOwner: false, access: "none", systemAdmin: true }), "System admin");
  assert.equal(workspaceRoleBadgeFor({ preview: false, botOwner: false, access: "none", systemAdmin: false }), null);

  assert.equal(
    workspaceStatusFor({ activity: "idle", edits: "clean" }, { preview: true, access: "manage", canEditSettings: true, canBanMembers: true }),
    "Preview — changes disabled",
  );
  assert.equal(
    workspaceStatusFor({ activity: "idle", edits: "clean" }, { preview: false, access: "none", canEditSettings: false, canBanMembers: false }),
    "",
  );
  assert.equal(
    workspaceStatusFor({ activity: "idle", edits: "clean" }, { preview: false, access: "dashboard", canEditSettings: false, canBanMembers: true }),
    "Dashboard access",
  );
  assert.equal(
    workspaceStatusFor({ activity: "idle", edits: "clean" }, { preview: false, access: "dashboard", canEditSettings: false, canBanMembers: false }),
    "Read-only access",
  );
  assert.equal(
    workspaceStatusFor({ activity: "busy", edits: "dirty" }, { preview: false, access: "settings", canEditSettings: true, canBanMembers: false }),
    "Working…",
  );
  assert.equal(
    workspaceStatusFor({ activity: "idle", edits: "dirty" }, { preview: false, access: "settings", canEditSettings: true, canBanMembers: false }),
    "Unsaved changes",
  );

  assert.deepEqual(setupProgress(null), { rules: false, commands: false, logchannels: false });
  assert.deepEqual(
    setupProgress({
      rules: [{ effective: { enabled: true } }],
      commands: [{ effective: { enabled: true } }],
      log_channels: [{ effective: "0" }],
    }),
    { rules: true, commands: true, logchannels: false },
  );
  assert.deepEqual(
    setupProgress({
      rules: [{ effective: { enabled: true } }],
      commands: [{ effective: { enabled: true } }],
      log_channels: [{ effective: "123456789012345678" }],
    }),
    { rules: true, commands: true, logchannels: true },
  );

  assert.equal(quickRuleState({ rule_id: "badwords", effective: { enabled: false, dry_run: false } }), "off");
  assert.equal(quickRuleState({ rule_id: "badwords", effective: { enabled: true, dry_run: true } }), "dry");
  assert.equal(quickRuleState({ rule_id: "badwords", effective: { enabled: true, dry_run: false } }), "on");

  const editCtx = { canEditSettings: true, isPreview: false, canManageServer: false };
  assert.equal(
    canQuickSwitchRuleFor(
      { rule_id: ONBOARDING_TRAP_RULE, effective: { enabled: false, dry_run: true, params: { role_id: "1", remove_role_ids: ["2"] } } },
      "on",
      editCtx,
    ),
    false,
  );
  assert.equal(
    canQuickSwitchRuleFor(
      { rule_id: ONBOARDING_TRAP_RULE, effective: { enabled: false, dry_run: true, params: { role_id: "1", remove_role_ids: "2" } } },
      "on",
      editCtx,
    ),
    false,
  );
  assert.equal(
    canQuickSwitchRuleFor(
      { rule_id: ONBOARDING_TRAP_RULE, effective: { enabled: false, dry_run: true, params: { role_id: "1", remove_role_ids: ["2"] } } },
      "on",
      { ...editCtx, canManageServer: true },
    ),
    true,
  );
  assert.equal(
    canQuickSwitchRuleFor(
      { rule_id: "custom:12345678", effective: { enabled: false, params: { preset: MEDIA_RULE_PRESET }, include_channels: [] } },
      "dry",
      editCtx,
    ),
    false,
  );

  assert.deepEqual(
    toTrendPoints([
      { day: "2026-02-20", warns: 1, bans: 2, automod: 3, mod_actions: 4, timeouts: 5, joins: 6, leaves: 1 },
    ]),
    [{ day: "2026-02-20", warns: 1, bans: 2, automod: 3, modActions: 4, timeouts: 5, joins: 6, leaves: 1 }],
  );
  assert.deepEqual(
    runningNetShape([
      { joins: 1, leaves: 4 },
      { joins: 2, leaves: 0 },
      { joins: 5, leaves: 1 },
    ]),
    [0, 2, 6],
  );

  const logJob = {
    action: /** @type {import("../frontend/api-types.d.ts").BotActionPayload} */ ({
      kind: "set_log_channel",
      event: "member_ban",
      channel_id: "123",
    }),
    state: /** @type {import("../frontend/api-types.d.ts").BotActionState} */ ("running"),
  };
  const sysLogJob = {
    action: /** @type {import("../frontend/api-types.d.ts").BotActionPayload} */ ({
      kind: "set_log_channel",
      event: "system",
      channel_id: "123",
    }),
    state: /** @type {import("../frontend/api-types.d.ts").BotActionState} */ ("pending"),
  };
  const syncJob = {
    action: /** @type {import("../frontend/api-types.d.ts").BotActionPayload} */ ({
      kind: "member_sync",
      operation: "reconcile",
    }),
    state: /** @type {import("../frontend/api-types.d.ts").BotActionState} */ ("pending"),
  };
  const banJob = {
    action: /** @type {import("../frontend/api-types.d.ts").BotActionPayload} */ ({
      kind: "ban",
      user_id: "123",
      reason: "spam",
      delete_message_days: 1,
      duration_minutes: null,
    }),
    state: /** @type {import("../frontend/api-types.d.ts").BotActionState} */ ("claimed"),
  };
  const unbanJob = {
    action: /** @type {import("../frontend/api-types.d.ts").BotActionPayload} */ ({
      kind: "unban",
      user_id: "123",
      reason: "appeal",
    }),
    state: /** @type {import("../frontend/api-types.d.ts").BotActionState} */ ("running"),
  };
  const leaveJob = {
    action: /** @type {import("../frontend/api-types.d.ts").BotActionPayload} */ ({
      kind: "leave_guild",
    }),
    state: /** @type {import("../frontend/api-types.d.ts").BotActionState} */ ("pending"),
  };
  const cancelCtx = { isPreview: false, canEditSettings: true, canManageServer: false, canBanMembers: true };
  assert.equal(actionIsLogChannel(logJob), true);
  assert.equal(actionIsLogChannel(sysLogJob), false);
  assert.equal(actionCanCancelFor(logJob, cancelCtx), true);
  assert.equal(actionCanCancelFor(logJob, { ...cancelCtx, isPreview: true }), false);
  assert.equal(actionCanCancelFor(sysLogJob, cancelCtx), false);
  assert.equal(actionCanCancelFor(syncJob, cancelCtx), false);
  assert.equal(actionCanCancelFor(syncJob, { ...cancelCtx, canManageServer: true }), true);
  assert.equal(actionCanCancelFor(banJob, cancelCtx), true);
  assert.equal(actionCanCancelFor(banJob, { ...cancelCtx, canBanMembers: false }), false);
  assert.equal(actionCanCancelFor(unbanJob, cancelCtx), false);
  assert.equal(actionCanCancelFor({ ...unbanJob, state: "pending" }, cancelCtx), true);
  assert.equal(actionCanCancelFor(leaveJob, { ...cancelCtx, canManageServer: true }), false);
  assert.equal(actionCancelLabel(logJob), "Force cancel");
  assert.equal(actionCancelNeedsConfirm(logJob), true);
  assert.equal(actionCancelLabel(sysLogJob), "Cancel");
  assert.equal(actionCancelNeedsConfirm(sysLogJob), false);
});

test("config-patch applies spam list, rule, badword, template, and settings deltas safely", () => {
  const rev0 = "0123456789abcdef0123456789abcdef";
  const rev1 = "fedcba9876543210fedcba9876543210";
  const rev2 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  /** @type {import("../frontend/config-patch.js").MutableGuildConfig} */
  const config = {
    config_revision: rev0,
    known_spam: [{ id: "10", guild_id: "100", kind: "text", value: "ten", note: null }],
    known_bad_images: [{ hash: "bbbb", added_at: "2026-01-01", added_via: "webui", actor: "1", note: null }],
    rules: [
      {
        rule_id: "badwords",
        name: "Badwords",
        description: "desc",
        effective: { name: "Badwords", description: "desc", enabled: false, dry_run: false, params: {} },
        guild_override: null,
        global: { name: "Badwords", description: "desc", enabled: false, dry_run: false, params: {} },
      },
    ],
    badwords: [{ id: 1, guild_id: 100, pattern: "bad", note: null, status: "ok" }],
    templates: [
      {
        event: "member_ban",
        shipped: "default",
        effective: "default",
        guild_override: null,
        global: "default",
        embed_style: { title: "Ban", color: 1 },
        preview_emoji: { title: "", labels: {} },
        cleanup_variables: [],
      },
    ],
    settings: { prefix: "!", bot_name: "" },
    settings_override: {},
    global_settings: { prefix: "!", bot_name: "" },
    global_settings_override: {},
  };

  // Reject wrong previous_revision or invalid hex revision.
  assert.equal(
    applySpamListPatch(
      config,
      { kind: "known_spam", operation: "delete", value: "10", previous_revision: rev1, revision: rev2 },
      "100",
    ),
    false,
  );
  assert.equal(
    applySpamListPatch(
      config,
      { kind: "known_spam", operation: "delete", value: "10", previous_revision: rev0, revision: "not-hex" },
      "100",
    ),
    false,
  );
  // Reject non-numeric known_spam ID and cross-guild entry.
  assert.equal(
    applySpamListPatch(
      config,
      {
        kind: "known_spam",
        operation: "add",
        value: { id: "abc", guild_id: "100", kind: "text", value: "bad", note: null },
        previous_revision: rev0,
        revision: rev1,
      },
      "100",
    ),
    false,
  );
  assert.equal(
    applySpamListPatch(
      config,
      {
        kind: "known_spam",
        operation: "add",
        value: { id: "2", guild_id: "999", kind: "text", value: "other", note: null },
        previous_revision: rev0,
        revision: rev1,
      },
      "100",
    ),
    false,
  );
  // Valid BigInt-ordered known_spam add and delete advance revision.
  assert.equal(
    applySpamListPatch(
      config,
      {
        kind: "known_spam",
        operation: "add",
        value: { id: "2", guild_id: "0", kind: "text", value: "two", note: null },
        previous_revision: rev0,
        revision: rev1,
      },
      "100",
    ),
    true,
  );
  assert.deepEqual(
    config.known_spam?.map((entry) => entry.id),
    ["2", "10"],
  );
  assert.equal(config.config_revision, rev1);
  assert.equal(
    applySpamListPatch(
      config,
      { kind: "known_bad_images", operation: "add", value: { hash: "aaaa", added_at: "2026-01-01", added_via: "webui", actor: "1", note: null }, previous_revision: rev1, revision: rev2 },
      "100",
    ),
    true,
  );
  assert.deepEqual(
    config.known_bad_images?.map((entry) => entry.hash),
    ["aaaa", "bbbb"],
  );

  // Rule patch: custom create, global save with override clear, custom delete.
  assert.equal(
    applyConfigMutationPatch(config, {
      kind: "rule",
      id: "custom:12345678",
      scope: "guild",
      value: { name: "Custom", description: "d", enabled: true, dry_run: false, params: {} },
    }),
    true,
  );
  assert.equal(config.rules?.some((r) => r.rule_id === "custom:12345678"), true);
  assert.equal(
    applyConfigMutationPatch(config, {
      kind: "rule",
      id: "badwords",
      scope: "guild",
      value: { name: "Badwords", description: "desc", enabled: true, dry_run: false, params: {} },
    }),
    true,
  );
  assert.equal(config.rules?.[0]?.effective.enabled, true);
  assert.equal(
    applyConfigMutationPatch(config, {
      kind: "rule",
      id: "badwords",
      scope: "global",
      value: { name: "Badwords", description: "desc", enabled: false, dry_run: true, params: {} },
      cleared_guild_override: true,
    }),
    true,
  );
  assert.equal(config.rules?.[0]?.guild_override, null);
  assert.equal(config.rules?.[0]?.effective.dry_run, true);
  assert.equal(
    applyConfigMutationPatch(config, { kind: "rule", id: "custom:12345678", scope: "guild", value: null }),
    true,
  );
  assert.equal(config.rules?.some((r) => r.rule_id === "custom:12345678"), false);

  // Badword patch: add, add_many falls back to reload, delete.
  assert.equal(
    applyConfigMutationPatch(config, {
      kind: "badword",
      operation: "add",
      value: { id: 2, guild_id: 100, pattern: "worse", note: null, status: "ok" },
    }),
    true,
  );
  assert.equal(applyConfigMutationPatch(config, { kind: "badword", operation: "add_many", ids: [3, 4] }), false);
  assert.equal(applyConfigMutationPatch(config, { kind: "badword", operation: "delete", id: 1 }), true);
  assert.deepEqual(config.badwords?.map((w) => w.id), [2]);

  // Template patch: guild override + reset to global.
  assert.equal(
    applyConfigMutationPatch(config, { kind: "template", event: "member_ban", scope: "guild", value: "custom" }),
    true,
  );
  assert.equal(config.templates?.[0]?.effective, "custom");
  assert.equal(
    applyConfigMutationPatch(config, { kind: "template", event: "member_ban", scope: "guild", value: null }),
    true,
  );
  assert.equal(config.templates?.[0]?.effective, "default");

  // Settings patch: bot_name without nickname_reconcile fails closed; valid guild & global saves apply.
  assert.equal(
    applyConfigMutationPatch(config, {
      kind: "settings",
      scope: "guild",
      settings: { prefix: "?", bot_name: "Guard" },
      bot_name_present: true,
      bot_name: "Guard",
    }),
    false,
  );
  assert.equal(
    applyConfigMutationPatch(config, {
      kind: "settings",
      scope: "guild",
      settings: { prefix: "?", bot_name: "Guard" },
      prefix_present: true,
      prefix: "?",
      bot_name_present: true,
      bot_name: "Guard",
      nickname_reconcile: { state: "pending" },
    }),
    true,
  );
  assert.equal(config.settings?.prefix, "?");
  assert.equal(config.settings_override?.prefix, "?");
  assert.deepEqual(config.nickname_reconcile, { state: "pending" });
});

test("read-cache validates display shapes, enforces bounds, evicts on quota, and handles visibility", async () => {
  assert.equal(isReadObject({}), true);
  assert.equal(isReadObject([]), false);
  assert.equal(isReadObject(null), false);

  assert.equal(validDisplayRead({ cases: [{ id: "1" }], next_cursor: null, names: {} }, "cases"), true);
  assert.equal(validDisplayRead({ cases: ["bad"] }, "cases"), false);

  assert.equal(readAccessFailed({ status: 401 }, null), true);
  assert.equal(readAccessFailed({ status: 403 }, null), true);
  assert.equal(readAccessFailed({ code: "discord_rate_limited" }, "enr1"), true);
  assert.equal(readAccessFailed({ code: "discord_rate_limited" }, null), false);
  assert.equal(readAccessFailed({ status: 500 }, "enr1"), false);

  /** @type {Map<string, string>} */
  const backing = new Map();
  let quotaOnce = false;
  /** @type {import("../frontend/read-cache.js").StorageLike} */
  const storage = {
    get length() {
      return backing.size;
    },
    key(index) {
      return [...backing.keys()][index] ?? null;
    },
    getItem(key) {
      return backing.get(key) ?? null;
    },
    setItem(key, value) {
      if (quotaOnce) {
        quotaOnce = false;
        const err = new Error("quota");
        err.name = "QuotaExceededError";
        throw err;
      }
      backing.set(key, value);
    },
    removeItem(key) {
      backing.delete(key);
    },
  };

  let preview = false;
  let ending = false;
  const rc = createReadCache({
    getStorage: () => storage,
    getApiBase: () => "https://api.example",
    getUserId: () => "42",
    isPreview: () => preview,
    isSessionEnding: () => ending,
  });

  assert.equal(rc.readCacheKey("/api/guilds/1/cases", 50, null), null);
  const key = rc.readCacheKey("/api/guilds/1/cases", 50, "enr-1");
  assert.ok(key && key.startsWith(READ_CACHE_PREFIX));
  preview = true;
  assert.equal(rc.readCacheKey("/api/guilds/1/cases", 50, "enr-1"), null);
  preview = false;
  ending = true;
  assert.equal(rc.readCacheKey("/api/guilds/1/cases", 50, "enr-1"), null);
  ending = false;

  rc.storeRead(key, { cases: [{ id: "c1" }] }, 1000);
  assert.deepEqual(rc.cachedRead(key, "cases"), { at: 1000, data: { cases: [{ id: "c1" }] } });
  assert.equal(storedReadKeys(storage).length, 1);

  // Evict display-read keys on QuotaExceededError while keeping non-cache keys.
  backing.set("request.id", "keep-me");
  quotaOnce = true;
  setSessionItemWithReadCacheFallback(storage, "request.id2", "saved");
  assert.equal(storedReadKeys(storage).length, 0);
  assert.equal(backing.get("request.id"), "keep-me");
  assert.equal(backing.get("request.id2"), "saved");

  // Entry count limit respected.
  for (let i = 0; i < READ_CACHE_ENTRIES + 5; i += 1) {
    const k = rc.readCacheKey(`/api/guilds/1/cases?p=${i}`, 50, "enr-1");
    assert.ok(k);
    rc.storeRead(k, { cases: [] }, i);
  }
  assert.equal(storedReadKeys(storage).length, READ_CACHE_ENTRIES);
  assert.ok(READ_CACHE_STORAGE_LIMIT === 1024 * 1024);

  rc.clearReadCache();
  assert.equal(storedReadKeys(storage).length, 0);

  // waitForReadVisibility resolves immediately when visible and waits when hidden.
  const ac = new AbortController();
  assert.equal(waitForReadVisibility(ac.signal, { visibilityState: "visible", addEventListener() {}, removeEventListener() {} }), undefined);
  /** @type {Set<() => void>} */
  const listeners = new Set();
  const fakeDoc = {
    visibilityState: "hidden",
    /** @param {string} _type @param {EventListenerOrEventListenerObject} fn */
    addEventListener(_type, fn) {
      if (typeof fn === "function") listeners.add(() => fn(/** @type {Event} */ ({})));
    },
    /** @param {string} _type @param {EventListenerOrEventListenerObject} fn */
    removeEventListener(_type, fn) {
      if (typeof fn === "function") listeners.clear();
    },
  };
  const waiting = waitForReadVisibility(ac.signal, fakeDoc);
  assert.ok(waiting);
  fakeDoc.visibilityState = "visible";
  for (const fire of listeners) fire();
  await waiting;
});

test("workspace-lists defines list configs and formats case timelines across all entry types", () => {
  assert.deepEqual([...WORKSPACE_LISTS.keys()], ["cases", "bans", "members", "events"]);
  assert.equal(WORKSPACE_LISTS.get("cases"), CASE_LIST);
  assert.equal(WORKSPACE_LISTS.get("bans"), BANS_LIST);
  assert.equal(WORKSPACE_LISTS.get("members"), MEMBERS_LIST);
  assert.equal(WORKSPACE_LISTS.get("events"), EVENTS_LIST);

  const names = { "10": { display_name: "Alice" } };
  const timeline = caseTimeline(
    {
      action: "ban",
      outcome: "succeeded",
      source: { application: {} },
      actor_id: null,
      occurred_at_ms: 1000,
    },
    [
      { id: "h1", entry: { actor_id: "10", recorded_at_ms: 2000, body: { note: { text: "verified" } } } },
      {
        id: "h2",
        entry: {
          actor_id: "10",
          recorded_at_ms: 3000,
          body: { correction: { outcome: "failed", reason: { set: "typo" }, explanation: "fixed" } },
        },
      },
      { id: "h3", entry: { recorded_at_ms: 4000, body: { removed: true } } },
      {
        id: "h4",
        entry: { recorded_at_ms: 5000, body: { policy: { description: "Spam rule", rule_id: "spam", revision: 3 } } },
      },
      { sequence: "5", entry: { recorded_at_ms: 6000, body: {} } },
    ],
    names,
  );
  assert.equal(timeline.length, 7);
  assert.equal(timeline[0]?.title, "Ban recorded");
  assert.equal(timeline[0]?.detail, "By jModGuard automod");
  assert.equal(timeline[1]?.title, "Discord action succeeded");
  assert.equal(timeline[2]?.title, "Note added by Alice");
  assert.equal(timeline[2]?.note, "verified");
  assert.equal(timeline[3]?.detail, "Outcome set to Failed. Reason changed to: typo");
  assert.equal(timeline[4]?.title, "Entry removed on request");
  assert.equal(timeline[5]?.meta, "Rule spam · revision 3");
  assert.equal(timeline[6]?.title, "History entry");
});
