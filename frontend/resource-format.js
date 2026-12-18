/**
 * Pure Bot Resources formatting, scaling and freshness (#652).
 */
import { formatExact } from "./format-numbers.js";

export const RESOURCES_HELP = [
  "CPU usage matches !status. One fully used CPU is 100%, so usage can exceed 100%.",
  "Both cards use the longer freshness window, normally 2 min 5 s. Sample age includes time since the last refresh.",
  "The API is sampled every 5 seconds; the bot saves its status and both processes' history once a minute.",
  "1h and 24h use minute rollups kept 48 hours; 7d and 30d use hourly rollups kept 31 days.",
  "Activity counts cover this application. The database client does not report rows read.",
];

/** @type {readonly (readonly ["bot" | "api", string])[]} */
export const RESOURCE_PROCESSES = [
  ["bot", "Bot"],
  ["api", "API"],
];

export const UNAVAILABLE = "Unavailable";
export const BYTES_PER_MIB = 2 ** 20;

const memoryMibFormat = new Intl.NumberFormat("en-US", { maximumFractionDigits: 2 });

/** @type {readonly (readonly [number, string])[]} */
const BYTE_UNITS = [
  [1e9, "GB"],
  [1e6, "MB"],
  [1e3, "KB"],
];

/**
 * @param {number | null | undefined} bytes
 * @returns {string | null}
 */
export function formatBytes(bytes) {
  if (bytes == null || !Number.isFinite(bytes)) return null;
  for (const [size, unit] of BYTE_UNITS) {
    if (Math.abs(bytes) >= size) return `${(bytes / size).toFixed(1)} ${unit}`;
  }
  return `${Math.round(bytes)} B`;
}

/**
 * @param {number | null | undefined} value
 * @returns {string | null}
 */
export function formatRate(value) {
  if (value == null || !Number.isFinite(value)) return null;
  if (value === 0) return "0";
  return value >= 100 ? formatExact(Math.round(value)) : value >= 10 ? value.toFixed(1) : value.toFixed(2);
}

/**
 * @param {number | null | undefined} ms
 * @returns {string | null}
 */
export function formatDuration(ms) {
  if (ms == null || !Number.isFinite(ms) || ms < 0) return null;
  const minutes = Math.floor(ms / 60000);
  if (minutes < 1) return `${Math.floor(ms / 1000)} s`;
  if (minutes < 60) return `${minutes} min`;
  const hours = Math.floor(minutes / 60);
  if (hours < 48) return `${hours} h ${minutes % 60} min`;
  return `${Math.floor(hours / 24)} d ${hours % 24} h`;
}

/**
 * @param {number | null | undefined} ms
 * @returns {string | null}
 */
export function formatInstant(ms) {
  return ms ? new Date(ms).toLocaleString(undefined, { timeZoneName: "short" }) : null;
}

/** @typedef {import("./api-types.d.ts").CpuLimit} CpuLimit */
/** @typedef {import("./api-types.d.ts").MemoryLimit} MemoryLimit */
/** @typedef {import("./api-types.d.ts").ResourceCurrentProcess} ResourceCurrentProcess */

/**
 * CPU as a percentage of the container quota when one exists, otherwise of
 * one CPU. Tenths of a percent of one CPU come from the API.
 *
 * @param {CpuLimit | string | null | undefined} limit
 * @returns {{ divisor: number, of: string, max: number | null }}
 */
export function cpuScale(limit) {
  const millicores = limit && typeof limit === "object" ? limit.Millicores : undefined;
  return typeof millicores === "number" && millicores > 0
    ? { divisor: millicores / 1000, of: `of ${formatRate(millicores / 1000)} CPU limit`, max: 100 }
    : {
        divisor: 1,
        of: limit === "Unlimited" ? "of one CPU (no CPU limit)" : "of one CPU (limit unavailable)",
        max: null,
      };
}

/**
 * @param {number | null | undefined} tenths
 * @param {number} [divisor]
 * @returns {number | null}
 */
export function cpuPercent(tenths, divisor = 1) {
  return tenths == null ? null : tenths / 10 / divisor;
}

/** @param {number | null | undefined} value */
export function formatResourcePercent(value) {
  return value == null ? "—" : `${formatRate(value)}%`;
}

/**
 * @param {{ limit?: MemoryLimit | string | null } | null | undefined} memory
 * @returns {number | null}
 */
export function memoryLimitBytes(memory) {
  const limit = memory?.limit;
  return limit && typeof limit === "object" ? (limit.Bytes ?? null) : null;
}

/**
 * @param {number | null | undefined} ageMs
 * @param {number | null | undefined} generatedAtMs
 * @param {number} nowMs
 */
export function resourceAgeMs(ageMs, generatedAtMs, nowMs) {
  return ageMs == null ? null : ageMs + (generatedAtMs == null ? 0 : Math.max(0, nowMs - generatedAtMs));
}

/**
 * Show seconds around the freshness boundary, including the five-second grace period.
 * @param {number} ms
 */
export function formatSampleAge(ms) {
  const seconds = Math.ceil(ms / 1000);
  return seconds >= 60 && seconds < 3600 && seconds % 60
    ? `${Math.floor(seconds / 60)} min ${seconds % 60} s`
    : formatDuration(seconds * 1000);
}

/**
 * The server's stale flag is based on each process's own interval. The
 * side-by-side cards use the same window for both ages instead.
 *
 * @param {Partial<ResourceCurrentProcess> & { age_ms?: number | null, stale_after_ms?: number | null } | null | undefined} current
 * @param {number | null | undefined} generatedAtMs
 * @param {number} [nowMs]
 * @param {number} [sharedWindowMs]
 * @returns {"unavailable" | "stale" | "fresh"}
 */
export function resourceFreshness(current, generatedAtMs, nowMs = Date.now(), sharedWindowMs) {
  if (!current || current.availability !== "available") return "unavailable";
  if (sharedWindowMs == null && current.stale) return "stale";
  const ageMs = resourceAgeMs(current.age_ms, generatedAtMs, nowMs);
  return ageMs == null || ageMs > (sharedWindowMs ?? current.stale_after_ms ?? 0) ? "stale" : "fresh";
}

/**
 * @param {number | null | undefined} bytes
 * @returns {string | null}
 */
export function formatMemoryMiB(bytes) {
  if (typeof bytes !== "number" || !Number.isFinite(bytes)) return null;
  const mib = bytes / BYTES_PER_MIB;
  if (mib > 0 && mib < 0.01) return "<0.01 MiB";
  return `${memoryMibFormat.format(mib)} MiB`;
}
