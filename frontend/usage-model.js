/**
 * Pure Database Usage (#613) threshold, age, title, and diagnostic fact math.
 * Unknown measurements stay unknown and never render as measured zeros.
 */
import { formatExact } from "./format-numbers.js";
import { formatDuration } from "./resource-format.js";

export const MB = 1000000;

// The API reports each database's policy limits; these match jmodguard::capacity
// for a response that omits them.
export const USAGE_DEFAULT_LIMITS = {
  limit: 1000 * MB,
  pressure: 700 * MB,
  capture: 800 * MB,
  growth: 900 * MB,
  snapshots: 400 * MB,
};

/** @type {readonly string[]} */
export const USAGE_HELP = [
  "Each database has its own 1,000 MB limit.",
  "Cleanup speeds up at 700 MB, snapshot capture pauses at 800 MB and growth stops at 900 MB.",
  "Allocated size includes free pages the database can reuse.",
  "Unknown sizes never count as free space.",
  "Estimated categories are labeled as estimates.",
  "Trend shows up to 60 readings since the API started. The line follows measurement times and scales to the observed sizes.",
];

/** @typedef {import("./api-types.d.ts").DatabaseUsageStatus} DatabaseUsageStatus */
/** @typedef {import("./api-types.d.ts").UsageCategoryKey} UsageCategoryKey */
/** @typedef {"success" | "warning" | "error" | "neutral"} UsageHealthTone */
/** @typedef {{ label: string, tone: UsageHealthTone, state: string }} UsageHealthEntry */

// One badge per operating state the API reports; `state` is the full explanation.
/** @type {Record<DatabaseUsageStatus, UsageHealthEntry>} */
export const USAGE_HEALTH = {
  normal: { label: "OK", tone: "success", state: "Allocation is below the cleanup threshold" },
  pressure: { label: "Pressure", tone: "warning", state: "Cleanup speeds up at 700 MB" },
  capture_paused: { label: "Capture paused", tone: "warning", state: "Snapshot capture pauses at 800 MB" },
  growth_stopped: { label: "Growth stopped", tone: "error", state: "Database growth stops at 900 MB" },
  application_paused: { label: "Writes paused", tone: "error", state: "The API has paused writes" },
  stale: { label: "Stale", tone: "neutral", state: "Stale measurement" },
  unavailable: { label: "Unknown", tone: "neutral", state: "Measurement unavailable" },
};

/** @type {Record<UsageHealthTone, string>} */
export const USAGE_FILL_TONES = { success: "ok", warning: "warn", error: "bad", neutral: "muted" };

/** @type {readonly (readonly [string, UsageCategoryKey])[]} */
export const USAGE_CATEGORIES = [
  ["Snapshot table", "snapshot_data_bytes"],
  ["Moderation and evidence tables", "moderation_evidence_data_bytes"],
  ["Configuration tables", "configuration_data_bytes"],
  ["Operational tables", "operational_data_bytes"],
  ["Indexes", "index_bytes"],
  ["Reusable pages", "reusable_bytes"],
  ["System / unattributed", "system_unattributed_bytes"],
];

/**
 * @template T
 * @typedef {{ [K in keyof T]?: T[K] | null }} NullablePartial
 */
