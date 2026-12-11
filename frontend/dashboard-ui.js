/**
 * Command Center dashboard (tabDashboard, ActiveShieldsCard, OwnerInfraStrip,
 * DashboardTelemetryBento) and guild Analytics tab (tabAnalytics).
 */
import React, { useEffect, useRef, useState } from "react";
import { Badge, NativeSelect, Paper, UnstyledButton } from "../tools/webui/mantine.js";
import { apiError } from "./api-client.js";
import {
  ActivityHeatmap,
  ENFORCEMENT_METRICS,
  EnforcementChart,
  KpiTile,
  MembershipChart,
  RangeSelector,
  RankList,
  formatDelta,
  formatExact,
  sumSeries,
} from "./charts.js";
import { Icon, NAV_ICONS } from "./icons.js";
import {
  cpuPercent,
  cpuScale,
  formatMemoryMiB,
  formatResourcePercent,
  memoryLimitBytes,
  resourceFreshness,
} from "./resource-format.js";
import { ONBOARDING_TRAP_RULE } from "./rule-model.js";
import {
  LastUpdated,
  SentinelCard,
  analyticsPanel,
  helpTooltip,
  memberImportLink,
  pageHeader,
  stat,
} from "./ui-primitives.js";
import { usageMB } from "./usage-model.js";
import {
  ANALYTICS_HELP,
  MOD_ACTION_LABELS,
  quickRuleState,
  runningNetShape,
  setupComplete,
  toTrendPoints,
} from "./workspace-model.js";

const h = React.createElement;

/**
 * @typedef {import("./api-types.d.ts").DatabaseUsageOverviewResponseWire} DatabaseUsageOverviewResponseWire
 * @typedef {import("./api-types.d.ts").DatabaseUsageRecordWire} DatabaseUsageRecordWire
 * @typedef {import("./api-types.d.ts").GuildAnalyticsResponseWire} GuildAnalyticsResponseWire
 * @typedef {import("./api-types.d.ts").GuildConfigResponseWire} GuildConfigResponseWire
 * @typedef {import("./api-types.d.ts").GuildStatsResponseWire} GuildStatsResponseWire
 * @typedef {import("./api-types.d.ts").ResourceCurrentAvailable} ResourceCurrentAvailable
 * @typedef {import("./api-types.d.ts").ResourceProcessInfo} ResourceProcessInfo
 * @typedef {import("./api-types.d.ts").RuleConfigRowWire} RuleConfigRowWire
 * @typedef {import("./members-model.js").MemberDirectoryBadge} MemberDirectoryBadge
 */

/**
 * @typedef {Omit<GuildConfigResponseWire, "log_channels"> & {
 *   readonly log_channels?: readonly { readonly event?: string, readonly effective?: string | null }[],
 *   readonly guild_store_id?: string | number | null,
 *   readonly store_id?: string | number | null,
 * }} GuildConfigCompat
 */

/**
 * @typedef {DatabaseUsageRecordWire & { readonly stale?: boolean }} InfraDatabaseRecord
 */

/**
 * @typedef {{
 *   readonly generated_at_ms?: number,
 *   readonly processes?: {
 *     readonly bot?: {
 *       readonly current?: Partial<ResourceCurrentAvailable> | null,
 *       readonly info?: ResourceProcessInfo | null,
 *     } | null,
 *   } | null,
 * }} InfraResourcesSnapshot
 */

/**
 * @typedef {{
 *   usage: { readonly databases?: readonly InfraDatabaseRecord[] } | null,
 *   resources: InfraResourcesSnapshot | null,
 * }} OwnerInfraData
 */

/**
 * @typedef {{
 *   id?: string,
 *   component?: React.ElementType,
 *   type?: "button" | "submit" | "reset",
 *   variant?: string,
 *   size?: string,
 *   className?: string,
 *   "aria-pressed"?: "true" | "false",
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 *   children?: React.ReactNode,
 * }} DashboardActionButtonProps
 */

