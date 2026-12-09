#!/usr/bin/env node
// Direct ES-module unit tests for extracted frontend modules — no regex
// stripping, no vm.runInContext, and no global DOM setup required.
import assert from "./frontend-test-assert.mjs";
import test from "node:test";
import {
  apiBase,
  apiError,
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
  deletionDate,
  deletionReference,
  deletionResultText,
  newDeletionRequestId,
} from "../frontend/deletions-model.js";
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
  cpuPercent,
  cpuScale,
  formatBytes,
  formatDuration,
  formatMemoryMiB,
  formatRate,
  formatResourcePercent,
  hostingCost,
  memoryBlocks,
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

test("resource-format computes scaling, freshness, memory blocks, and cost boundaries", () => {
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
  assert.deepEqual(memoryBlocks(100 * 1024 * 1024, 128), { count: 1, capacity: 128, headroom: "28 MiB" });
  assert.equal(hostingCost(null, 720), null);
  assert.equal(hostingCost(0.000000001, 1), "<$0.00000001");
  assert.equal(hostingCost(0.01, 720), "$7.20");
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

test("usage-model formats limits, ages, titles, and keeps unknown facts separate", () => {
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
  const knownMap = Object.fromEntries(facts.known);
  assert.equal(knownMap["Database ID"], "core");
  assert.equal(knownMap["Probe status"], "timeout");
  assert.equal(knownMap["Snapshot payload estimate"], "5.00 MB");
  assert.ok(facts.unknown.includes("Headroom to hard limit"));
  assert.ok(facts.unknown.includes("Indexes and other allocation"));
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
