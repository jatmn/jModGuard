// Pure Bunny cost estimate formatting and aggregation helpers shared by
// frontend/app.js and contract/unit tests.

/**
 * @typedef {import("./api-types.d.ts").BunnyCpuAveragesWire} BunnyCpuAveragesWire
 * @typedef {import("./api-types.d.ts").BunnyCurrentCostWire} BunnyCurrentCostWire
 * @typedef {import("./api-types.d.ts").BunnyHistoryMonthWire} BunnyHistoryMonthWire
 * @typedef {"magic_containers" | "database" | "storage" | "cdn"} BunnyCostServiceKey
 * @typedef {readonly [BunnyCostServiceKey, string, string]} BunnyCostServiceSpec
 */

/** @type {readonly BunnyCostServiceSpec[]} */
export const BUNNY_COST_SERVICES = [
  ["magic_containers", "Magic Containers", "accent"],
  ["database", "Database", "ok"],
  ["storage", "Storage", "warn"],
  ["cdn", "CDN", "muted"],
];

/** @type {Record<string, string>} */
export const BUNNY_UNAVAILABLE_MESSAGES = {
  invalid_collector_configuration: "Check the scoped statistics keys and resource IDs, then restart the API.",
  collector_start_failed: "The Bunny statistics collector could not start. Check the API logs.",
};

const bunnyCpuFormat = new Intl.NumberFormat("en-US", { maximumFractionDigits: 2 });
const bunnyUsdFormat = new Intl.NumberFormat("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 });

/** @param {number | null | undefined} amount */
export function bunnyUsd(amount) {
  if (typeof amount !== "number" || !Number.isFinite(amount) || amount < 0) return "Not available";
  if (amount > 0 && amount < 0.01) return "<$0.01";
  return `$${bunnyUsdFormat.format(amount)}`;
}

/** @param {BunnyCpuAveragesWire | null | undefined} cpu */
export function bunnyCpuAverageText(cpu) {
  if (!cpu) return "Not available";
  const min = bunnyCpuFormat.format(cpu.min);
  const max = bunnyCpuFormat.format(cpu.max);
  return min === max ? min : `${min}–${max}`;
}

/** @param {readonly (number | null | undefined)[]} amounts */
export function sumBunnyEstimates(amounts) {
  const available = /** @type {number[]} */ (
    amounts.filter((amount) => typeof amount === "number" && Number.isFinite(amount))
  );
  return available.length ? available.reduce((sum, amount) => sum + amount, 0) : null;
}

/** @param {Pick<BunnyCurrentCostWire, "status" | "last_updated_secs"> | null | undefined} service */
export function bunnyRefreshStatus(service) {
  if (service?.status === "available") return null;
  if (service?.status === "partial") return "Some configured figures are unavailable";
  return service?.last_updated_secs ? "Not available · last successful figures shown" : "Not available";
}

/** @param {string | null | undefined} reason */
export function bunnyUnavailableMessage(reason) {
  return (reason && Object.hasOwn(BUNNY_UNAVAILABLE_MESSAGES, reason)
    ? BUNNY_UNAVAILABLE_MESSAGES[reason]
    : undefined) ?? "Bunny statistics could not be read. Check the API logs.";
}

/**
 * @param {readonly BunnyHistoryMonthWire[]} history
 * @param {readonly BunnyCostServiceSpec[]} services
 * @param {readonly BunnyCostServiceSpec[]} configured
 */
export function bunnyHistoryRows(history, services, configured) {
  return history.map((month) => {
    const parts = services.map(([key, label, tone]) => {
      const cost = month[key];
      // A month can combine a known estimate with another resource's unknown egress rate.
      const value = cost?.usd ?? null;
      return {
        key,
        label,
        tone,
        value,
        partial: Boolean(cost?.partial || (key === "magic_containers" && typeof value === "number" && Number.isFinite(value))),
        changed: cost?.resource_changed === true,
        display: !cost?.egress_rate_unknown
          ? bunnyUsd(value)
          : typeof value === "number" && Number.isFinite(value)
            ? `${bunnyUsd(value)} + unknown egress rate`
            : "Unknown egress rate",
      };
    });
    return {
      month: month.month,
      parts,
      subtotal: sumBunnyEstimates(parts.map((part) => part.value)),
      unknown: configured.some(([key]) => {
        const entry = month[key];
        return Boolean(entry?.egress_rate_unknown || typeof entry?.usd !== "number" || !Number.isFinite(entry.usd));
      }),
    };
  });
}
