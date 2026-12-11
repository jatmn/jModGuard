/**
 * Owner operations UI tabs (#613 Database Usage, #618 Platform Analytics,
 * #652 Bot Resources & Bunny cost estimates).
 */
import React, { useEffect, useRef, useState } from "react";
import { Badge, Box, Button, NativeSelect, Table, TextInput, UnstyledButton } from "../tools/webui/mantine.js";
import {
  CapacityGauge,
  EnforcementChart,
  KpiTile,
  MembershipChart,
  RESOURCE_RANGES,
  RangeSelector,
  RankList,
  ResourceChart,
  ResourceRangeSelector,
  ShareBar,
  sumSeries,
} from "./charts.js";
import {
  BUNNY_COST_SERVICES,
  bunnyCpuAverageText,
  bunnyHistoryRows,
  bunnyRefreshStatus,
  bunnyUnavailableMessage,
  bunnyUsd,
  sumBunnyEstimates,
} from "./costs-model.js";
import { formatCount, formatDelta, formatExact } from "./format-numbers.js";
import { Icon } from "./icons.js";
import { noAutofill } from "./no-autofill.js";
import {
  PLATFORM_HELP,
  PLATFORM_METRICS,
  PLATFORM_SERVER_FILTERS,
  PLATFORM_SORTS,
  platformMemberStatus,
  platformRankings,
  platformRows,
  platformServerLabel,
  sharePercentText,
} from "./platform-model.js";
import {
  ESTIMATE_HOURS_30_DAYS,
  RESOURCES_HELP,
  RESOURCE_PROCESSES,
  UNAVAILABLE,
  cpuPercent,
  cpuScale,
  formatBytes,
  formatDuration,
  formatInstant,
  formatMemoryMiB,
  formatRate,
  formatResourcePercent,
  hostingCost,
  memoryBlocks,
  memoryLimitBytes,
  resourceFreshness,
} from "./resource-format.js";
import {
  SentinelCard,
  ServerIcon,
  analyticsPanel,
  helpTooltip,
  memberImportLink,
  ownerAccessRequired,
  pageHeader,
  resourceFacts,
  resourceMetric,
  resourceValue,
  usageMetric,
} from "./ui-primitives.js";
import {
  USAGE_FILL_TONES,
  USAGE_HEALTH,
  USAGE_HELP,
  thresholdMB,
  usageAge,
  usageFacts,
  usageLimits,
  usageMB,
  usageTitle,
} from "./usage-model.js";
import { runningNetShape, toTrendPoints } from "./workspace-model.js";

const h = React.createElement;

/**
 * @typedef {import("./api-types.d.ts").DatabaseUsageOverviewResponseWire} DatabaseUsageOverviewResponseWire
 * @typedef {import("./api-types.d.ts").DatabaseUsageRecordWire} DatabaseUsageRecordWire
 * @typedef {import("./api-types.d.ts").PlatformAnalyticsResponseWire} PlatformAnalyticsResponseWire
 * @typedef {import("./api-types.d.ts").PlatformMembersResponseWire} PlatformMembersResponseWire
 * @typedef {import("./api-types.d.ts").ResourceDiskUse} ResourceDiskUse
 * @typedef {import("./api-types.d.ts").ResourceCurrentAvailable} ResourceCurrentAvailable
 * @typedef {import("./api-types.d.ts").ResourceCurrentProcess} ResourceCurrentProcess
 * @typedef {import("./api-types.d.ts").BunnyCostProviderWire} BunnyCostProviderWire
 * @typedef {import("./api-types.d.ts").BunnyCostReportWire} BunnyCostReportWire
 * @typedef {import("./api-types.d.ts").BunnyCurrentCostWire} BunnyCurrentCostWire
 * @typedef {import("./costs-model.js").BunnyCostServiceSpec} BunnyCostServiceSpec
 * @typedef {import("./platform-model.js").PlatformMetricKey} PlatformMetricKey
 * @typedef {import("./platform-model.js").PlatformRow} PlatformRow
 * @typedef {import("./usage-model.js").UsageHealthEntry} UsageHealthEntry
 * @typedef {import("./members-model.js").MemberDirectoryBadge} MemberDirectoryBadge
 */

/**
 * @typedef {{
 *   id?: string,
 *   size?: string,
 *   disabled?: boolean,
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 *   children?: React.ReactNode,
 * }} OwnerActionButtonProps
 */

/**
 * @template T
 * @typedef {{
 *   loading: boolean,
 *   data: T | null,
 *   error: (Error & { status?: number }) | null,
 *   refresh: () => void,
 * }} ApiReadHookResult
 */

/**
 * @typedef {{
 *   minutes?: number,
 *   cpu_avg_tenths?: number | null,
 *   cpu_max_tenths?: number | null,
 *   memory_avg_bytes?: number | null,
 *   memory_max_bytes?: number | null,
 *   p95_ms?: number | null,
 *   rates?: Record<string, number | null | undefined>,
 *   gauges?: Record<string, number | null | undefined>,
 * }} ResourceHistoryPoint
 */

/**
 * @typedef {{
 *   minutes?: number,
 *   points?: ResourceHistoryPoint[],
 *   cpu_peak_tenths?: number | null,
 *   memory_peak_bytes?: number | null,
 *   restarts?: number | null,
 *   p50_ms?: number | null,
 *   p95_ms?: number | null,
 *   per_minute?: Record<string, number | null | undefined>,
 *   totals?: Record<string, number | null | undefined>,
 *   breakdowns?: Record<string, ReadonlyArray<readonly [string, number]>>,
 * }} ResourceProcessHistory
 */

/**
 * @typedef {{
 *   current?: ResourceCurrentProcess | null,
 *   history?: ResourceProcessHistory | null,
 * }} ResourceProcessSnapshot
 */

/**
 * @typedef {{
 *   generated_at_ms: number,
 *   from_secs: number,
 *   to_secs: number,
 *   span_secs?: number,
 *   history_status?: string,
 *   memory_billing?: {
 *     block_mib?: number,
 *     rates?: {
 *       memory_usd_per_block_hour: number,
 *       cpu_usd_per_core_hour: number,
 *     } | null,
 *   } | null,
 *   cgroup_relation?: {
 *     memory?: string,
 *     cpu?: string,
 *   } | null,
 *   combined_memory_peak?: {
 *     peak_bytes?: number | null,
 *     periods?: number | null,
 *     total_periods?: number | null,
 *   } | null,
 *   provider?: BunnyCostProviderWire | null,
 *   processes?: Partial<Record<"bot" | "api", ResourceProcessSnapshot>>,
 * }} OwnerResourcesSnapshot
 */

/**
 * @typedef {{
 *   ActionButton: React.ComponentType<OwnerActionButtonProps>,
 *   apiRead: <T = unknown>(path: string, signal?: AbortSignal) => Promise<T>,
 *   useApiRead: <T = unknown>(path: string | null, options?: { retainData?: boolean }) => ApiReadHookResult<T>,
 *   isBotOwner: () => boolean,
 *   navigate: (tab: string, destination?: URLSearchParams | null) => unknown,
 *   memberDirectoryBadge: (directory: { coverage?: string | null } | null | undefined, guildId: string, importingLabel?: string) => MemberDirectoryBadge | null,
 * }} OwnerOpsDeps
 */

// ---------------------------------------------------------------------------
// Database Usage (#613): one at-a-glance card per physical database. The API
// stays authoritative; an unknown measurement is never drawn as free capacity.
// Pure threshold/fact math lives in ./usage-model.js.
// ---------------------------------------------------------------------------

/**
 * @param {{
 *   database: DatabaseUsageRecordWire,
 *   stale: boolean,
 *   revision: number,
 *   apiRead: OwnerOpsDeps["apiRead"],
 *   ActionButton: OwnerOpsDeps["ActionButton"],
 * }} props
 */
