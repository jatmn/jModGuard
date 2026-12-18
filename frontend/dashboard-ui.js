/** Command Center shows the selected server’s analytics. */
import React, { useEffect, useRef, useState } from "react";
import { NativeSelect } from "../tools/webui/mantine.js";
import { apiError, apiErrorMessage } from "./api-client.js";
import {
  ActivityHeatmap,
  ENFORCEMENT_METRICS,
  EnforcementChart,
  KpiTile,
  MembershipChart,
  RangeSelector,
  RankList,
  formatDelta,
  sumSeries,
} from "./charts.js";
import {
  SentinelCard,
  analyticsPanel,
  helpTooltip,
  memberImportLink,
  pageHeader,
} from "./ui-primitives.js";
import {
  ANALYTICS_HELP,
  MOD_ACTION_LABELS,
  runningNetShape,
  toTrendPoints,
} from "./workspace-model.js";

const h = React.createElement;

/**
 * @typedef {import("./api-types.d.ts").GuildAnalyticsResponseWire} GuildAnalyticsResponseWire
 * @typedef {import("./api-types.d.ts").GuildConfigResponseWire} GuildConfigResponseWire
 * @typedef {import("./members-model.js").MemberDirectoryBadge} MemberDirectoryBadge
 */

const ANALYTICS_CLIENT_TTL_MS = 60000;

/**
 * @param {{
 *   apiRead: <T = unknown>(path: string, signal?: AbortSignal) => Promise<T>,
 *   getConfig: () => Pick<GuildConfigResponseWire, "enrollment_id" | "rules"> | null,
 *   getGuildId: () => string,
 *   isPreview: () => boolean,
 *   memberDirectoryBadge: (directory: { coverage?: string | null } | null | undefined, guildId: string, importingLabel?: string) => MemberDirectoryBadge | null,
 *   selectedGuild: () => { name?: string | null } | null | undefined,
 * }} deps
 */
