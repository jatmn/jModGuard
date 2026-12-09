/**
 * Pure Database Usage (#613) threshold, age, title, and diagnostic fact math.
 * Unknown measurements stay unknown and never render as measured zeros.
 */
import { formatExact } from "./format-numbers.js";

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
  "Details lists every diagnostic value.",
];

/** @typedef {import("./api-types.d.ts").DatabaseUsageStatus} DatabaseUsageStatus */
/** @typedef {import("./api-types.d.ts").UsageCategoryKey} UsageCategoryKey */
/** @typedef {"success" | "warning" | "error" | "neutral"} UsageHealthTone */
/** @typedef {{ label: string, tone: UsageHealthTone, state: string }} UsageHealthEntry */

// One badge per operating state the API reports; `state` is the full explanation.
/** @type {Record<DatabaseUsageStatus, UsageHealthEntry>} */
export const USAGE_HEALTH = {
  normal: { label: "OK", tone: "success", state: "Measured allocation below pressure threshold; cross-process guard unknown" },
  pressure: { label: "Pressure", tone: "warning", state: "Pressure: cleanup accelerates at 700 MB" },
  capture_paused: { label: "Capture paused", tone: "warning", state: "Capture pause threshold reached at 800 MB" },
  growth_stopped: { label: "Growth stopped", tone: "error", state: "Application growth stop threshold reached at 900 MB" },
  application_paused: { label: "Writes paused", tone: "error", state: "API process growth guard paused writes" },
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
 * @typedef {{
 *   provider_hard_limit_bytes?: number | null,
 *   pressure_bytes?: number | null,
 *   capture_pause_bytes?: number | null,
 *   growth_stop_bytes?: number | null,
 *   snapshot_budget_bytes?: number | null,
 *   effective_snapshot_allowance_bytes?: number | null,
 * }} UsagePolicyLimits
 * @typedef {{
 *   id?: string | null,
 *   kind?: string | null,
 *   role?: string | null,
 *   availability?: string | null,
 *   status?: string | null,
 *   limit_bytes?: number | null,
 *   headroom_bytes?: number | null,
 *   snapshot_budget_bytes?: number | null,
 *   capture_status?: string | null,
 *   cleanup_status?: string | null,
 *   policy?: { kind?: string | null, guild_id?: string | null } | null,
 *   policy_limits?: UsagePolicyLimits | null,
 *   provider_usage?: { bytes?: number | null } | null,
 *   external_evidence_storage?: { bytes?: number | null } | null,
 *   measurement?: { source?: string | null, capability?: string | null, error_code?: string | null } | null,
 *   application_admission?: {
 *     api_process_growth_paused?: boolean | null,
 *     api_startup_deferred?: boolean | null,
 *     bot_cross_process_guard?: string | null,
 *   } | null,
 *   capture?: {
 *     reason?: string | null,
 *     heartbeat_age_ms?: number | null,
 *     configured_retention_hours?: number | null,
 *     oldest_available_snapshot_at_ms?: number | null,
 *     epoch?: number | string | null,
 *     counters_reset_at_ms?: number | null,
 *     retained_count?: number | null,
 *     lost_count?: number | null,
 *     expired_count?: number | null,
 *     evicted_count?: number | null,
 *   } | null,
 *   usage?: {
 *     allocated_bytes?: number | null,
 *     page_count?: number | null,
 *     page_size?: number | null,
 *     freelist_count?: number | null,
 *     breakdown_error_code?: string | null,
 *     breakdown_quality?: string | null,
 *     categories?: Partial<Record<UsageCategoryKey, number | null>> | null,
 *     category_sampled_at?: number | null,
 *     snapshot_logical_bytes?: number | null,
 *     reusable_bytes?: number | null,
 *     snapshot_count?: number | null,
 *   } | null,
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

// Every diagnostic value, for Details. Unknown values are listed by name only,
// on one line, so they never read as measured zeros or free capacity.
/**
 * @param {UsageDatabaseRecord} database
 * @param {{ state?: string | null }} health
 * @param {UsageLimitsSummary} limits
 * @param {number} [nowMs]
 * @returns {{ known: [string, string][], unknown: string[] }}
 */
export function usageFacts(database, health, limits, nowMs = Date.now()) {
  /** @type {[string, string][]} */
  const known = [];
  /** @type {string[]} */
  const unknown = [];
  /**
   * @param {string} label
   * @param {unknown} value
   */
  const fact = (label, value) => {
    if (value == null || value === "" || value === "unknown" || value === "unavailable") unknown.push(label);
    else known.push([label, String(value)]);
  };
  const usage = database.usage;
  const measurement = database.measurement || {};
  const admission = database.application_admission || {};
  /**
   * @param {number | null | undefined} value
   * @param {number | null | undefined} total
   */
  const physicalPart = (value, total) =>
    value == null || !total
      ? null
      : `${usageMB(value)} (${((value * 100) / total).toFixed(2)}% of allocated; ${((value * 100) / limits.limit).toFixed(2)}% of ${thresholdMB(limits.limit)} limit)`;
  fact("Database ID", database.id);
  fact("Role", database.role);
  fact("Availability", database.availability);
  fact("Operating state", health.state);
  fact("Application thresholds", limits.marks.map((mark) => `${mark.name} ${thresholdMB(mark.bytes)}`).join(" · "));
  fact("Headroom to hard limit", usageMB(database.headroom_bytes));
  fact("Pages", usage?.page_count != null && usage?.page_size != null ? `${formatExact(usage.page_count)} × ${formatExact(usage.page_size)} bytes` : null);
  fact("Reusable free pages", usage?.freelist_count == null ? null : formatExact(usage.freelist_count));
  fact("Measurement source", measurement.source);
  fact("Measurement capability", measurement.capability);
  if (measurement.error_code) fact("Probe status", measurement.error_code);
  fact("Provider reported bytes", usageMB(database.provider_usage?.bytes));
  fact("API growth guard", admission.api_process_growth_paused == null ? null : admission.api_process_growth_paused ? "paused" : "no local pause observed");
  fact("API startup", admission.api_startup_deferred == null ? null : admission.api_startup_deferred ? "deferred maintenance" : "normal");
  fact("Bot growth guard", admission.bot_cross_process_guard);
  fact("Capture", database.capture_status);
  if (database.kind === "guild") {
    const capture = database.capture || {};
    const counts = [capture.retained_count, capture.lost_count, capture.expired_count, capture.evicted_count];
    fact("Capture reason", capture.reason);
    fact("Bot heartbeat age", capture.heartbeat_age_ms == null ? null : `${Math.floor(capture.heartbeat_age_ms / 1000)} seconds`);
    fact("Retention maximum", capture.configured_retention_hours == null ? null : `${capture.configured_retention_hours} hours`);
    fact("Oldest retained observation", usageAgeMs(capture.oldest_available_snapshot_at_ms, nowMs));
    fact(
      "Capture epoch / counters reset",
      capture.epoch == null && capture.counters_reset_at_ms == null
        ? null
        : `${capture.epoch ?? "unknown"} / ${usageAgeMs(capture.counters_reset_at_ms, nowMs) ?? "unknown"}`,
    );
    fact("Retained / lost / expired / evicted", counts.every((count) => count == null) ? null : counts.map((count) => count ?? "unknown").join(" / "));
    fact("Verified effective snapshot allowance", usageMB(database.policy_limits?.effective_snapshot_allowance_bytes));
  }
  fact("Cleanup", database.cleanup_status);
  if (usage?.breakdown_error_code) fact("Breakdown status", usage.breakdown_error_code);
  if (usage?.breakdown_quality === "measured") {
    fact("Category basis", "Measured allocated pages; categories are disjoint");
    for (const [label, key] of USAGE_CATEGORIES) fact(label, physicalPart(usage.categories?.[key], usage.allocated_bytes));
    fact("Category sample", usageAge(usage.category_sampled_at, nowMs));
  } else if (usage?.breakdown_quality === "estimated") {
    fact("Category basis", "Physical category allocation unavailable; snapshot value is encoded payload estimate");
    fact("Snapshot payload estimate", usageMB(usage.snapshot_logical_bytes));
    fact("Reusable pages", usageMB(usage.reusable_bytes));
    fact("Indexes and other allocation", null);
  } else if (usage) {
    fact("Category basis", "Physical category allocation unavailable");
    fact("Reusable pages", usageMB(usage.reusable_bytes));
  }
  if (usage?.snapshot_count != null) fact("Retained snapshots", formatExact(usage.snapshot_count));
  fact("External evidence file bytes", usageMB(database.external_evidence_storage?.bytes));
  if (!usage || (usage.breakdown_quality === "unavailable" && usage.snapshot_count == null)) fact("Breakdown", null);
  return { known, unknown };
}