export function UsageCard({ database: initial, stale, revision, apiRead, ActionButton }) {
  /** @type {[{ database: DatabaseUsageRecordWire, revision: number, source: DatabaseUsageRecordWire } | null, React.Dispatch<React.SetStateAction<{ database: DatabaseUsageRecordWire, revision: number, source: DatabaseUsageRecordWire } | null>>]} */
  const [detail, setDetail] = useState(/** @type {{ database: DatabaseUsageRecordWire, revision: number, source: DatabaseUsageRecordWire } | null} */ (null));
  /** @type {[{ kind: "idle" | "loading" } | { kind: "failed", message: string }, React.Dispatch<React.SetStateAction<{ kind: "idle" | "loading" } | { kind: "failed", message: string }>>]} */
  const [detailRead, setDetailRead] = useState(/** @type {{ kind: "idle" | "loading" } | { kind: "failed", message: string }} */ ({ kind: "idle" }));
  const currentRevision = useRef(revision);
  currentRevision.current = revision;
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  // A detail read replaces only the aggregate sample it was requested from.
  const database = detail?.source === initial ? detail.database : initial;
  const oldSample = stale && detail?.revision !== revision;
  /** @type {UsageHealthEntry} */
  const health = USAGE_HEALTH[database.status] || { label: "Unknown", tone: "neutral", state: "Unknown" };
  const limits = usageLimits(database);
  const usage = database.usage;
  const allocated = usage?.allocated_bytes ?? null;
  const percent = allocated == null ? null : database.percent_of_limit ?? (allocated * 100) / limits.limit;
  const next = allocated == null ? null : limits.marks.find((mark) => allocated < mark.bytes);
  const title = usageTitle(database);
  const headingId = `usage-${database.id}`;
  const figures = allocated == null || percent == null
    ? [h("strong", { key: "size", className: "du-size" }, "Allocation unknown"), h("span", { key: "note" }, "Not counted as free capacity")]
    : [
        h("strong", { key: "size", className: "du-size" }, `${usageMB(allocated)} allocated`),
        h("span", { key: "percent" }, `${percent.toFixed(2)}% of ${thresholdMB(limits.limit)}`),
        h("span", { key: "next" }, next ? `${usageMB(next.bytes - allocated)} to ${next.name} (${thresholdMB(next.bytes)})` : "At or over the hard limit"),
      ];
  const thresholds = limits.marks.map((mark) => `${mark.name} ${thresholdMB(mark.bytes)}`).join(", ");
  const gaugeSummary = allocated == null || percent == null
    ? `${title}: allocation unknown, not counted as free capacity. Thresholds: ${thresholds}.`
    : `${title}: ${usageMB(allocated)} allocated, ${percent.toFixed(2)}% of the ${thresholdMB(limits.limit)} limit. Thresholds: ${thresholds}.`;
  const now = Date.now();
  const measurement = database.measurement;
  const measured = usageAge(measurement?.sampled_at, now);
  const lastSuccess = usageAge(measurement?.last_success_at, now);
  /** @param {number | null | undefined} seconds */
  const stamp = (seconds) => (seconds ? new Date(seconds * 1000).toLocaleString(undefined, { timeZoneName: "short" }) : "unavailable");
  const freshness = measured
    ? `Measured ${measured}${lastSuccess && measurement?.last_success_at !== measurement?.sampled_at ? ` · last success ${lastSuccess}` : ""}`
    : lastSuccess ? `Last success ${lastSuccess}` : "Not measured";
  const pages = usage?.page_count;
  const free = usage?.freelist_count;
  const pageMetric = pages != null && free != null
    ? usageMetric(
        "Pages",
        h(ShareBar, {
          total: pages,
          parts: [{ key: "used", value: pages - free, tone: "accent" }, { key: "free", value: free, tone: "muted" }],
          summary: `Pages: ${formatExact(pages - free)} in use and ${formatExact(free)} reusable of ${formatExact(pages)}.`,
        }),
        [
          h("span", { key: "used", className: "du-legend du-tone-accent" }, `${formatExact(pages - free)} used`),
          h("span", { key: "free", className: "du-legend du-tone-muted" }, `${formatExact(free)} reusable`),
          ` of ${formatExact(pages)}${usage?.page_size != null ? ` × ${formatExact(usage.page_size)} B` : ""}`,
        ],
      )
    : usageMetric("Pages", h(ShareBar, { total: 1, parts: [], unknown: true, summary: "Page counts unavailable." }), "Page counts unavailable");
  const estimate = database.snapshot_usage_estimate_bytes;
  const snapshotMetric = database.kind === "guild" &&
    usageMetric(
      "Snapshots",
      h(ShareBar, {
        total: limits.snapshots,
        unknown: estimate == null,
        parts: estimate == null ? [] : [{ key: "estimate", value: estimate, tone: "accent" }],
        summary: estimate == null
          ? `Snapshot footprint unknown; budget ${thresholdMB(limits.snapshots)}.`
          : `Snapshot footprint estimate ${usageMB(estimate)} of the ${thresholdMB(limits.snapshots)} budget.`,
      }),
      estimate == null
        ? `Footprint unknown · ${thresholdMB(limits.snapshots)} budget`
        : `${usageMB(estimate)} of ${thresholdMB(limits.snapshots)} budget (${((estimate * 100) / limits.snapshots).toFixed(2)}%; conservative logical estimate)`,
    );
  const facts = usageFacts(database, health, limits, now);
  const showBreakdown = async () => {
    const asked = revision;
    const source = initial;
    setDetailRead({ kind: "loading" });
    try {
      /** @type {DatabaseUsageRecordWire} */
      const updated = await apiRead(`/api/database-usage/${encodeURIComponent(database.id)}`);
      if (!mounted.current) return;
      if (asked === currentRevision.current) setDetail({ database: updated, revision: asked, source });
      setDetailRead({ kind: "idle" });
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      if (mounted.current) setDetailRead(asked === currentRevision.current ? { kind: "failed", message } : { kind: "idle" });
    }
  };
  return h(
    SentinelCard,
    { component: "section", className: "du-card", "aria-labelledby": headingId, "data-usage-stale": oldSample ? "1" : undefined },
    h(
      "div",
      { className: "sf-card-body" },
      h(
        "header",
        { className: "du-head" },
        h("h3", { id: headingId, className: "du-title" }, title),
        h(Badge, { component: "span", className: `badge${health.tone !== "neutral" ? ` badge-${health.tone}` : ""} du-health`, title: health.state }, health.label),
        h("span", { className: "du-chip", title: `Measured: ${stamp(measurement?.sampled_at)}. Last successful sample: ${stamp(measurement?.last_success_at)}.` }, freshness),
      ),
      oldSample && h("p", { className: "du-stale" }, "Stale: the latest usage refresh failed. These figures are not a current capacity sample."),
      h("p", { className: "du-figures" }, ...figures),
      h(CapacityGauge, { used: allocated, limit: limits.limit, marks: limits.marks, tone: USAGE_FILL_TONES[health.tone], summary: gaugeSummary }),
      h(
        "div",
        { className: "du-metrics" },
        pageMetric,
        snapshotMetric,
        usageMetric("Trend", h("span", { className: "du-trend-empty" }), "No usage history recorded yet"),
      ),
      h(
        "details",
        { className: "du-details" },
        h("summary", null, "Details"),
        h("dl", { className: "du-facts" }, ...facts.known.map(([label, value]) => h("div", { key: label }, h("dt", null, label), h("dd", null, value)))),
        facts.unknown.length > 0 && h("p", { className: "du-unknown" }, `Not measured or unknown: ${facts.unknown.join(", ")}.`),
        h(
          "div",
          { className: "du-detail-actions" },
          h(ActionButton, { size: "sm", disabled: detailRead.kind === "loading", onClick: () => { showBreakdown(); } }, "Show current breakdown"),
          detailRead.kind === "failed" && h("span", { className: "err", role: "status" }, `Breakdown unavailable: ${detailRead.message}`),
        ),
      ),
    ),
  );
}

/**
 * @param {{
 *   apiRead: OwnerOpsDeps["apiRead"],
 *   ActionButton: OwnerOpsDeps["ActionButton"],
 * }} props
 */
function DatabaseUsage({ apiRead, ActionButton }) {
  /** @typedef {{ snapshot: DatabaseUsageOverviewResponseWire | null, freshness: "fresh" | "stale", revision: number, error: Error | null }} UsageViewState */
  const [view, setView] = useState(/** @type {UsageViewState} */ ({ snapshot: null, freshness: "fresh", revision: 0, error: null }));
  /** @type {React.MutableRefObject<Promise<void> | null>} */
  const flight = useRef(null);
  const mounted = useRef(true);
  // Overlapping refreshes share one read. A failed read keeps the last
  // successful figures, marked stale, instead of clearing them.
  const refresh = () => {
    if (flight.current) return flight.current;
    // Re-render relative sample ages even while a visibility-triggered read waits.
    setView((current) => ({ ...current }));
    flight.current = /** @type {Promise<DatabaseUsageOverviewResponseWire>} */ (apiRead("/api/database-usage"))
      .then((snapshot) => {
        if (mounted.current && document.visibilityState !== "hidden") setView((current) => ({ snapshot, freshness: "fresh", revision: current.revision + 1, error: null }));
      })
      .catch((error) => {
        const err = error instanceof Error ? error : new Error(String(error));
        if (mounted.current) setView((current) => ({ ...current, freshness: "stale", revision: current.revision + 1, error: err }));
      })
      .finally(() => {
        flight.current = null;
      });
    return flight.current;
  };
  useEffect(() => {
    mounted.current = true;
    /** @type {ReturnType<typeof setTimeout> | undefined} */
    let timer;
    const poll = () => {
      clearTimeout(timer);
      if (!mounted.current || document.visibilityState === "hidden") return;
      refresh().finally(() => {
        clearTimeout(timer);
        if (mounted.current && document.visibilityState !== "hidden") timer = setTimeout(poll, 60000);
      });
    };
    const visible = () => {
      clearTimeout(timer);
      if (document.visibilityState !== "hidden") poll();
    };
    poll();
    document.addEventListener("visibilitychange", visible);
    return () => {
      mounted.current = false;
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", visible);
    };
  }, []);
  const snapshot = view.snapshot;
  const databases = snapshot?.databases ?? [];
  // Keep chart-page on chart roots for embedded clients still using the previous stylesheet.
  return h(
    "div",
    { className: "contents chart-page" },
    pageHeader(
      "Database Usage",
      snapshot ? `Response ${usageAge(snapshot.generated_at, Date.now()) ?? "time unknown"} · catalog ${snapshot.catalog_status || "unknown"}` : "Every physical database",
      h(ActionButton, { id: "refresh-usage", size: "sm", onClick: () => { refresh(); } }, "Refresh"),
      helpTooltip("About database usage", USAGE_HELP),
    ),
    view.error &&
      h(
        Box,
        { component: "p", id: "usage-status", className: "alert alert-warning", role: "status" },
        snapshot
          ? `Usage refresh failed: ${view.error.message}. The figures below are from the last successful response.`
          : `Database usage unavailable: ${view.error.message}`,
      ),
    !snapshot && !view.error && h("p", { className: "muted", role: "status", "aria-busy": "true" }, "Loading database usage…"),
    snapshot && !databases.length && h("p", { className: "muted" }, "No databases reported."),
    h(
      "div",
      { id: "usage-cards", className: "du-grid" },
      databases.map((database) => h(UsageCard, { key: database.id, database, stale: view.freshness === "stale", revision: view.revision, apiRead, ActionButton })),
    ),
  );
}

// ---------------------------------------------------------------------------
// Platform analytics (#618): historical activity is range-dependent, while
// current directory coverage stays with the mounted owner page.
// Pure row projection, share math, and rankings live in ./platform-model.js.
// ---------------------------------------------------------------------------

/**
 * @param {{
 *   rows: PlatformRow[],
 *   totals: Partial<Record<PlatformMetricKey, number>>,
 *   rangeLabel: string,
 *   memberDirectoryBadge: OwnerOpsDeps["memberDirectoryBadge"],
 * }} props
 */