/**
 * @typedef {{
 *   action: keyof typeof import("./icons.js").ACTION_ICONS,
 *   label: string,
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 * }} DashboardIconButtonProps
 */

/**
 * @template T
 * @typedef {{
 *   loading: boolean,
 *   data: T | null,
 *   error: Error | null,
 *   revalidating?: boolean,
 *   updatedAt?: number | null,
 *   refreshError?: { message?: string } | null,
 *   refresh: () => void,
 * }} CachedReadResult
 */

/**
 * @typedef {{
 *   ActionButton: React.ComponentType<DashboardActionButtonProps>,
 *   IconButton: React.ComponentType<DashboardIconButtonProps>,
 *   apiRead: <T = unknown>(path: string, signal?: AbortSignal) => Promise<T>,
 *   canEditSettings: () => boolean,
 *   editRule: (record: RuleConfigRowWire) => void,
 *   getConfig: () => GuildConfigCompat | null | undefined,
 *   getGuildId: () => string,
 *   isBotOwner: () => boolean,
 *   isPreview: () => boolean,
 *   memberDirectoryBadge: (directory: { coverage?: string | null } | null | undefined, guildId: string, importingLabel?: string) => MemberDirectoryBadge | null,
 *   navigate: (tab: string, destination?: URLSearchParams | null) => unknown,
 *   quickSetRuleMode: (record: RuleConfigRowWire, targetMode: "off" | "dry" | "on") => Promise<void>,
 *   selectedGuild: () => { name?: string | null } | null | undefined,
 *   tabAllowed: (tab: string) => boolean,
 *   useCachedApiRead: <T = unknown>(path: string | null, shape: string) => CachedReadResult<T>,
 * }} DashboardDeps
 */

const MODERATION_COUNTS_HELP =
  "Moderation records exclude routine history and older plan summaries whose action type was not recorded. Those summaries remain in the Audit Log.";

const OWNER_INFRA_TTL_MS = 60000;
const ANALYTICS_CLIENT_TTL_MS = 60000;

/** @type {readonly (readonly ["off" | "dry" | "on", string])[]} */
const SHIELD_MODES = [
  ["off", "Off"],
  ["dry", "Dry"],
  ["on", "Live"],
];

/** @type {readonly (readonly [string, string, string, keyof typeof NAV_ICONS])[]} */
const SETUP_LINK_SPECS = [
  ["01", "Tune automod", "Review rules and test them in dry-run.", "rules"],
  ["02", "Configure commands", "Choose commands and moderator permissions.", "commands"],
  ["03", "Route your logs", "Connect event reports to Discord channels.", "logchannels"],
];

/**
 * Bind Command Center dashboard and guild Analytics tabs to workspace runtime
 * helpers.
 *
 * @param {DashboardDeps} deps
 */