export function createCommandCenterTab(deps) {
  const { apiRead, getConfig, getGuildId, isPreview, memberDirectoryBadge, selectedGuild } = deps;

  // Loaded analytics summaries per guild, page membership and range. Switching
  // back to a loaded range, or returning to the tab, reuses it without a request.
  /** @type {Map<string, { at: number, data: GuildAnalyticsResponseWire }>} */
  const analyticsCache = new Map();

  function clearAnalyticsCache() {
    analyticsCache.clear();
  }

  /**
   * @param {string} guildId
   * @param {number} days
   */
  function analyticsKey(guildId, days) {
    return `${guildId}|${getConfig()?.enrollment_id ?? ""}|${days}`;
  }

  /**
   * @param {string} key
   * @returns {GuildAnalyticsResponseWire | null}
   */
  function cachedAnalytics(key) {
    if (isPreview()) return null;
    const hit = analyticsCache.get(key);
    if (hit && Date.now() - hit.at < ANALYTICS_CLIENT_TTL_MS) return hit.data;
    if (hit) analyticsCache.delete(key);
    return null;
  }

  /**
   * @param {string} guildId
   * @param {number} days
   */
  function useAnalyticsSummary(guildId, days) {
    const key = analyticsKey(guildId, days);
    /** @typedef {{ key: string, data: GuildAnalyticsResponseWire | null, error: unknown }} AnalyticsResultState */
    const [result, setResult] = useState(
      /** @type {() => AnalyticsResultState} */ (() => ({ key, data: cachedAnalytics(key), error: null })),
    );
    useEffect(() => {
      const cached = cachedAnalytics(key);
      if (cached) {
        setResult({ key, data: cached, error: null });
        return undefined;
      }
      setResult({ key, data: null, error: null });
      /** @type {AbortController | null} */
      let controller = null;
      /** @type {ReturnType<typeof setTimeout> | null} */
      let timeout = null;
      let current = true;
      const start = () => {
        if (!current || controller) return;
        const activeController = new AbortController();
        controller = activeController;
        timeout = setTimeout(() => activeController.abort(), 30000);
        /** @type {Promise<GuildAnalyticsResponseWire>} */ (apiRead(`/api/guilds/${guildId}/analytics?days=${days}`, activeController.signal))
          .then((data) => {
            if (!current) return;
            if (!isPreview()) {
              const now = Date.now();
              for (const [stale, hit] of analyticsCache) if (now - hit.at >= ANALYTICS_CLIENT_TTL_MS) analyticsCache.delete(stale);
              analyticsCache.set(key, { at: now, data });
            }
            setResult({ key, data, error: null });
          })
          .catch((error) => {
            if (current)
              setResult({
                key,
                data: null,
                error: activeController.signal.aborted ? apiError("Request timed out. Refresh to try again.") : error,
              });
          })
          .finally(() => {
            if (timeout !== null) clearTimeout(timeout);
            timeout = null;
          });
      };
      const onVisible = () => {
        if (document.visibilityState !== "hidden") start();
      };
      if (document.visibilityState === "hidden") document.addEventListener("visibilitychange", onVisible);
      else start();
      return () => {
        current = false;
        document.removeEventListener("visibilitychange", onVisible);
        if (timeout !== null) clearTimeout(timeout);
        controller?.abort();
      };
    }, [key]);
    const fresh = result.key === key;
    return {
      data: fresh ? result.data : null,
      error: fresh ? result.error : null,
      loading: !fresh || (!result.data && !result.error),
    };
  }

  function tabAnalytics() {
    const guildId = useRef(getGuildId()).current;
    const g = selectedGuild();
    const [days, setDays] = useState(30);
    const [enforcementMetric, setEnforcementMetric] = useState("all");
    const result = useAnalyticsSummary(guildId, days);
    const data = result.data;
    const loading = result.loading;
    const failed = Boolean(result.error) && !data;
    const series = data?.series;
    const points = React.useMemo(() => toTrendPoints(series), [series]);
    const previous = data?.previous ?? null;
    const rangeLabel = `${days} days`;
    const members = data?.members ?? null;
    /** @typedef {"warns" | "bans" | "automod" | "modActions" | "timeouts" | "joins" | "leaves"} TrendKey */
    /** @param {TrendKey} key */
    const total = (key) => sumSeries(points, key);
    /** @param {keyof import("./api-types.d.ts").PreviousTotals} key */
    const prev = (key) => (previous ? previous[key] : null);
    /** @param {TrendKey} key */
    const daily = (key) => points.map((point) => point[key] ?? 0);
    const coverage = memberDirectoryBadge(members, guildId, "partial");
    /**
     * @param {string} label
     * @param {TrendKey} key
     * @param {string} color
     */
    const tile = (label, key, color) =>
      h(KpiTile, {
        key: label,
        label,
        value: total(key),
        delta: data ? formatDelta(total(key), prev(key === "modActions" ? "mod_actions" : key)) : null,
        values: data ? daily(key) : undefined,
        color,
        loading,
        unavailable: failed,
        rangeLabel,
      });
    const joins = total("joins");
    const leaves = total("leaves");
    const netPrevious = previous?.joins == null || previous?.leaves == null ? null : previous.joins - previous.leaves;
    const rules = Object.fromEntries((getConfig()?.rules ?? []).map((rule) => [rule.rule_id, rule.name]));
    /** @param {string} text */
    const pending = (text) => h("p", { className: "an-empty muted", "aria-busy": "true" }, text);
    const unavailable = h("p", { className: "an-empty muted" }, "Unavailable");
    /** @param {(loaded: GuildAnalyticsResponseWire) => React.ReactNode} render */
    const body = (render) => (data ? render(data) : failed ? unavailable : pending("Loading…"));
    const noTrendData = h("p", { className: "an-empty muted" }, "No trend data in this range.");
    const enforcementMetrics = enforcementMetric === "all"
      ? ENFORCEMENT_METRICS
      : ENFORCEMENT_METRICS.filter(([key]) => key === enforcementMetric);
    const metricSelect = h(NativeSelect, /** @type {import("@mantine/core").NativeSelectProps & { "data-no-draft"?: boolean }} */ ({
      className: "an-metric-select",
      size: "xs",
      "aria-label": "Enforcement metric",
      "data-no-draft": true,
      value: enforcementMetric,
      data: [{ value: "all", label: "All metrics" }, ...ENFORCEMENT_METRICS.map(([value, label]) => ({ value, label }))],
      onChange: (/** @type {React.ChangeEvent<HTMLSelectElement>} */ event) => setEnforcementMetric(event.currentTarget.value),
    }));
    const errorMessage = apiErrorMessage(result.error) || "Refresh to try again.";
    return h(
      "div",
      { className: "contents chart-page analytics-page" },
      pageHeader(
        "Command Center",
        g ? `${g.name} · last ${rangeLabel} (UTC)` : `Last ${rangeLabel} (UTC)`,
        h(RangeSelector, { value: days, onChange: setDays }),
        helpTooltip("About these trends", ANALYTICS_HELP),
      ),
      failed
        ? h(
            "aside",
            { className: "dashboard-note", role: "status" },
            h("strong", {}, "Trends unavailable"),
            h("p", {}, errorMessage),
          )
        : null,
      h(
        SentinelCard,
        { component: "section", className: "an-kpis", "aria-label": `Totals for the last ${rangeLabel}` },
        h(KpiTile, {
          label: "Members",
          value: members?.current ?? 0,
          loading,
          unavailable: failed || (Boolean(data) && !members),
          badge: coverage,
          action: memberImportLink(coverage),
          rangeLabel,
        }),
        h(KpiTile, {
          label: "Net growth",
          value: joins - leaves,
          delta: data ? formatDelta(joins - leaves, netPrevious) : null,
          values: data ? runningNetShape(points) : undefined,
          color: "an-joins",
          loading,
          unavailable: failed,
          rangeLabel,
        }),
        tile("Joins", "joins", "an-joins"),
        tile("Leaves", "leaves", "an-leaves"),
        ...ENFORCEMENT_METRICS.map(([key, label, color]) => tile(label, key, color)),
      ),
      h(
        "div",
        { className: "an-grid" },
        analyticsPanel("Enforcement per day", "an-enforcement",
          body(() => points.length ? h(EnforcementChart, { points, metrics: enforcementMetrics }) : noTrendData), "an-span-7", metricSelect),
        analyticsPanel("Membership per day", "an-membership", body(() => points.length ? h(MembershipChart, { points }) : noTrendData), "an-span-5"),
        analyticsPanel(
          "Top automod rules",
          "an-rules",
          body((loaded) =>
            h(RankList, {
              label: "Automod enforcement by rule",
              empty: "No automod enforcement in this range.",
              color: "an-spam",
              rows: (loaded.top_rules ?? []).map((row) => ({ key: row.key, label: rules[row.key] ?? row.key, title: row.key, count: row.count })),
            }),
          ),
          "an-span-4",
        ),
        analyticsPanel(
          "Mod actions by type",
          "an-kinds",
          body((loaded) =>
            h(RankList, {
              label: "Mod actions by type",
              empty: "No mod actions in this range.",
              rows: (loaded.mod_action_kinds ?? []).map((row) => ({ key: row.key, label: MOD_ACTION_LABELS[row.key] ?? row.key, count: row.count })),
            }),
          ),
          "an-span-4",
        ),
        analyticsPanel(
          "Mod actions by moderator",
          "an-moderators",
          body((loaded) =>
            h(RankList, {
              label: "Mod actions by moderator",
              empty: "No attributed mod actions in this range.",
              color: "an-timeouts",
              rows: (loaded.moderators ?? []).map((row) => ({
                key: row.moderator_id,
                label: row.name || `User ${row.moderator_id}`,
                title: `${row.name ? `${row.name} ` : ""}(${row.moderator_id})`,
                count: row.count,
              })),
            }),
          ),
          "an-span-4",
        ),
        analyticsPanel("Activity by weekday and hour (UTC)", "an-heat", body((loaded) => h(ActivityHeatmap, { cells: loaded.heatmap ?? [] })), "an-span-12"),
      ),
    );
  }

  return { tabAnalytics, clearAnalyticsCache };
}