export function PlatformServerTable({ rows, totals, rangeLabel, memberDirectoryBadge }) {
  const [query, setQuery] = useState("");
  const [filter, setFilter] = useState("all");
  /** @type {[{ key: keyof typeof PLATFORM_SORTS, direction: "ascending" | "descending" }, React.Dispatch<React.SetStateAction<{ key: keyof typeof PLATFORM_SORTS, direction: "ascending" | "descending" }>>]} */
  const [sort, setSort] = useState(/** @type {{ key: keyof typeof PLATFORM_SORTS, direction: "ascending" | "descending" }} */ ({ key: "actions", direction: "descending" }));
  const needle = query.trim().toLowerCase();
  const shown = rows
    .filter((row) => !needle || platformServerLabel(row).toLowerCase().includes(needle) || row.guild_id.includes(needle))
    .filter((row) => {
      if (filter === "active") return Boolean(row.active);
      if (filter === "departed") return !row.active;
      if (filter === "activity") return row.actions > 0 || PLATFORM_METRICS.some(([field]) => (row[field] ?? 0) > 0);
      if (filter === "directory") return Boolean(row.coverage);
      return true;
    })
    .sort((a, b) => {
      const key = PLATFORM_SORTS[sort.key];
      if (!key) return a.guild_id.localeCompare(b.guild_id);
      const [x, y] = [key(a), key(b)];
      const order = x < y ? -1 : x > y ? 1 : 0;
      return (sort.direction === "ascending" ? order : -order) || a.guild_id.localeCompare(b.guild_id);
    });
  /**
   * @param {keyof typeof PLATFORM_SORTS} key
   * @param {string} label
   */
  const header = (key, label) =>
    h(
      Table.Th,
      { key, scope: "col", "aria-sort": sort.key === key ? sort.direction : "none" },
      h(
        UnstyledButton,
        {
          type: "button",
          className: "pa-sort",
          onClick: () =>
            setSort((current) => ({
              key,
              direction: current.key === key ? (current.direction === "descending" ? "ascending" : "descending") : key === "name" ? "ascending" : "descending",
            })),
        },
        label,
        sort.key === key
          ? h(Icon, { name: sort.direction === "descending" ? "chevron-down" : "chevron-up", intent: "neutral", className: "pa-sort-mark" })
          : h("span", { className: "pa-sort-mark", "aria-hidden": "true" }),
      ),
    );
  /**
   * @param {PlatformRow} row
   * @param {PlatformMetricKey} field
   * @param {string} color
   */
  const metricCell = (row, field, color) => {
    const value = row[field] ?? 0;
    const total = totals[field] ?? 0;
    const share = total ? (value * 100) / total : 0;
    return h(
      Table.Td,
      { key: field, className: "pa-metric", title: `${formatExact(value)} · ${sharePercentText(value, total)} of fleet` },
      h("span", { className: "pa-num" }, formatCount(value)),
      h("span", { className: `pa-share ${color}`, "aria-hidden": "true" }, value > 0 ? h("span", { className: "pa-share-fill", style: { width: `${Math.max(3, share).toFixed(1)}%` } }) : null),
    );
  };
  return h(
    "div",
    { className: "pa-servers" },
    h(
      "div",
      { className: "pa-controls" },
      h(TextInput, noAutofill({
        size: "sm",
        type: "search",
        placeholder: "Filter by name or ID",
        "aria-label": "Filter servers",
        value: query,
        onChange: (/** @type {React.ChangeEvent<HTMLInputElement>} */ event) => setQuery(event.target.value),
      })),
      h(
        NativeSelect,
        {
          size: "sm",
          "aria-label": "Server status",
          value: filter,
          onChange: (/** @type {React.ChangeEvent<HTMLSelectElement>} */ event) => setFilter(event.target.value),
        },
        ...PLATFORM_SERVER_FILTERS.map(([value, label]) => h("option", { key: value, value }, label)),
      ),
      h("span", { className: "pa-count muted", role: "status" }, `${shown.length} of ${rows.length} servers`),
    ),
    h(
      "div",
      { className: "table-scroll", tabIndex: 0, role: "region", "aria-label": "Servers" },
      h(
        Table,
        { className: "pa-table" },
        h(
          Table.Thead,
          null,
          h(Table.Tr, null, header("name", "Server"), header("members", "Members"), header("actions", "Actions"), ...PLATFORM_METRICS.map(([field, label]) => header(field, label))),
        ),
        h(
          Table.Tbody,
          null,
          shown.length
            ? shown.map((row) => {
                const delta = formatDelta(row.actions, row.previousActions);
                const coverage = row.coverage === "outside_snapshot"
                  ? { label: "not in snapshot", tone: "warn", title: "This server was outside the saved member totals. Refresh to include it." }
                  : memberDirectoryBadge(row.directory || { coverage: row.coverage }, row.guild_id);
                return h(
                  Table.Tr,
                  { key: row.guild_id },
                  h(
                    Table.Th,
                    { scope: "row", title: `${platformServerLabel(row)} (${row.guild_id})` },
                    h(
                      "div",
                      { className: "pa-server" },
                      h(ServerIcon, { guild: { id: row.guild_id, icon: row.icon_hash, name: row.name } }),
                      h(
                        "span",
                        { className: "pa-server-text" },
                        h("span", { className: "pa-server-name" }, row.name || "Unknown server"),
                        h("span", { className: "pa-server-id mono" }, row.guild_id),
                      ),
                      !row.active && h(Badge, { component: "span", className: "badge" }, "Departed"),
                    ),
                  ),
                  h(
                    Table.Td,
                    { className: "pa-metric" },
                    h("span", { className: "pa-num", title: row.members == null ? undefined : formatExact(row.members) }, row.active ? (row.members == null ? "—" : formatCount(row.members)) : "—"),
                    coverage && h("span", { className: `an-badge an-badge-${coverage.tone}`, title: coverage.title }, coverage.label),
                    memberImportLink(coverage),
                  ),
                  h(
                    Table.Td,
                    { className: "pa-metric", title: delta ? `${formatExact(row.actions)} actions, ${delta.exact} vs previous ${rangeLabel}` : `${formatExact(row.actions)} actions` },
                    h("span", { className: "pa-num" }, formatCount(row.actions)),
                    delta && h("span", { className: `an-delta an-delta-${delta.direction}` }, delta.text),
                  ),
                  ...PLATFORM_METRICS.map(([field, , color]) => metricCell(row, field, color)),
                );
              })
            : h(Table.Tr, null, h(Table.Td, { colSpan: 3 + PLATFORM_METRICS.length, className: "muted" }, rows.length ? "No servers match this filter." : "No servers yet.")),
        ),
      ),
    ),
  );
}

/**
 * @param {{
 *   useApiRead: OwnerOpsDeps["useApiRead"],
 *   ActionButton: OwnerOpsDeps["ActionButton"],
 *   memberDirectoryBadge: OwnerOpsDeps["memberDirectoryBadge"],
 * }} props
 */
