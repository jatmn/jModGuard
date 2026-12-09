/**
 * Pure locale-independent integer grouping shared by charts and resource views.
 */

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