/**
 * @typedef {import("./api-types.d.ts").DatabaseStorePolicy} DatabaseStorePolicy
 * @typedef {import("./api-types.d.ts").DatabaseUsageAdmission} DatabaseUsageAdmission
 * @typedef {import("./api-types.d.ts").DatabaseUsageCaptureSummary} DatabaseUsageCaptureSummary
 * @typedef {import("./api-types.d.ts").DatabaseUsageCategories} DatabaseUsageCategories
 * @typedef {import("./api-types.d.ts").DatabaseUsageDetails} DatabaseUsageDetails
 * @typedef {import("./api-types.d.ts").DatabaseUsageMeasurement} DatabaseUsageMeasurement
 * @typedef {import("./api-types.d.ts").DatabaseUsagePolicyLimits} DatabaseUsagePolicyLimits
 * @typedef {import("./api-types.d.ts").DatabaseUsageProviderBytes} DatabaseUsageProviderBytes
 * @typedef {import("./api-types.d.ts").DatabaseUsageRecordWire} DatabaseUsageRecordWire
 * @typedef {NullablePartial<DatabaseUsagePolicyLimits>} UsagePolicyLimits
 * @typedef {NullablePartial<Omit<DatabaseUsageRecordWire, "policy" | "policy_limits" | "provider_usage" | "external_evidence_storage" | "measurement" | "application_admission" | "capture" | "usage">> & {
 *   policy?: { kind?: DatabaseStorePolicy["kind"] | null, guild_id?: string | null } | null,
 *   policy_limits?: UsagePolicyLimits | null,
 *   provider_usage?: NullablePartial<DatabaseUsageProviderBytes> | null,
 *   external_evidence_storage?: NullablePartial<DatabaseUsageProviderBytes> | null,
 *   measurement?: NullablePartial<DatabaseUsageMeasurement> | null,
 *   application_admission?: NullablePartial<DatabaseUsageAdmission> | null,
 *   capture?: NullablePartial<DatabaseUsageCaptureSummary> | null,
 *   usage?: (NullablePartial<Omit<DatabaseUsageDetails, "categories">> & {
 *     categories?: NullablePartial<DatabaseUsageCategories> | null,
 *   }) | null,
 * }} UsageDatabaseRecord
 * @typedef {{ key: string, name: string, bytes: number, short: string }} UsageThresholdMark
 * @typedef {{ limit: number, marks: UsageThresholdMark[], snapshots: number }} UsageLimitsSummary
 */

/**
 * @param {number | null | undefined} bytes
 * @returns {string | null}
 */
export function usageMB(bytes) {
  return bytes == null ? null : `${(bytes / MB).toFixed(2)} MB`;
}

/**
 * @param {number} bytes
 * @returns {string}
 */
export function thresholdMB(bytes) {
  return `${formatExact(Math.round(bytes / MB))} MB`;
}

/**
 * @param {number | null | undefined} seconds
 * @param {number} [nowMs]
 * @returns {string | null}
 */
export function usageAge(seconds, nowMs = Date.now()) {
  if (!seconds) return null;
  const elapsed = Math.max(0, Math.floor(nowMs / 1000) - seconds);
  if (elapsed < 60) return "just now";
  if (elapsed < 3600) return `${Math.floor(elapsed / 60)} min ago`;
  if (elapsed < 86400) return `${Math.floor(elapsed / 3600)} h ago`;
  return `${Math.floor(elapsed / 86400)} d ago`;
}

/**
 * @param {number | null | undefined} ms
 * @param {number} [nowMs]
 * @returns {string | null}
 */
export function usageAgeMs(ms, nowMs = Date.now()) {
  return ms == null ? null : usageAge(Math.floor(ms / 1000), nowMs);
}

/**
 * @param {UsageDatabaseRecord} database
 * @returns {UsageLimitsSummary}
 */
export function usageLimits(database) {
  const policy = database.policy_limits || {};
  const limit = database.limit_bytes ?? policy.provider_hard_limit_bytes ?? USAGE_DEFAULT_LIMITS.limit;
  const marks = [
    { key: "pressure", name: "pressure", bytes: policy.pressure_bytes ?? USAGE_DEFAULT_LIMITS.pressure },
    { key: "capture", name: "capture pause", bytes: policy.capture_pause_bytes ?? USAGE_DEFAULT_LIMITS.capture },
    { key: "growth", name: "growth stop", bytes: policy.growth_stop_bytes ?? USAGE_DEFAULT_LIMITS.growth },
    { key: "limit", name: "hard limit", bytes: limit },
  ].map((mark) => ({ ...mark, short: formatExact(Math.round(mark.bytes / MB)) }));
  return {
    limit,
    marks,
    snapshots: database.snapshot_budget_bytes ?? policy.snapshot_budget_bytes ?? USAGE_DEFAULT_LIMITS.snapshots,
  };
}

/**
 * @param {UsageDatabaseRecord} database
 * @returns {string}
 */
export function usageTitle(database) {
  if (database.kind === "core") return "Core database";
  return database.policy?.kind === "dedicated"
    ? `Guild database · ${database.policy.guild_id}`
    : "Shared guild database";
}

const CAPTURE_STATES = new Map([
  ["active", "Active"], ["capturing", "Active"], ["paused", "Paused"],
  ["disabled", "Disabled"], ["stale", "Last update is out of date"],
]);