function PlatformAnalytics({ useApiRead, ActionButton, memberDirectoryBadge }) {
  const [days, setDays] = useState(30);
  /** @type {ApiReadHookResult<PlatformAnalyticsResponseWire>} */
  const result = useApiRead(`/api/platform/analytics?days=${days}&include_members=false`, { retainData: true });
  /** @type {ApiReadHookResult<PlatformMembersResponseWire>} */
  const directory = useApiRead("/api/platform/analytics/members", { retainData: true });
  const snapshot = result.data;
  const historyError = result.error;
  const loading = !snapshot && !historyError;
  const failed = !snapshot && Boolean(historyError);
  const rangeLabel = `${days} days`;
  const series = snapshot?.series;
  const points = React.useMemo(() => toTrendPoints(series), [series]);
  const previous = snapshot?.previous ?? null;
  const members = directory.error?.status === 403 ? null : directory.data;
  const membersLoading = !members && directory.loading && !directory.error;
  const snapshotGuildIds = members && "snapshot_guild_ids" in members && Array.isArray(members.snapshot_guild_ids)
    ? new Set(members.snapshot_guild_ids)
    : null;
  const rows = platformRows(snapshot, members, membersLoading, snapshotGuildIds);
  const activeRows = rows.filter((row) => row.active);
  const fleetChanged = Boolean(snapshot && snapshotGuildIds &&
    (activeRows.length !== snapshotGuildIds.size || activeRows.some((row) => row.coverage === "outside_snapshot")));
  /** @type {Record<PlatformMetricKey, number>} */
  const totals = {
    warns: sumSeries(points, "warns"),
    bans: sumSeries(points, "bans"),
    automod: sumSeries(points, "automod"),
    mod_actions: sumSeries(points, "modActions"),
    timeouts: sumSeries(points, "timeouts"),
    joins: sumSeries(points, "joins"),
    leaves: sumSeries(points, "leaves"),
  };
  const rankings = platformRankings(rows, totals);
  /**
   * @param {string} label
   * @param {PlatformMetricKey} field
   * @param {string} color
   */
  const tile = (label, field, color) => {
    const pointKey = field === "mod_actions" ? "modActions" : field;
    return h(KpiTile, {
      key: label,
      label,
      value: totals[field],
      delta: snapshot ? formatDelta(totals[field], previous?.[field]) : null,
      values: snapshot ? points.map((point) => point[pointKey] ?? 0) : undefined,
      color,
      loading,
      unavailable: failed,
      rangeLabel,
    });
  };
  const membersUnavailable = !members || members.status === "unavailable";
  const fleetWarning = fleetChanged ? "Member totals and activity cover different sets of servers. Refresh to update both." : "";
  const memberBadge = fleetChanged && !membersUnavailable
    ? { label: "different server set", tone: "warn", title: fleetWarning }
    : members?.status === "partial" ? { label: "partial", tone: "warn", title: platformMemberStatus(members) } : null;
  const netPrevious = previous?.joins == null || previous?.leaves == null ? null : previous.joins - previous.leaves;
  /** @param {() => React.ReactNode} render */
  const body = (render) =>
    snapshot ? render() : h("p", { className: "an-empty muted", "aria-busy": loading ? "true" : "false" }, failed ? "Unavailable" : "Loading…");
  /**
   * @param {string} title
   * @param {string} id
   * @param {React.ComponentProps<typeof RankList>} props
   */
  const rank = (title, id, props) => analyticsPanel(title, id, body(() => h(RankList, props)), "an-span-4");
  const memberStatus = !membersLoading && members?.status !== "complete" ? platformMemberStatus(members) : "";
  const memberWarning = directory.error
    ? members
      ? `Member totals refresh failed. ${directory.error.message}. Showing the last successful response (stale). ${memberStatus}`.trim()
      : `Member totals unavailable. ${directory.error.message}`
    : "";
  const memberNote = [memberWarning || memberStatus, fleetWarning].filter(Boolean).join(" ");
  const membersCurrent = members && "current" in members ? members.current : 0;
  return h(
    "div",
    { className: "contents chart-page analytics-page" },
    pageHeader(
      "Platform analytics",
      `All servers · last ${rangeLabel} (UTC)`,
      h(RangeSelector, { value: days, onChange: setDays }),
      h(ActionButton, {
        id: "refresh-platform-analytics",
        size: "sm",
        onClick: () => {
          result.refresh();
          directory.refresh();
        },
      }, "Refresh"),
      helpTooltip("About these figures", PLATFORM_HELP),
    ),
    historyError && h(Box, { component: "p", id: "platform-analytics-status", className: "alert alert-warning", role: "status" },
      snapshot
        ? `Platform analytics refresh failed: ${historyError.message}. Showing the last successful response (stale).`
        : `Platform analytics unavailable: ${historyError.message}`),
    memberNote && h("p", { id: "platform-members-status", className: memberWarning ? "alert alert-warning" : "an-note muted", role: "status" }, memberNote),
    h(
      "div",
      { id: "platform-analytics", className: "contents" },
      h(
        SentinelCard,
        { component: "section", className: "an-kpis", "aria-label": `Fleet totals for the last ${rangeLabel}` },
        h(KpiTile, { label: "Servers", value: snapshot?.servers ?? 0, loading, unavailable: failed, rangeLabel }),
        h(KpiTile, { label: "Members", value: membersCurrent, loading: membersLoading, unavailable: membersUnavailable, badge: memberBadge, rangeLabel }),
        h(KpiTile, {
          label: "Net growth",
          value: totals.joins - totals.leaves,
          delta: snapshot ? formatDelta(totals.joins - totals.leaves, netPrevious) : null,
          values: snapshot ? runningNetShape(points) : undefined,
          color: "an-joins",
          loading,
          unavailable: failed,
          rangeLabel,
        }),
        tile("Joins", "joins", "an-joins"),
        tile("Leaves", "leaves", "an-leaves"),
        ...PLATFORM_METRICS.slice(0, 5).map(([field, label, color]) => tile(label, field, color)),
      ),
      h(
        "div",
        { className: "an-grid" },
        analyticsPanel(
          "Enforcement per day",
          "pa-enforcement",
          body(() => (points.length ? h(EnforcementChart, { points }) : h("p", { className: "an-empty muted" }, "No platform trend data recorded yet."))),
          "an-span-7",
        ),
        analyticsPanel(
          "Fleet membership per day",
          "pa-membership",
          body(() => (points.length ? h(MembershipChart, { points }) : h("p", { className: "an-empty muted" }, "No platform trend data recorded yet."))),
          "an-span-5",
        ),
        rank("Most active servers", "pa-most", { label: "Most active servers by actions", empty: "No actions in this range.", rows: rankings.most }),
        rank("Least active servers", "pa-least", { label: "Least active servers by actions", empty: "No active servers.", color: "an-timeouts", rows: rankings.least }),
        rank("Biggest movers", "pa-movers", {
          label: `Largest change in actions vs previous ${rangeLabel}`,
          empty: `No change from the previous ${rangeLabel}.`,
          color: "an-joins",
          rows: rankings.movers,
        }),
        rank("Share of bans", "pa-share-bans", { label: "Share of fleet bans by server", empty: "No bans in this range.", color: "an-bans", rows: rankings.share("bans") }),
        rank("Share of spam hits", "pa-share-spam", { label: "Share of fleet spam hits by server", empty: "No spam hits in this range.", color: "an-spam", rows: rankings.share("automod") }),
        rank("Share of mod actions", "pa-share-mod", { label: "Share of fleet mod actions by server", empty: "No mod actions in this range.", rows: rankings.share("mod_actions") }),
        analyticsPanel("Servers", "pa-servers", body(() => h(PlatformServerTable, { rows, totals, rangeLabel, memberDirectoryBadge })), "an-span-12"),
      ),
    ),
  );
}

// ---------------------------------------------------------------------------
// Bot Resources (#652): system status for the bot and API processes. One
// owner-only read per range or Refresh. Values the processes could not read
// say "Unavailable"; values older than about two sample intervals are marked
// stale. Nothing is drawn as 0 unless it was measured as 0.
// ---------------------------------------------------------------------------

/**
 * @param {{ snapshot: OwnerResourcesSnapshot, nowMs: number }} props
 */
export function MemoryBillingPanel({ snapshot, nowMs }) {
  const billing = snapshot.memory_billing;
  const blockMib = billing?.block_mib ?? 0;
  const rates = billing?.rates;
  const memoryRelation = snapshot.cgroup_relation?.memory;
  const cpuRelation = snapshot.cgroup_relation?.cpu;
  const memoryDeclared = memoryRelation === "operator_declared_disjoint";
  const cpuDeclared = cpuRelation === "operator_declared_disjoint";
  const combineMemory = memoryRelation === "disjoint" || memoryDeclared;
  const combineCpu = cpuRelation === "disjoint" || cpuDeclared;
  const declaredMetrics = [memoryDeclared && "memory", rates && cpuDeclared && "CPU"].filter(Boolean);
  const readings = RESOURCE_PROCESSES.map(([id]) => {
    const current = snapshot.processes?.[id]?.current;
    return current && resourceFreshness(current, snapshot.generated_at_ms, nowMs) === "fresh" && "info" in current
      ? current
      : null;
  });
  const byteCounts = readings.map((reading) => {
    const bytes = reading?.memory?.program_bytes;
    return typeof bytes === "number" && Number.isSafeInteger(bytes) && bytes >= 0 ? bytes : null;
  });
  const [botBytes, apiBytes] = byteCounts;
  const total = combineMemory && botBytes != null && apiBytes != null && Number.isSafeInteger(botBytes + apiBytes)
    ? botBytes + apiBytes : null;
  const blocks = total != null && blockMib > 0 ? memoryBlocks(total, blockMib) : null;
  const memoryHourly = blocks && rates ? blocks.count * rates.memory_usd_per_block_hour : null;
  const cpuTenths = readings.map((reading) => reading?.cpu_tenths);
  const cpuHourly = combineCpu && rates && cpuTenths.every((value) => typeof value === "number")
    ? /** @type {number[]} */ (cpuTenths).reduce((sum, value) => sum + value, 0) / 1000 * rates.cpu_usd_per_core_hour
    : null;
  const blockText = blocks && `${formatExact(blocks.count)} block${blocks.count === 1 ? "" : "s"} (${formatExact(blocks.capacity)} MiB) · ${blocks.headroom} headroom to the next block in this estimate`;
  const peakBytes = snapshot.combined_memory_peak?.peak_bytes;
  const pairedPeriods = snapshot.combined_memory_peak?.periods;
  const totalPeriods = snapshot.combined_memory_peak?.total_periods;
  const peakPeriod = snapshot.span_secs === 3600 ? "hour" : "minute";
  const coverage = typeof pairedPeriods === "number" && Number.isSafeInteger(pairedPeriods) && pairedPeriods >= 0
    && typeof totalPeriods === "number" && Number.isSafeInteger(totalPeriods) && totalPeriods > 0 && pairedPeriods <= totalPeriods
    ? `${formatExact(pairedPeriods)} of ${formatExact(totalPeriods)} ${peakPeriod}${totalPeriods === 1 ? "" : "s"}`
    : null;
  const peakBlocks = typeof pairedPeriods === "number" && pairedPeriods > 0
    && typeof peakBytes === "number" && Number.isSafeInteger(peakBytes) && peakBytes >= 0 && blockMib > 0
    ? memoryBlocks(peakBytes, blockMib) : null;
  const peakText = pairedPeriods === 0 ? "No paired memory readings"
    : peakBlocks && `${formatMemoryMiB(peakBytes)} · ${formatExact(peakBlocks.count)} block${peakBlocks.count === 1 ? "" : "s"} (${formatExact(peakBlocks.capacity)} MiB)`;
  const botReading = readings[0];
  const apiReading = readings[1];
  const useApiMemory = apiBytes != null && (botBytes == null || ((apiReading?.age_ms ?? Infinity) <= (botReading?.age_ms ?? Infinity)));
  /** @type {Array<[string, React.ReactNode]>} */
  const memoryRows = combineMemory
    ? [
      ["Combined cgroup memory", formatMemoryMiB(total)],
      ["Bot cgroup memory", formatMemoryMiB(botBytes)],
      ["API cgroup memory", formatMemoryMiB(apiBytes)],
      ["Estimated blocks", blockText],
      ["Paired-period peak estimate", peakText],
      ["Paired memory coverage", coverage],
    ]
    : [[
      memoryRelation === "shared" ? "Shared cgroup memory" : useApiMemory ? "API cgroup memory" : botBytes != null ? "Bot cgroup memory" : "Cgroup memory",
      formatMemoryMiB(useApiMemory ? apiBytes : botBytes),
    ]];
  /** @param {string | undefined} relation */
  const overlapReason = (relation) => {
    if (relation === "shared") return "the samples share a cgroup";
    if (relation === "overlapping") return "the sampled cgroups overlap";
    if (relation === "unverified") return "the sampled cgroups have no common visible ancestor";
    return "the sampled cgroups could not be verified as separate";
  };
  let blockNote = "Estimated block size unavailable.";
  if (blocks) {
    blockNote = `The estimate rounds fresh cgroup readings up in ${blockMib} MiB blocks, with a one-block minimum.`;
  } else if (!combineMemory) {
    blockNote = `Combined memory and block estimates are unavailable because ${overlapReason(memoryRelation)}.`;
  } else if (total == null) {
    blockNote = "Combined block estimate unavailable. Both cgroups need fresh, usable memory readings.";
  }
  /**
   * @param {string} label
   * @param {number | null} hourly
   */
  const estimateRow = (label, hourly) => h(Table.Tr, null,
    h(Table.Th, { scope: "row" }, label),
    h(Table.Td, null, resourceValue(hostingCost(hourly, 1))),
    h(Table.Td, null, resourceValue(hostingCost(hourly, ESTIMATE_HOURS_30_DAYS))),
  );
  return analyticsPanel("Local memory block estimate", "resources-memory-billing", h("div", { className: "sf-stack" },
    h("dl", { className: "du-facts" },
      ...memoryRows.map(([label, value]) => h("div", { key: label }, h("dt", null, label), h("dd", null, resourceValue(value)))),
    ),
    h("p", { className: "an-note muted" }, blockNote),
    combineMemory && peakBlocks && h("p", { className: "an-note muted" },
      `This peak estimate covers only ${peakPeriod}s with readings for both cgroups. The sum of their separate maxima is an upper bound on sampled combined memory in each ${peakPeriod} because the cgroups can peak at different times.`,
    ),
    combineMemory && coverage && typeof pairedPeriods === "number" && typeof totalPeriods === "number" && pairedPeriods > 0 && pairedPeriods < totalPeriods && h("p", { className: "an-note muted" },
      "Periods without both readings can hide higher peaks.",
    ),
    combineMemory && (blocks || peakBlocks) && h("p", { className: "an-note muted" },
      "These estimates exclude Bunny’s billed system overhead. Bunny’s pricing docs leave open whether hourly billing uses average or peak memory and whether blocks round per container or per pod.",
    ),
    rates
      ? h("div", null,
        h("h4", { id: "resources-hosting-estimate", className: "du-metric-label" }, "Hosting cost estimate (USD)"),
        (combineMemory || combineCpu) && h(Table, { "aria-labelledby": "resources-hosting-estimate" },
          h(Table.Thead, null, h(Table.Tr, null, h(Table.Th, { scope: "col" }, "Resource"), h(Table.Th, { scope: "col" }, "Hourly"), h(Table.Th, { scope: "col" }, "30 days"))),
          h(Table.Tbody, null, combineMemory && estimateRow("Memory blocks", memoryHourly), combineCpu && estimateRow("CPU time", cpuHourly)),
        ),
        !combineCpu && h("p", { className: "an-note muted" }, `Combined CPU cost is unavailable because ${overlapReason(cpuRelation)}.`),
        (combineMemory || combineCpu) && h("p", { className: "an-note muted" }, "Assumes current usage continues. Excludes host system overhead and egress."),
      )
      : h("p", { className: "an-note muted" }, billing ? "Hosting cost estimate is off." : "Hosting cost estimate configuration unavailable."),
    declaredMetrics.length > 0 && h("p", { className: "an-note muted" },
      `Using the operator’s cgroup separation declaration for ${declaredMetrics.join(" and ")}.`,
    ),
    (memoryRelation === "unverified" || (rates && cpuRelation === "unverified")) && h("p", { className: "an-note muted" },
      "After independently verifying that the sampled scopes are disjoint, enable ",
      h("code", null, "web.hosting_estimate.assume_disjoint_cgroups"),
      " on the API.",
    ),
  ));
}