export function createDashboardTabs(deps) {
  const {
    ActionButton,
    IconButton,
    apiRead,
    canEditSettings,
    editRule,
    getConfig,
    getGuildId,
    isBotOwner,
    isPreview,
    memberDirectoryBadge,
    navigate,
    quickSetRuleMode,
    selectedGuild,
    tabAllowed,
    useCachedApiRead,
  } = deps;

  /** @type {{ at: number, data: OwnerInfraData } | null} */
  let ownerInfraCache = null;

  // Loaded analytics summaries per guild, page membership and range. Switching
  // back to a loaded range, or returning to the tab, reuses it without a request.
  /** @type {Map<string, { at: number, data: GuildAnalyticsResponseWire }>} */
  const analyticsCache = new Map();

  function clearOwnerInfraCache() {
    ownerInfraCache = null;
  }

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

  /** @param {{ guildId: string }} props */
  function DashboardTelemetryBento({ guildId }) {
    const analytics = useAnalyticsSummary(guildId, 30);
    const data = analytics.data;
    const failed = Boolean(analytics.error) && !data;
    const points = React.useMemo(() => toTrendPoints(data?.series), [data?.series]);
    return h(
      SentinelCard,
      { component: "section", className: "sf-bento-card analytics-page", "aria-labelledby": "cc-telemetry-title" },
      h(
        "div",
        { className: "sf-bento-head" },
        h("h3", { id: "cc-telemetry-title" }, "Enforcement telemetry"),
        h(
          "div",
          { className: "row" },
          h(Badge, { component: "span", className: "badge badge-info" }, "Last 30 days (UTC)"),
          tabAllowed("analytics") && h(ActionButton, { size: "sm", onClick: () => navigate("analytics") }, "Full analytics"),
        ),
      ),
      data
        ? points.length
          ? h(EnforcementChart, { points, metrics: ENFORCEMENT_METRICS })
          : h("p", { className: "an-empty muted" }, "No trend data in this range.")
        : h("p", { className: "an-empty muted", "aria-busy": failed ? "false" : "true" }, failed ? "Unavailable" : "Loading…"),
      h("div", { className: "sf-sub-heading" }, "Activity by weekday and hour (UTC)"),
      data
        ? h(ActivityHeatmap, { cells: data.heatmap ?? [] })
        : h("p", { className: "an-empty muted" }, failed ? "Unavailable" : "Loading…"),
    );
  }

  /** @param {{ rules: readonly RuleConfigRowWire[] }} props */
  function ActiveShieldsCard({ rules }) {
    const visible = rules.filter((r) => r.rule_id !== "known_spam" && (getGuildId() !== "0" || r.rule_id !== ONBOARDING_TRAP_RULE));
    const liveCount = visible.filter((r) => quickRuleState(r) === "on").length;
    const editable = canEditSettings() && !isPreview();
    return h(
      SentinelCard,
      { component: "section", className: "sf-bento-card", "aria-labelledby": "cc-shields-title" },
      h(
        "div",
        { className: "sf-bento-head" },
        h("h3", { id: "cc-shields-title" }, "Active shields"),
        h(
          "div",
          { className: "row" },
          h(Badge, { component: "span", className: `badge ${liveCount > 0 ? "badge-success" : ""}` }, `${liveCount}/${visible.length} live`),
          tabAllowed("rules") && h(ActionButton, { size: "sm", onClick: () => navigate("rules") }, "All rules"),
        ),
      ),
      visible.length === 0
        ? h("p", { className: "muted" }, "No automod rules configured yet.")
        : h(
            "ul",
            { className: "sf-shield-list" },
            ...visible.map((r) => {
              const mode = quickRuleState(r);
              const badgeTone = mode === "on" ? "badge-success" : mode === "dry" ? "badge-warning" : "";
              const badgeText = mode === "on" ? "Enforce" : mode === "dry" ? "Dry-run" : "Off";
              return h(
                "li",
                { key: r.rule_id, className: "sf-shield-row" },
                h(
                  "div",
                  { className: "sf-shield-meta" },
                  h(
                    "div",
                    { className: "sf-shield-name-row" },
                    h("span", { className: "sf-shield-name" }, r.name),
                    r.guild_override && h(Badge, { component: "span", className: "badge" }, "override"),
                    !r.guild_override && r.global && h(Badge, { component: "span", className: "badge badge-info" }, "global"),
                  ),
                  r.description && h("span", { className: "sf-shield-desc", title: r.description }, r.description),
                ),
                h(
                  "div",
                  { className: "sf-shield-actions" },
                  editable
                    ? h(
                        "div",
                        { className: "sf-tri", role: "group", "aria-label": `${r.name} mode` },
                        ...SHIELD_MODES.map(([target, label]) =>
                          h(
                            ActionButton,
                            {
                              component: UnstyledButton,
                              key: target,
                              type: "button",
                              className: mode === target ? `sf-tri-${target}` : "",
                              "aria-pressed": mode === target ? "true" : "false",
                              onClick: () => quickSetRuleMode(r, target),
                            },
                            label,
                          ),
                        ),
                      )
                    : h(Badge, { component: "span", className: `badge ${badgeTone}` }, badgeText),
                  editable && h(IconButton, { action: "edit", label: `Edit ${r.name}`, onClick: () => editRule(r) }),
                ),
              );
            }),
          ),
    );
  }

  /** @param {{ guildId: string }} props */
  function OwnerInfraStrip({ guildId: _guildId }) {
    const [infra, setInfra] = useState(
      /** @type {() => OwnerInfraData | null} */ (
        () => (ownerInfraCache && Date.now() - ownerInfraCache.at < OWNER_INFRA_TTL_MS ? ownerInfraCache.data : null)
      ),
    );
    const [loading, setLoading] = useState(() => !infra);
    useEffect(() => {
      if (ownerInfraCache && Date.now() - ownerInfraCache.at < OWNER_INFRA_TTL_MS) {
        setInfra(ownerInfraCache.data);
        setLoading(false);
        return undefined;
      }
      let active = true;
      setLoading(true);
      Promise.allSettled([
        /** @type {Promise<DatabaseUsageOverviewResponseWire>} */ (apiRead("/api/database-usage")),
        /** @type {Promise<InfraResourcesSnapshot>} */ (apiRead("/api/owner/resources?range=24h")),
      ]).then(([usageRes, resRes]) => {
        if (!active) return;
        /** @type {OwnerInfraData} */
        const data = {
          usage: usageRes.status === "fulfilled" ? usageRes.value : null,
          resources: resRes.status === "fulfilled" ? resRes.value : null,
        };
        ownerInfraCache = { at: Date.now(), data };
        setInfra(data);
        setLoading(false);
      });
      return () => { active = false; };
    }, []);
    const databases = infra?.usage?.databases ?? [];
    const cfg = getConfig();
    const activeStoreId = cfg?.guild_store_id ?? cfg?.store_id ?? null;
    const placedDb = activeStoreId ? databases.find((d) => String(d.id) === String(activeStoreId)) ?? null : null;
    const measuredDbs = databases.filter((d) => d.usage?.allocated_bytes != null);
    /** @type {InfraDatabaseRecord | null} */
    const fleetPeakDb = measuredDbs.reduce(
      /** @param {InfraDatabaseRecord | null} best @param {InfraDatabaseRecord} cur */
      (best, cur) => {
        if (!best) return cur;
        return (cur.percent_of_limit ?? -1) > (best.percent_of_limit ?? -1) ? cur : best;
      },
      null,
    );
    const coreDb = databases.find((d) => d.kind === "core") ?? null;
    const targetDb = placedDb ?? fleetPeakDb ?? coreDb ?? databases[0] ?? null;
    const dbLabel = placedDb
      ? (placedDb.policy?.kind === "dedicated" ? "Dedicated guild DB" : "Guild store DB")
      : databases.length === 1 && coreDb
        ? "Core DB (fleet)"
        : "Fleet DB peak";
    const dbPct = targetDb?.percent_of_limit == null ? null : Math.min(100, Math.max(0, Math.round(targetDb.percent_of_limit)));
    const dbStatus = /** @type {string | undefined} */ (targetDb?.status);
    const dbTone = dbStatus === "critical" ? "bad" : dbStatus === "warning" ? "warn" : "good";
    const dbStale = Boolean(targetDb && targetDb.usage != null && (targetDb.stale === true || targetDb.status === "stale"));
    const botProcess = infra?.resources?.processes?.bot;
    const botCurrent = botProcess?.current;
    const botFreshness = botCurrent ? resourceFreshness(botCurrent, infra?.resources?.generated_at_ms, Date.now()) : "unavailable";
    const botMemBytes = botCurrent?.memory?.program_bytes ?? null;
    const botLimit = memoryLimitBytes(botCurrent?.memory);
    const botPct = botMemBytes != null && botLimit ? Math.min(100, Math.max(0, Math.round((botMemBytes / botLimit) * 100))) : null;
    const { divisor: cpuDivisor } = cpuScale(botProcess?.info?.cpu_limit);
    const botCpuPct = cpuPercent(botCurrent?.cpu_tenths, cpuDivisor);
    const botCpu = botCpuPct == null ? null : formatResourcePercent(botCpuPct);
    const shardMs = botCurrent?.gauges?.shard_latency_ms;
    const anyStale = !loading && (dbStale || botFreshness === "stale");
    return h(
      SentinelCard,
      { component: "section", className: "sf-bento-card sf-infra", "aria-labelledby": "cc-infra-title" },
      h(
        "div",
        { className: "sf-bento-head" },
        h(
          "div",
          { className: "row" },
          h("h3", { id: "cc-infra-title" }, "Bot infrastructure & fleet health"),
          anyStale && h(Badge, { component: "span", className: "badge badge-warning" }, "Stale sample"),
        ),
        h(
          "div",
          { className: "row" },
          h(ActionButton, { size: "sm", onClick: () => navigate("platform-analytics") }, "Platform analytics"),
          h(ActionButton, { size: "sm", onClick: () => navigate("resources") }, "Bot Resources"),
          h(ActionButton, { size: "sm", onClick: () => navigate("usage") }, "Database Usage"),
        ),
      ),
      h(
        "div",
        { className: "sf-infra-grid" },
        h(
          "div",
          { className: "sf-infra-item" },
          h(
            "div",
            { className: "sf-infra-row" },
            h("span", { className: "muted" }, dbLabel),
            h("strong", { className: "mono" }, loading ? "Loading…" : targetDb?.usage?.allocated_bytes != null ? `${usageMB(targetDb.usage.allocated_bytes)}${targetDb.limit_bytes ? ` / ${usageMB(targetDb.limit_bytes)}` : ""}` : "Unavailable"),
          ),
          h("div", { className: "sf-infra-track" }, h("div", { className: `sf-infra-fill sf-infra-fill-${dbTone}`, style: { width: `${dbPct ?? 0}%` } })),
        ),
        h(
          "div",
          { className: "sf-infra-item" },
          h(
            "div",
            { className: "sf-infra-row" },
            h("span", { className: "muted" }, "Bot memory"),
            h("strong", { className: "mono" }, loading ? "Loading…" : botFreshness !== "unavailable" && botMemBytes != null ? `${formatMemoryMiB(botMemBytes)}${botLimit ? ` / ${formatMemoryMiB(botLimit)}` : ""}` : "Unavailable"),
          ),
          h("div", { className: "sf-infra-track" }, h("div", { className: "sf-infra-fill", style: { width: `${botFreshness !== "unavailable" ? (botPct ?? 0) : 0}%` } })),
        ),
        h(
          "div",
          { className: "sf-infra-item" },
          h(
            "div",
            { className: "sf-infra-row" },
            h("span", { className: "muted" }, "Bot CPU & gateway"),
            h("strong", { className: "mono" }, loading ? "Loading…" : botFreshness !== "unavailable" && (botCpu || shardMs != null) ? `${botCpu ?? "—"} · ${shardMs != null ? `${formatExact(shardMs)} ms` : "—"}` : "Unavailable"),
          ),
          h("div", { className: "sf-infra-track" }, h("div", { className: "sf-infra-fill sf-infra-fill-good", style: { width: `${botFreshness !== "unavailable" && botCpuPct != null ? Math.min(100, Math.round(botCpuPct)) : 0}%` } })),
        ),
      ),
    );
  }

  function tabDashboard() {
    const guildId = useRef(getGuildId()).current;
    const g = selectedGuild();
    const cfg = getConfig();
    const botNickname = cfg?.settings?.bot_name;
    const rules = cfg?.rules ?? [];
    const commands = cfg?.commands ?? [];
    const rulesOn = rules.filter((r) => r.effective?.enabled).length;
    const rulesDry = rules.filter((r) => r.effective?.dry_run).length;
    const commandsOn = commands.filter((c) => c.effective?.enabled).length;
    const chans = (cfg?.log_channels ?? []).filter((l) => l.effective && String(l.effective) !== "0").length;
    /** @type {CachedReadResult<GuildStatsResponseWire>} */
    const result = useCachedApiRead(`/api/guilds/${guildId}/stats`, "stats");
    /** @param {keyof GuildStatsResponseWire} key */
    const count = (key) =>
      result.loading ? "Loading…" : result.data?.[key] == null ? "Unavailable" : String(result.data[key]);
    const setupLinks = SETUP_LINK_SPECS.filter(([, , , tab]) => tabAllowed(tab));
    return h(
      "div",
      { className: "contents" },
      pageHeader(
        "Command Center",
        g?.name,
        tabAllowed("rules") && h(ActionButton, { variant: "filled", size: "sm", onClick: () => navigate("rules") }, "Review protection"),
        h(ActionButton, { variant: "outline", size: "sm", onClick: () => navigate("events") }, "View audit log"),
      ),
      setupLinks.length > 0 && !setupComplete(cfg) &&
        h(
          SentinelCard,
          { component: "section", className: "getting-started" },
          h(
            "div",
            { className: "sf-card-body" },
            h("h3", { className: "sf-card-title" }, "Getting started"),
            h(
              "div",
              { className: "setup-links" },
              ...setupLinks.map(([number, title, description, tab]) =>
                h(
                  ActionButton,
                  { key: tab, className: "setup-link", onClick: () => navigate(tab) },
                  h("span", { className: "setup-number" }, number),
                  h("span", {}, h("strong", {}, title), h("span", {}, description)),
                  h(Icon, { name: NAV_ICONS[tab].icon, intent: NAV_ICONS[tab].intent }),
                ),
              ),
            ),
            canEditSettings() && h(
              "p",
              { className: "setup-note" },
              "Save in each editor. The bot picks up changes within a few seconds." +
                (isBotOwner() ? " As bot owner, you can also edit Global defaults." : ""),
            ),
          ),
        ),
      h(
        "section",
        { className: "dashboard-section", "aria-labelledby": "dashboard-overview" },
        h(
          "div",
          { className: "sf-bento-head" },
          h("h3", { className: "sf-card-title", id: "dashboard-overview" }, "Overview"),
          h(LastUpdated, { result }),
          h(ActionButton, { id: "refresh-dashboard", size: "sm", onClick: () => result.refresh() }, "Refresh"),
        ),
        h(
          Paper,
          { withBorder: true, className: "stats w-full dashboard-stats", "data-testid": "dashboard-stats" },
          // One row each for protection, moderation activity and server configuration.
          stat("Rules enabled", `${rulesOn} / ${rules.length}`, "rules-enabled"),
          stat("Rules in dry-run", rulesDry, "rules-dry-run"),
          stat("Commands enabled", `${commandsOn} / ${commands.length}`, "commands-enabled"),
          stat("Log channels", chans, "log-channels"),
          stat(
            ["Moderation records", helpTooltip("About these counts", MODERATION_COUNTS_HELP)],
            count("events"),
            "moderation-records",
          ),
          stat("Warns", count("warns"), "warns"),
          stat("Bans", count("bans"), "bans"),
          stat("Cases", count("cases"), "cases"),
          stat("Prefix", cfg?.settings?.prefix, "prefix"),
          stat("Bot nickname", botNickname === "" ? "Not set" : botNickname ?? "Unavailable", "bot-name"),
          stat("Badword patterns", (cfg?.badwords ?? []).length, "badword-patterns"),
        ),
      ),
      h(
        "div",
        { className: "sf-bento-mid" },
        h(DashboardTelemetryBento, { guildId }),
        h(ActiveShieldsCard, { rules }),
      ),
      isBotOwner() && h(OwnerInfraStrip, { guildId }),
    );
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
    const errorMessage =
      (result.error && typeof result.error === "object" && "message" in result.error && result.error.message
        ? String(result.error.message)
        : "") || "Refresh to try again.";
    return h(
      "div",
      { className: "contents chart-page analytics-page" },
      pageHeader(
        "Analytics",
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

  return { tabDashboard, tabAnalytics, clearAnalyticsCache, clearOwnerInfraCache };
}