const CLEANUP_STATES = new Map([
  ["recent", "Ran recently"], ["failed", "Failed"], ["stale", "Last update is out of date"],
]);

const CAPTURE_REASONS = new Map([
  ["capacity", "Storage pressure"],
  ["content_access", "Message content unavailable"],
  ["schema", "Database update required"],
  ["scope", "Database access restricted"],
  ["queue_overflow", "Capture queue full"],
  ["database", "Database unavailable"],
  ["gateway_gap", "Discord connection interrupted"],
  ["disabled", "Capture disabled"],
  ["cleanup", "Cleanup"],
  ["cleanup_failed", "Cleanup failed"],
  ["measurement_failed", "Could not measure usage"],
  ["startup_deferred", "Startup maintenance deferred"],
]);

/**
 * @param {UsageDatabaseRecord} database
 * @param {{ state?: string | null }} health
 * @param {UsageLimitsSummary} limits
 * @param {number} [nowMs]
 * @param {UsageDatabaseRecord} [breakdown] Independently cached category sample.
 * @returns {[string, string][]}
 */
export function usageFacts(database, health, limits, nowMs = Date.now(), breakdown = database) {
  /** @type {[string, string][]} */
  const facts = [];
  /**
   * @param {string} label
   * @param {string | null | undefined} value
   */
  const fact = (label, value) => {
    if (value) facts.push([label, value]);
  };
  fact("Operating state", health.state);
  fact("Headroom to hard limit", usageMB(database.headroom_bytes));
  const error = database.measurement?.error_code;
  if (error) fact("Measurement", error === "timeout" ? "Timed out" : "Could not refresh usage");
  if (database.application_admission?.api_startup_deferred) fact("Maintenance", "Deferred until restart");
  if (database.kind === "guild") {
    const capture = database.capture || {};
    fact("Capture", CAPTURE_STATES.get(database.capture_status ?? ""));
    fact("Capture reason", CAPTURE_REASONS.get(capture.reason ?? ""));
    fact("Bot heartbeat age at check", formatDuration(capture.heartbeat_age_ms));
    fact("Cleanup", CLEANUP_STATES.get(database.cleanup_status ?? ""));
    fact("Retention maximum", capture.configured_retention_hours == null ? null : `${capture.configured_retention_hours} hours`);
    fact("Oldest snapshot", usageAgeMs(capture.oldest_available_snapshot_at_ms, nowMs));
    const retained = database.usage?.snapshot_count ?? capture.retained_count;
    if (retained != null) fact("Retained snapshots", formatExact(retained));
    const counts = [capture.lost_count, capture.expired_count, capture.evicted_count];
    if (counts.every((count) => count != null)) fact("Lost / expired / evicted", counts.map(formatExact).join(" / "));
    fact("Counters reset", usageAgeMs(capture.counters_reset_at_ms, nowMs));
  }
  // Never divide older category sizes by the refreshed overview allocation.
  const usage = breakdown.usage;
  if (usage?.breakdown_quality === "measured" || usage?.breakdown_quality === "estimated") {
    const age = usageAge(usage.category_sampled_at ?? usage.sampled_at, nowMs);
    const size = usageMB(usage.allocated_bytes);
    if (size) fact("Breakdown", `${size}${age ? ` measured ${age}` : ""}${breakdown.stale ? " (stale)" : ""}`);
    if (usage.breakdown_quality === "measured") {
      for (const [label, key] of USAGE_CATEGORIES) {
        const value = usage.categories?.[key];
        if (value == null || !usage.allocated_bytes) continue;
        fact(label, `${usageMB(value)} (${((value * 100) / usage.allocated_bytes).toFixed(2)}% of allocated, ${((value * 100) / limits.limit).toFixed(2)}% of limit)`);
      }
    } else {
      fact("Snapshot payload estimate", usageMB(usage.snapshot_logical_bytes));
      fact("Reusable pages", usageMB(usage.reusable_bytes));
    }
  } else {
    if (usage?.breakdown_error_code) fact("Breakdown", "Category sizes unavailable");
    fact("Reusable pages", usageMB(usage?.reusable_bytes));
  }
  return facts;
}