/**
 * @param {readonly ResourceDiskUse[] | null | undefined} disks
 * @returns {Array<[string, React.ReactNode]>}
 */
function diskRows(disks) {
  /** @type {Record<string, string>} */
  const labels = { container_root: "Container filesystem", tmp: "Temporary files", logs: "Log files" };
  if (!disks?.length) return [["Container filesystem", null], ["Temporary files", null]];
  return disks.map((disk) => {
    const label = labels[disk.kind] || disk.kind;
    if (disk.kind === "container_root") return [label, "Not measured: its totals are the host's disk"];
    if (disk.bytes == null) return [label, null];
    const limit = disk.limit_bytes != null ? ` of ${formatBytes(disk.limit_bytes)}` : "";
    return [label, `${formatBytes(disk.bytes)}${limit}${disk.path ? ` in ${disk.path}` : ""}${disk.complete ? "" : " (at least; too many files to count)"}`];
  });
}

/**
 * Typed wrapper around generic `ResourceChart` so `React.createElement` preserves
 * the point type parameter `T` across `points` and `series[].value`.
 *
 * @template T
 * @param {{
 *   points: readonly T[],
 *   series: ReadonlyArray<{ key: string, label: string, tone: string, value: (point: T) => number | null | undefined }>,
 *   max?: number | null,
 *   format: (value: number) => string,
 *   label: string,
 *   from: number,
 *   to: number,
 * }} props
 */
function renderResourceChart(props) {
  /** @type {React.ComponentType<typeof props>} */
  const Chart = ResourceChart;
  return h(Chart, props);
}

/**
 * @param {{
 *   id: string,
 *   title: string,
 *   process: ResourceProcessSnapshot | null | undefined,
 *   generatedAtMs: number,
 *   nowMs: number,
 *   range: string,
 *   chartFrom: number,
 *   chartTo: number,
 *   navigate: OwnerOpsDeps["navigate"],
 * }} props
 */
export function ResourceCard({ id, title, process, generatedAtMs, nowMs, range, chartFrom, chartTo, navigate }) {
  const current = process?.current;
  const available = current && "info" in current ? current : null;
  const history = process?.history;
  const points = history?.points;
  const freshness = resourceFreshness(current, generatedAtMs, nowMs);
  const info = available?.info;
  const badge =
    freshness === "unavailable"
      ? { label: "Unavailable", tone: "neutral" }
      : freshness === "stale"
      ? { label: "Stale", tone: "warning" }
      : info?.ready
      ? { label: "Ready", tone: "success" }
      : { label: "Not ready", tone: "warning" };
  const scale = cpuScale(info?.cpu_limit);
  const { divisor, max } = scale;
  const memoryLimit = memoryLimitBytes(available?.memory);
  const memory = available?.memory?.program_bytes ?? null;
  const cpu = cpuPercent(available?.cpu_tenths, divisor);
  const sampleAgeMs = available?.age_ms != null && generatedAtMs != null
    ? available.age_ms + Math.max(0, nowMs - generatedAtMs)
    : null;
  const sampled = sampleAgeMs != null ? `Sampled ${formatDuration(sampleAgeMs)} ago` : "Not sampled";
  const headingId = `resources-${id}`;
  const cores = info?.schedulable_cpus != null ? `${info.schedulable_cpus} schedulable CPU${info.schedulable_cpus === 1 ? "" : "s"}` : "schedulable CPUs unavailable";
  const source = available?.memory?.source === "CgroupUsage" ? "cgroup usage (includes page cache)" : available?.memory ? "cgroup stat (excludes reclaimable cache)" : null;
  const cpuChart = React.useMemo(() => renderResourceChart({
    points: points ?? [],
    label: `${title} CPU`,
    from: chartFrom,
    to: chartTo,
    max,
    format: formatResourcePercent,
    series: [
      { key: "avg", label: "Average", tone: "br-tone-avg", value: (p) => cpuPercent(p.cpu_avg_tenths, divisor) },
      { key: "max", label: "Peak", tone: "br-tone-max", value: (p) => cpuPercent(p.cpu_max_tenths, divisor) },
    ],
  }), [points, title, chartFrom, chartTo, divisor, max]);
  const memoryChart = React.useMemo(() => renderResourceChart({
    points: points ?? [],
    label: `${title} memory`,
    from: chartFrom,
    to: chartTo,
    max: memoryLimit,
    format: (value) => formatMemoryMiB(value) ?? "—",
    series: [
      { key: "avg", label: "Average", tone: "br-tone-avg", value: (p) => p.memory_avg_bytes },
      { key: "max", label: "Peak", tone: "br-tone-max", value: (p) => p.memory_max_bytes },
    ],
  }), [points, title, chartFrom, chartTo, memoryLimit]);
  return h(
    SentinelCard,
    { component: "section", className: "du-card br-card", "aria-labelledby": headingId, "data-freshness": freshness },
    h(
      "div",
      { className: "sf-card-body" },
      h(
        "header",
        { className: "du-head" },
        h("h3", { id: headingId, className: "du-title" }, title),
        h(Badge, { component: "span", className: `badge${badge.tone !== "neutral" ? ` badge-${badge.tone}` : ""} du-health` }, badge.label),
        h("span", { className: "du-chip", title: formatInstant(available?.sampled_at_ms) ?? "Not sampled" }, sampled),
      ),
      freshness === "stale" && h("p", { className: "du-stale" }, `Stale: older than ${formatDuration(available?.stale_after_ms) ?? "two sample intervals"}. These are not current values.`),
      freshness === "unavailable" && h("p", { className: "du-stale" }, id === "bot" ? "The bot has not saved a status yet, or it could not be read." : "This process has not sampled itself yet."),
      h(
        "div",
        { className: "du-metrics br-metrics" },
        resourceMetric(
          "CPU",
          cpu == null ? null : `${formatRate(cpu)}% ${scale.of}`,
          [h("span", { key: "c" }, cores), history?.cpu_peak_tenths != null ? h("span", { key: "p" }, `peak ${formatResourcePercent(cpuPercent(history.cpu_peak_tenths, divisor))} in ${range}`) : null],
          cpuChart,
        ),
        resourceMetric(
          "Memory",
          memory == null ? null : `${formatMemoryMiB(memory)}${memoryLimit ? ` of ${formatMemoryMiB(memoryLimit)} (${formatRate((memory * 100) / memoryLimit)}%)` : available?.memory?.limit === "Unlimited" ? " (no memory limit)" : ""}`,
          [source ? h("span", { key: "s" }, `Source: ${source}`) : null, h("span", { key: "p" }, `peak ${formatMemoryMiB(history?.memory_peak_bytes) ?? "unavailable"} in ${range}`)],
          memoryChart,
        ),
      ),
      h(
        "div",
        { className: "br-section" },
        h("h4", { className: "du-metric-label" }, "Disk"),
        ...resourceFacts(diskRows(available?.disk)),
        h("p", { className: "du-metric-caption" }, "Database size: ", h(Button, { type: "button", variant: "transparent", size: "xs", className: "br-link", onClick: () => navigate("usage") }, "Database Usage")),
      ),
      h(
        "div",
        { className: "br-section" },
        h("h4", { className: "du-metric-label" }, "Process"),
        ...resourceFacts([
          ["Version", info?.version],
          ["Commit", info?.commit ? info.commit.slice(0, 12) : null],
          ["Uptime", formatDuration(available?.uptime_ms)],
          ["Last restart", formatInstant(info?.started_at_ms)],
          [`Restarts in ${range}`, history?.restarts == null ? null : formatExact(history.restarts)],
          ["Pod", info?.pod],
          ["Region", info?.region],
          ["Ready", info ? (info.ready ? "Ready" : "Not ready") : null],
        ]),
      ),
    ),
  );
}

