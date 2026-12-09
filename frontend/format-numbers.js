/**
 * Pure locale-independent integer grouping, compact count formatting, and
 * period-over-period delta math shared by charts, platform analytics, and
 * resource views.
 */

/**
 * @typedef {{
 *   diff: number,
 *   text: string,
 *   exact: string,
 *   direction: "up" | "down" | "flat",
 * }} DeltaSummary
 */

/** @type {readonly (readonly [number, string])[]} */
const COMPACT_UNITS = [
  [1e12, "T"],
  [1e9, "B"],
  [1e6, "M"],
  [1e3, "k"],
];

/** @param {number} value */
function groupDigits(value) {
  return String(value).replace(/\B(?=(\d{3})+(?!\d))/g, ",");
}

// Exact integer with thousands separators, independent of the browser locale.
/** @param {unknown} value */
export function formatExact(value) {
  const n = Math.trunc(Number(value) || 0);
  return (n < 0 ? "\u2212" : "") + groupDigits(Math.abs(n));
}

// Short integer for tiles and axes: at most five characters plus the sign, so
// tiles never wrap. Exact values stay in titles and accessible labels.
/** @param {unknown} value */
export function formatCount(value) {
  const n = Math.trunc(Number(value) || 0);
  const abs = Math.abs(n);
  const sign = n < 0 ? "\u2212" : "";
  if (abs < 10000) return formatExact(n);
  for (const [size, unit] of COMPACT_UNITS) {
    if (abs >= size) {
      const scaled = abs / size;
      const text = scaled >= 100 ? String(Math.floor(scaled)) : (Math.floor(scaled * 10) / 10).toFixed(1).replace(/\.0$/, "");
      return `${sign}${text}${unit}`;
    }
  }
  return sign + String(abs);
}

// Change against the previous window of the same length. `previous` is null
// when that window is not fully recorded.
/**
 * @param {unknown} current
 * @param {unknown} previous
 * @returns {DeltaSummary | null}
 */
export function formatDelta(current, previous) {
  if (previous == null) return null;
  const diff = (Number(current) || 0) - (Number(previous) || 0);
  const text = diff === 0 ? "±0" : `${diff > 0 ? "+" : "\u2212"}${formatCount(Math.abs(diff))}`;
  const exact = diff === 0 ? "no change" : `${diff > 0 ? "up" : "down"} ${formatExact(Math.abs(diff))}`;
  return { diff, text, exact, direction: diff > 0 ? "up" : diff < 0 ? "down" : "flat" };
}
