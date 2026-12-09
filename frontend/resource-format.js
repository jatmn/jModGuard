/**
 * Pure Bot Resources formatting, scaling, freshness, and billing math (#652).
 */

export const RESOURCES_HELP = [
  "CPU and memory readings and limits come from the cgroups sampled by the bot and API.",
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
export const ESTIMATE_HOURS_30_DAYS = 30 * 24;

const memoryMibFormat = new Intl.NumberFormat("en-US", { maximumFractionDigits: 2 });
const hourlyCostFormat = new Intl.NumberFormat("en-US", { maximumFractionDigits: 8 });

/** @type {readonly (readonly [number, string])[]} */
const BYTE_UNITS = [
  [1e9, "GB"],
  [1e6, "MB"],
  [1e3, "KB"],
];

/** @param {number} value */
function formatWholeNumber(value) {
  const n = Math.trunc(Number(value) || 0);
  const grouped = String(Math.abs(n)).replace(/\B(?=(\d{3})+(?!\d))/g, ",");
  return (n < 0 ? "\u2212" : "") + grouped;
}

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
  return value >= 100 ? formatWholeNumber(Math.round(value)) : value >= 10 ? value.toFixed(1) : value.toFixed(2);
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

/**
 * CPU as a percentage of the container quota when one exists, otherwise of
 * one CPU. Tenths of a percent of one CPU come from the API.
 *
 * @param {"Unlimited" | { Millicores?: number | null } | string | null | undefined} limit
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
 * @param {number} divisor
 * @returns {number | null}
 */
export function cpuPercent(tenths, divisor) {
  return tenths == null ? null : tenths / 10 / divisor;
}

/** @param {number | null | undefined} value */
export function formatResourcePercent(value) {
  return value == null ? "—" : `${formatRate(value)}%`;
}

/**
 * @param {{ limit?: { Bytes?: number | null } | string | null } | null | undefined} memory
 * @returns {number | null}
 */
export function memoryLimitBytes(memory) {
  const limit = memory?.limit;
  return limit && typeof limit === "object" ? (limit.Bytes ?? null) : null;
}

/**
 * The snapshot is fresh only while the response itself is recent.
 *
 * @param {{ availability?: string | null, stale?: boolean, age_ms?: number | null, stale_after_ms?: number | null } | null | undefined} current
 * @param {number | null | undefined} generatedAtMs
 * @param {number} [nowMs]
 * @returns {"unavailable" | "stale" | "fresh"}
 */
export function resourceFreshness(current, generatedAtMs, nowMs = Date.now()) {
  if (!current || current.availability !== "available") return "unavailable";
  const drift = generatedAtMs ? Math.max(0, nowMs - generatedAtMs) : 0;
  return current.stale || (current.age_ms ?? Infinity) + drift > (current.stale_after_ms ?? 0) ? "stale" : "fresh";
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

/**
 * @param {number} bytes
 * @param {number} blockMib
 */
export function memoryBlocks(bytes, blockMib) {
  const blockBytes = blockMib * BYTES_PER_MIB;
  const count = Math.max(1, Math.ceil(bytes / blockBytes));
  const remaining = count * blockBytes - bytes;
  const headroom = Math.floor((remaining / BYTES_PER_MIB) * 100) / 100;
  return {
    count,
    capacity: count * blockMib,
    headroom: remaining > 0 && headroom === 0 ? "<0.01 MiB" : `${memoryMibFormat.format(headroom)} MiB`,
  };
}

/**
 * @param {number | null | undefined} hourly
 * @param {number} hours
 * @returns {string | null}
 */
export function hostingCost(hourly, hours) {
  if (hourly == null) return null;
  const cost = hourly * hours;
  if (!Number.isFinite(cost)) return null;
  const minimum = hours === 1 ? 0.00000001 : 0.01;
  const formatted = hours === 1 ? hourlyCostFormat.format(cost) : cost.toFixed(2);
  return cost > 0 && cost < minimum ? `<$${minimum.toFixed(hours === 1 ? 8 : 2)}` : `$${formatted}`;
}