// A counter from the range: measured zero when the process reported minutes
// without it, unavailable when there is no history at all.
/**
 * @param {ResourceProcessHistory | null | undefined} history
 * @param {string} name
 * @returns {number | null}
 */
function rangeRate(history, name) {
  if (!history || !history.minutes) return null;
  return history.per_minute?.[name] ?? 0;
}

/**
 * @param {ResourceProcessHistory | null | undefined} history
 * @param {string} name
 * @returns {number | null}
 */
function rangeTotal(history, name) {
  if (!history || !history.minutes) return null;
  return history.totals?.[name] ?? 0;
}

// `meaning` spells out a short label for the tooltip and accessible name.
/**
 * @param {string} label
 * @param {string | null | undefined} value
 * @param {string} [meaning]
 */
function resourceTile(label, value, meaning) {
  const name = meaning ?? label;
  return h(
    "div",
    { key: label, className: "an-kpi br-kpi", role: "group", "aria-label": `${name}: ${value ?? "unavailable"}` },
    h("div", { className: "an-kpi-head" }, h("span", { className: "an-kpi-label", title: name }, label)),
    h("div", { className: "an-kpi-body" }, h("span", { className: "an-kpi-value", title: value ?? UNAVAILABLE }, value ?? "—")),
  );
}

/**
 * @param {ResourceProcessHistory | null | undefined} history
 * @param {string} family
 */
function breakdownRows(history, family) {
  return (history?.breakdowns?.[family] ?? []).map(([label, count]) => ({ key: label, label, count }));
}

/**
 * @param {readonly ResourceHistoryPoint[]} points
 * @param {string} title
 * @param {string} name
 * @param {number} from
 * @param {number} to
 */
function rateChart(points, title, name, from, to) {
  return renderResourceChart({
    points,
    label: title,
    from,
    to,
    format: (value) => formatRate(value) ?? "—",
    series: [{ key: name, label: title, tone: "br-tone-avg", value: (p) => (p.minutes ? p.rates?.[name] ?? 0 : null) }],
  });
}

/**
 * @param {readonly ResourceHistoryPoint[]} points
 * @param {string} title
 * @param {string} name
 * @param {number} from
 * @param {number} to
 * @param {(value: number) => string} format
 */
function gaugeChart(points, title, name, from, to, format) {
  return renderResourceChart({
    points,
    label: title,
    from,
    to,
    format,
    series: [{ key: name, label: title, tone: "br-tone-avg", value: (p) => (p.minutes ? p.gauges?.[name] ?? null : null) }],
  });
}

/**
 * @param {{
 *   history: readonly import("./api-types.d.ts").BunnyHistoryMonthWire[],
 *   services: readonly BunnyCostServiceSpec[],
 *   configured: readonly BunnyCostServiceSpec[],
 * }} props
 */
export function BunnyCostHistory({ history, services, configured }) {
  const rows = bunnyHistoryRows(history, services, configured);
  const max = Math.max(0, ...rows.map((row) => row.subtotal).filter(/** @type {(value: number | null) => value is number} */ ((value) => typeof value === "number" && Number.isFinite(value)))) || 1;
  /** @param {{ partial?: boolean, changed?: boolean }} part */
  const marks = (part) => `${part.partial ? " (partial)" : ""}${part.changed ? " (resource changed)" : ""}`;
  return h("div", null,
    h("h4", { id: "resources-bunny-history", className: "du-metric-label" }, "Past months (UTC)"),
    rows.length === 0
      ? h("p", { className: "an-note muted" }, "No saved months yet.")
      : h("div", { className: "table-scroll", tabIndex: 0, role: "region", "aria-labelledby": "resources-bunny-history" },
        h(Table, null,
          h(Table.Thead, null, h(Table.Tr, null,
            ...["Month", "Subtotal of known estimates", ...services.map(([, label]) => label)].map((label) =>
              h(Table.Th, { key: label, scope: "col" }, label)),
          )),
          h(Table.Tbody, null, ...rows.map(({ month, parts, subtotal, unknown }) =>
            h(Table.Tr, { key: month },
              h(Table.Th, { scope: "row" }, month),
              h(Table.Td, null,
                h(ShareBar, {
                  parts,
                  total: max,
                  unknown,
                  summary: parts.map((part) => `${part.label} ${part.display}${marks(part)}`).join(", "),
                }),
                bunnyUsd(subtotal),
              ),
              ...parts.map((part) => h(Table.Td, { key: part.key }, part.display, marks(part))),
            ),
          )),
        ),
      ),
    rows.some((row) => row.parts.some((part) => part.changed))
      ? h("p", { className: "an-note muted" }, "“Resource changed” marks the last month with estimates for a previously configured resource. That month and earlier months include them.")
      : null,
  );
}

/**
 * @param {{ provider: BunnyCostReportWire }} props
 */
export function BunnyCdnPanel({ provider }) {
  const usage = provider.cdn_usage;
  const updated = provider.cdn.last_updated_secs;
  const status = bunnyRefreshStatus(provider.cdn);
  const from = Date.parse(`${provider.month}-01T00:00:00Z`) / 1000;
  const to = updated ?? from;
  const points = Array.from({ length: Math.max(0, Math.floor((to - from) / 86400) + 1) }, (_, i) =>
    new Date((from + i * 86400) * 1000).toISOString().slice(0, 10));
  /** @param {number} value */
  const count = (value) => formatExact(Math.round(value));
  /** @param {number} value */
  const latency = (value) => `${formatRate(value)} ms`;
  /**
   * @param {string} label
   * @param {number | null | undefined} value
   * @param {import("./api-types.d.ts").BunnyDailySeries | null | undefined} chart
   * @param {(value: number) => string} format
   * @param {number} [max]
   */
  const metric = (label, value, chart, format, max) => h("div", { key: label },
    resourceMetric(label, value == null ? null : format(value), null, renderResourceChart({
      points,
      label,
      from,
      to,
      format,
      max,
      series: [{ key: label, label, tone: "br-tone-avg", value: (day) => chart?.[day] }],
    })),
  );
  const countries = new Intl.DisplayNames("en", { type: "region" });
  return analyticsPanel("CDN month-to-date usage", "resources-bunny-cdn", h("div", { className: "sf-stack" },
    h("p", { className: "an-note muted" },
      `${provider.month} (UTC). `,
      updated && h(React.Fragment, null, "Updated ",
        h("time", { dateTime: new Date(updated * 1000).toISOString() }, formatInstant(updated * 1000)), ". ",
      ),
      status,
    ),
    usage && h("div", { className: "br-pair" },
      metric("CDN bandwidth", usage.bandwidth_bytes, usage.bandwidth, (value) => formatBytes(value) ?? "—"),
      metric("CDN requests", usage.requests, usage.requests_served, count),
      metric("Cache hit rate", usage.cache_hit_rate, usage.cache_hit, formatResourcePercent, 100),
      metric("Origin traffic", usage.origin_bytes, usage.origin_traffic, (value) => formatBytes(value) ?? "—"),
      metric("Origin response time", usage.origin_response_ms, usage.origin_response, latency),
      ...["3xx", "4xx", "5xx"].map((label, i) =>
        metric(`${label} responses`, usage.errors[i], usage.error_charts[i], count)),
    ),
    usage && h("div", { className: "br-section" },
      h("h4", { className: "du-metric-label" }, "Top countries by CDN traffic"),
      h(RankList, {
        rows: usage.top_countries.map(([code, bytes]) => ({
          key: code,
          label: countries.of(code) ?? code,
          count: bytes,
          text: formatBytes(bytes) ?? undefined,
        })),
        label: "Top countries by CDN traffic",
        empty: "No country traffic reported.",
      }),
    ),
  ));
}

/**
 * @param {{ provider: Exclude<BunnyCostProviderWire, { status: "not_configured" }> }} props
 */
export function BunnyCostPanel({ provider }) {
  if (provider.status === "unavailable") {
    return analyticsPanel("Bunny cost estimates", "resources-bunny-costs", h("p", { className: "an-note muted" }, bunnyUnavailableMessage(provider.reason)));
  }
  const breakdown = provider.magic_breakdown;
  const cpu = provider.magic_cpu_hourly_averages;
  const cpuSampleTime = formatInstant(Date.parse(cpu?.sampled_at ?? ""));
  const hasCdn = provider.cdn?.configured_resources > 0;
  const services = BUNNY_COST_SERVICES.filter(([key]) => key !== "cdn" || hasCdn);
  const configured = services.filter(([key]) => provider[key]?.configured_resources > 0);
  /** @param {"projected_usd" | "month_to_date_usd"} field */
  const total = (field) => bunnyUsd(sumBunnyEstimates(configured.map(([key]) => provider[key][field])));
  const cpuAverage = bunnyCpuAverageText(cpu);
  /** @type {readonly (readonly [string, "ram" | "egress" | "volume"])[]} */
  const breakdownEntries = breakdown ? [["RAM", "ram"], ["Egress", "egress"], ["Volumes", "volume"]] : [];
  return analyticsPanel("Bunny cost estimates", "resources-bunny-costs", h("div", { className: "sf-stack" },
    h("p", { className: "an-note muted" },
      `${provider.month} (UTC). Bunny’s monthly figure is the authoritative Magic Containers projection. Partial estimates cover CPU, RAM, egress, and allocated volumes when available.`,
    ),
    h("div", { className: "table-scroll", tabIndex: 0, role: "region", "aria-label": "Current Bunny costs" },
      h(Table, null,
        h(Table.Thead, null, h(Table.Tr, null,
          ...["Service", "Projected month (USD)", "Month-to-date estimate (USD)", "Last updated"].map((label) =>
            h(Table.Th, { key: label, scope: "col" }, label)),
        )),
        h(Table.Tbody, null, ...services.map(([key, label]) => {
          /** @type {BunnyCurrentCostWire | undefined} */
          const service = provider[key];
          const magic = key === "magic_containers";
          const projection = bunnyUsd(service?.projected_usd);
          const partial = service?.partial || (magic && typeof service?.month_to_date_usd === "number" && Number.isFinite(service.month_to_date_usd));
          const status = service?.last_updated_secs ? bunnyRefreshStatus(service) : null;
          return h(Table.Tr, { key },
            h(Table.Th, { scope: "row" }, label,
              key === "database" && service?.configured_resources === 1 ? " (1 database)" : "",
            ),
            h(Table.Td, null, magic ? h("strong", null, projection) : projection,
              service?.projection_partial ? " (partial)" : "",
            ),
            h(Table.Td, null, bunnyUsd(service?.month_to_date_usd), partial ? " (partial)" : ""),
            h(Table.Td, null, service?.last_updated_secs ? formatInstant(service.last_updated_secs * 1000) : "—",
              status && h("div", { className: "muted" }, status),
            ),
          );
        })),
        h(Table.Tfoot, null, h(Table.Tr, null,
          h(Table.Th, { scope: "row" }, "Total of available estimates"),
          h(Table.Td, null, total("projected_usd")),
          h(Table.Td, null, total("month_to_date_usd")),
          h(Table.Td, null, "—"),
        )),
      ),
    ),
    (breakdown || cpu) && h("dl", { className: "du-facts", "aria-label": "Magic Containers month-to-date estimate components" },
      h("div", null, h("dt", null, "CPU cost"), h("dd", null, bunnyUsd(breakdown?.cpu))),
      h("div", null, h("dt", null, "Estimated hourly average CPU cores per pod"),
        h("dd", null, cpuAverage,
          cpu && h("span", { className: "muted" }, " · ",
            cpuSampleTime ? "Sampled " : "Sample time unavailable",
            cpuSampleTime && h("time", { dateTime: cpu.sampled_at }, cpuSampleTime),
          ),
        ),
      ),
      ...breakdownEntries.map(([label, key]) =>
        h("div", { key }, h("dt", null, label), h("dd", null, key === "egress" && breakdown?.egress_rate_unknown ? "Unknown regional rate" : bunnyUsd(breakdown?.[key]))),
      ),
    ),
    h("p", { className: "an-note muted" }, "Database uses Bunny’s free public-preview rate. Storage assumes one Standard region. Magic Containers egress uses Bunny’s regional rates. An unknown egress rate leaves the usage total unavailable. Volume estimates use the reported allocation because volume chart units are unverified. Estimates exclude Bunny’s $1 monthly account minimum."),
    hasCdn && h("p", { className: "an-note muted" }, "When Standard Network pricing is configured, CDN estimates use the lowest rate of $0.01 per GB. The projection assumes the current usage rate continues."),
    h(BunnyCostHistory, { history: provider.history ?? [], services, configured }),
  ));
}

/**
 * @param {{
 *   useApiRead: OwnerOpsDeps["useApiRead"],
 *   ActionButton: OwnerOpsDeps["ActionButton"],
 *   navigate: OwnerOpsDeps["navigate"],
 * }} props
 */
function BotResources({ useApiRead, ActionButton, navigate }) {
  const [range, setRange] = useState("24h");
  const [nowMs, setNowMs] = useState(() => Date.now());
  useEffect(() => {
    const id = window.setInterval(() => setNowMs(Date.now()), 5000);
    return () => window.clearInterval(id);
  }, []);
  /** @type {ApiReadHookResult<OwnerResourcesSnapshot>} */
  const result = useApiRead(`/api/owner/resources?range=${range}`, { retainData: true });
  const snapshot = result.data;
  const bot = snapshot?.processes?.bot;
  const api = snapshot?.processes?.api;
  const botHistory = bot?.history;
  const apiHistory = api?.history;
  const from = snapshot?.from_secs ?? 0;
  const to = snapshot?.to_secs ?? 0;
  const botPoints = botHistory?.points;
  const apiPoints = apiHistory?.points;
  // Freshness ticks leave the history props stable. The charts still own their layout state.
  const botCharts = React.useMemo(() => h("div", { key: "charts", className: "br-pair" },
    h("div", null, h("h4", { className: "du-metric-label" }, "Gateway events per minute"), rateChart(botPoints ?? [], "Gateway events per minute", "gateway_events", from, to)),
    h("div", null, h("h4", { className: "du-metric-label" }, "Shard latency (peak)"), gaugeChart(botPoints ?? [], "Shard latency", "shard_latency_ms", from, to, (value) => `${formatExact(value)} ms`)),
  ), [botPoints, from, to]);
  const apiCharts = React.useMemo(() => h("div", { key: "charts", className: "br-pair" },
    h("div", null, h("h4", { className: "du-metric-label" }, "Requests per minute"), rateChart(apiPoints ?? [], "Requests per minute", "api_requests", from, to)),
    h("div", null, h("h4", { className: "du-metric-label" }, "p95 latency"), renderResourceChart({
      points: apiPoints ?? [],
      label: "p95 latency",
      from,
      to,
      format: (value) => `${formatExact(value)} ms`,
      series: [{ key: "p95", label: "p95 latency", tone: "br-tone-max", value: (p) => p.p95_ms ?? null }],
    })),
  ), [apiPoints, from, to]);
  /**
   * @param {ResourceProcessSnapshot | null | undefined} process
   * @param {string} name
   * @returns {number | null}
   */
  const gauge = (process, name) => (
    snapshot && resourceFreshness(process?.current, snapshot.generated_at_ms, nowMs) === "unavailable"
      ? null
      : process?.current && "gauges" in process.current ? process.current.gauges?.[name] ?? null : null
  );
  const rangeLabel = RESOURCE_RANGES.find(([value]) => value === range)?.[1].toLowerCase() ?? range;
  const unavailableHistory = snapshot?.history_status === "preparation_failed"
    ? `History could not be prepared. ${apiHistory ? "Trends are from the last successful read (stale)." : "Current API values are live."}`
    : "History is unavailable: the database could not be read. Current API values are live.";
  const note = result.error
    ? h(Box, { component: "p", id: "resources-status", className: "alert alert-warning", role: "status" }, snapshot
        ? `Refresh failed: ${result.error.message}. Showing the last successful response (stale).`
        : `Bot Resources unavailable: ${result.error.message}`)
    : snapshot && snapshot.history_status !== "available"
    ? h(Box, { component: "p", id: "resources-status", className: "alert alert-warning", role: "status" }, snapshot.history_status === "stale"
        ? "History could not be refreshed; trends are from the last successful read (stale)."
        : unavailableHistory)
    : null;
  // Latency percentiles are the upper bound of the histogram bucket they fall in.
  /** @param {number | null | undefined} ms */
  const latency = (ms) => (ms == null ? null : `${formatExact(ms)} ms`);
  /** @param {number | null | undefined} value */
  const bytesPerMinute = (value) => (value == null ? null : `${formatBytes(value)}/min`);
  /** @param {() => React.ReactNode} render */
  const panelBody = (render) => (snapshot ? render() : h("p", { className: "an-empty muted", "aria-busy": result.loading ? "true" : "false" }, result.error ? UNAVAILABLE : "Loading…"));
  /**
   * @param {string} label
   * @param {string} name
   * @param {(value: number | null) => string | null} [format]
   */
  const costRow = (label, name, format = formatRate) =>
    h(Table.Tr, { key: name }, h(Table.Th, { scope: "row" }, label), ...[botHistory, apiHistory].map((history, i) => h(Table.Td, { key: i }, resourceValue(format(rangeRate(history, name))))));
  const provider = snapshot?.provider;
  const configuredProvider = provider && provider.status === "configured" ? provider : null;
  const visibleProvider = provider && (provider.status === "configured" || provider.status === "unavailable") ? provider : null;
  const discord429 = rangeTotal(botHistory, "discord_429");
  const rateLimitWaits = rangeTotal(botHistory, "discord_rate_limit_events");
  const shardLatency = gauge(bot, "shard_latency_ms");
  const shards = gauge(bot, "shards");
  const shardsConnected = gauge(bot, "shards_connected");
  const leaseGen = gauge(bot, "lease_generation");
  const leaseMargin = gauge(bot, "lease_margin_ms");
  const guilds = gauge(bot, "guilds");
  const captureItems = gauge(bot, "capture_queue_items");
  const api4xx = rangeTotal(apiHistory, "api_4xx");
  const api5xx = rangeTotal(apiHistory, "api_5xx");
  const sessionsActive = gauge(api, "sessions_active");
  const oauth429 = rangeTotal(apiHistory, "oauth_429");
  const apiDiscord429 = rangeTotal(apiHistory, "discord_429");
  return h(
    "div",
    { className: "contents chart-page analytics-page" },
    pageHeader(
      "Bot Resources",
      snapshot ? `Bot and API · ${rangeLabel} (UTC) · response ${formatDuration(Math.max(0, Date.now() - snapshot.generated_at_ms)) ?? "just now"} old` : "Bot and API",
      h(ResourceRangeSelector, { value: range, onChange: setRange }),
      h(ActionButton, { id: "refresh-resources", size: "sm", onClick: () => result.refresh() }, "Refresh"),
      helpTooltip("About these figures", RESOURCES_HELP),
    ),
    note,
    !snapshot && !result.error && h("p", { className: "muted", role: "status", "aria-busy": "true" }, "Loading Bot Resources…"),
    snapshot && h(MemoryBillingPanel, { snapshot, nowMs }),
    visibleProvider && h(BunnyCostPanel, { provider: visibleProvider }),
    (configuredProvider?.cdn?.configured_resources ?? 0) > 0 && configuredProvider && h(BunnyCdnPanel, { provider: configuredProvider }),
    snapshot &&
      h(
        "div",
        { id: "resources-cards", className: "du-grid" },
        ...RESOURCE_PROCESSES.map(([id, title]) =>
          h(ResourceCard, { key: id, id, title, process: snapshot.processes?.[id], generatedAtMs: snapshot.generated_at_ms, nowMs, range: rangeLabel, chartFrom: from, chartTo: to, navigate }),
        ),
      ),
    h(
      "div",
      { className: "an-grid" },
      analyticsPanel(
        "Bot activity",
        "resources-bot-activity",
        panelBody(() => [
          h(
            SentinelCard,
            { key: "tiles", component: "section", className: "an-kpis", "aria-label": "Bot activity" },
            resourceTile("Gateway/min", formatRate(rangeRate(botHistory, "gateway_events")), "Gateway events per minute"),
            resourceTile("REST requests/min", formatRate(rangeRate(botHistory, "discord_rest")), "Logical Discord REST requests per minute, including log deliveries. Retries count once."),
            resourceTile("Discord 429s", discord429 == null ? null : formatExact(discord429)),
            resourceTile("Rate-limit waits", rateLimitWaits == null ? null : formatExact(rateLimitWaits), "Discord rate-limit waits (429s and pre-emptive bucket waits)"),
            resourceTile("Shard latency", shardLatency == null ? null : `${formatExact(shardLatency)} ms`),
            resourceTile("Shards up", shards == null ? null : `${formatExact(shardsConnected)} of ${formatExact(shards)}`),
            resourceTile("Lease gen.", leaseGen == null ? null : formatExact(leaseGen), "Writer-lease generation"),
            resourceTile("Lease margin", leaseMargin == null ? null : formatDuration(leaseMargin)),
            resourceTile("Guilds", guilds == null ? null : formatExact(guilds)),
            resourceTile("Capture queue", captureItems == null ? null : `${formatExact(captureItems)} · ${formatBytes(gauge(bot, "capture_queue_bytes")) ?? "?"}`),
          ),
          botCharts,
          h("div", { key: "ranks", className: "br-pair" },
            h("div", null, h("h4", { className: "du-metric-label" }, "Gateway events by type"), h(RankList, { rows: breakdownRows(botHistory, "gateway"), label: "Gateway events by type", empty: botHistory?.minutes ? "No events in this range." : UNAVAILABLE })),
            h("div", null, h("h4", { className: "du-metric-label" }, "Rate-limit waits by bucket"), h(RankList, { rows: breakdownRows(botHistory, "discord_rate_limits"), label: "Rate-limit waits by bucket", color: "an-bans", empty: botHistory?.minutes ? "No rate-limit waits in this range." : UNAVAILABLE })),
          ),
        ]),
        "an-span-12",
      ),
      analyticsPanel(
        "API activity",
        "resources-api-activity",
        panelBody(() => [
          h(
            SentinelCard,
            { key: "tiles", component: "section", className: "an-kpis", "aria-label": "API activity" },
            resourceTile("Requests/min", formatRate(rangeRate(apiHistory, "api_requests"))),
            resourceTile("p50 latency", latency(apiHistory?.p50_ms), "p50 latency (upper bound of its bucket)"),
            resourceTile("p95 latency", latency(apiHistory?.p95_ms), "p95 latency (upper bound of its bucket)"),
            resourceTile("4xx", api4xx == null ? null : formatExact(api4xx)),
            resourceTile("5xx", api5xx == null ? null : formatExact(api5xx)),
            resourceTile("Active sessions", sessionsActive == null ? null : formatExact(sessionsActive)),
            resourceTile("OAuth 429s", oauth429 == null ? null : formatExact(oauth429)),
            resourceTile("Discord 429s", apiDiscord429 == null ? null : formatExact(apiDiscord429)),
          ),
          apiCharts,
          h("div", { key: "ranks", className: "br-pair" },
            h("div", null, h("h4", { className: "du-metric-label" }, "Discord requests by route"), h(RankList, { rows: breakdownRows(apiHistory, "discord_rest_routes"), label: "Discord requests by route", empty: apiHistory?.minutes ? "No Discord requests in this range." : UNAVAILABLE })),
            h("div", null, h("h4", { className: "du-metric-label" }, "Discord 429s by route"), h(RankList, { rows: breakdownRows(apiHistory, "discord_429_routes"), label: "Discord 429s by route", color: "an-bans", empty: apiHistory?.minutes ? "No Discord 429s in this range." : UNAVAILABLE })),
          ),
        ]),
        "an-span-12",
      ),
      analyticsPanel(
        "Cost drivers",
        "resources-costs",
        panelBody(() => [
          h(
            "div",
            { key: "table", className: "table-scroll", tabIndex: 0, role: "region", "aria-label": "Cost drivers per minute" },
            h(
              Table,
              { className: "br-costs" },
              h(Table.Thead, null, h(Table.Tr, null, h(Table.Th, { scope: "col" }, `Average per minute, ${rangeLabel}`), h(Table.Th, { scope: "col" }, "Bot"), h(Table.Th, { scope: "col" }, "API"))),
              h(
                Table.Tbody,
                null,
                costRow("Database round trips", "db_ops"),
                costRow("Database read transactions", "db_reads"),
                costRow("Database write transactions", "db_writes"),
                costRow("Primary-routed core database statements", "db_primary_statements"),
                costRow("Primary-routed guild-store statements", "db_guild_primary_statements"),
                h(Table.Tr, { key: "begin-timeouts" }, h(Table.Th, { scope: "row" }, `Primary BEGIN timeouts, ${rangeLabel}`), ...[botHistory, apiHistory].map((history, i) => {
                  const totalTimeouts = rangeTotal(history, "db_primary_begin_timeouts");
                  return h(Table.Td, { key: i }, resourceValue(totalTimeouts == null ? null : formatExact(totalTimeouts)));
                })),
                costRow("Logical Discord REST requests", "discord_rest"),
                costRow("Log output", "log_bytes", (value) => bytesPerMinute(value)),
                h(Table.Tr, { key: "bytes" }, h(Table.Th, { scope: "row" }, "API response bytes"), h(Table.Td, null, "—"), h(Table.Td, null, resourceValue(bytesPerMinute(rangeRate(apiHistory, "api_bytes_out"))))),
                h(Table.Tr, { key: "rows" }, h(Table.Th, { scope: "row" }, "Database rows read"), h(Table.Td, { colSpan: 2 }, resourceValue(null), " — the database client does not report rows read.")),
              ),
            ),
          ),
          h("div", { key: "primary-paths", className: "br-pair" },
            h("div", null, h("h4", { className: "du-metric-label" }, "Bot primary statements by code path"), h(RankList, { rows: breakdownRows(botHistory, "db_primary_paths"), label: "Bot primary statements by code path", empty: botHistory?.minutes ? "No primary statements in this range." : UNAVAILABLE })),
            h("div", null, h("h4", { className: "du-metric-label" }, "API primary statements by code path"), h(RankList, { rows: breakdownRows(apiHistory, "db_primary_paths"), label: "API primary statements by code path", empty: apiHistory?.minutes ? "No primary statements in this range." : UNAVAILABLE })),
          ),
          h("div", { key: "primary-begin", className: "br-pair" },
            h("div", null, h("h4", { className: "du-metric-label" }, "Bot primary BEGIN latency"), h(RankList, { rows: breakdownRows(botHistory, "db_primary_begin_ms"), label: "Bot primary BEGIN latency", empty: botHistory?.minutes ? "No primary transactions in this range." : UNAVAILABLE })),
            h("div", null, h("h4", { className: "du-metric-label" }, "API primary BEGIN latency"), h(RankList, { rows: breakdownRows(apiHistory, "db_primary_begin_ms"), label: "API primary BEGIN latency", empty: apiHistory?.minutes ? "No primary transactions in this range." : UNAVAILABLE })),
          ),
          h("p", { key: "response-bytes", className: "an-note muted" }, "API response bytes count responses with a known length."),
        ]),
        "an-span-12",
      ),
    ),
  );
}

/**
 * Bind the owner operations tabs to the workspace runtime helpers.
 *
 * @param {OwnerOpsDeps} deps
 */
export function createOwnerOpsTabs(deps) {
  function TabDatabaseUsage() {
    return deps.isBotOwner() ? h(DatabaseUsage, { apiRead: deps.apiRead, ActionButton: deps.ActionButton }) : ownerAccessRequired();
  }
  function TabPlatformAnalytics() {
    return deps.isBotOwner()
      ? h(PlatformAnalytics, {
          useApiRead: deps.useApiRead,
          ActionButton: deps.ActionButton,
          memberDirectoryBadge: deps.memberDirectoryBadge,
        })
      : ownerAccessRequired();
  }
  function TabBotResources() {
    return deps.isBotOwner()
      ? h(BotResources, {
          useApiRead: deps.useApiRead,
          ActionButton: deps.ActionButton,
          navigate: deps.navigate,
        })
      : ownerAccessRequired();
  }
  return { TabDatabaseUsage, TabPlatformAnalytics, TabBotResources };
}
