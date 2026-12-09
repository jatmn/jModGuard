/**
 * Pure Platform Analytics (#618) row projection, fleet share math, and
 * top-five ranking helpers.
 */
import { formatDelta } from "./format-numbers.js";

/** @typedef {Exclude<keyof import("./api-types.d.ts").AnalyticsPoint, "day">} PlatformMetricKey */

/** @type {readonly (readonly [PlatformMetricKey, string, string])[]} */
export const PLATFORM_METRICS = [
  ["warns", "Warnings", "an-warns"],
  ["bans", "Bans", "an-bans"],
  ["automod", "Spam hits", "an-spam"],
  ["mod_actions", "Mod actions", "an-mod"],
  ["timeouts", "Timeouts", "an-timeouts"],
  ["joins", "Joins", "an-joins"],
  ["leaves", "Leaves", "an-leaves"],
];

export const PLATFORM_HELP =
  "Counts come from records the bot stored, bucketed by UTC day; days before recording started show zero. Changes compare with the previous period of the same length; joins and leaves have no 90-day comparison. Actions count automod enforcement and moderator commands once each. Share is a server's part of the fleet total.";

/** @type {readonly (readonly [string, string])[]} */
export const PLATFORM_SERVER_FILTERS = [
  ["all", "All servers"],
  ["active", "Active"],
  ["departed", "Departed"],
  ["activity", "With activity"],
  ["directory", "Member directory incomplete"],
];

/**
 * @typedef {import("./api-types.d.ts").DirectoryCoverage} DirectoryCoverage
 * @typedef {import("./api-types.d.ts").GuildActivityTotals} GuildActivityTotals
 * @typedef {import("./api-types.d.ts").PlatformAnalytics} PlatformAnalytics
 * @typedef {{
 *   status?: string | null,
 *   guilds_unavailable?: number | null,
 *   guilds_counted?: number | null,
 *   servers?: number | null,
 *   guilds_incomplete?: number | null,
 *   by_guild?: Record<string, { current?: number | null, coverage?: DirectoryCoverage | (string & {}) | null } | undefined> | null,
 * }} PlatformMembersSummary
 * @typedef {Partial<Record<PlatformMetricKey, number | null>>} PlatformMetricTotals
 * @typedef {Pick<GuildActivityTotals, "guild_id"> & {
 *   [K in Exclude<keyof GuildActivityTotals, "guild_id" | "previous">]?: GuildActivityTotals[K] | null
 * } & {
 *   previous?: PlatformMetricTotals | null,
 * }} PlatformGuildSnapshot
 * @typedef {PlatformGuildSnapshot & {
 *   actions: number,
 *   previousActions: number,
 *   members: number | null,
 *   directory: { current?: number | null, coverage?: DirectoryCoverage | (string & {}) | null } | null,
 *   coverage: DirectoryCoverage | "outside_snapshot" | "unavailable" | (string & {}) | null,
 * }} PlatformRow
 * @typedef {{
 *   key: string,
 *   label: string,
 *   title: string,
 *   count: number,
 *   text: string | undefined,
 * }} PlatformRankRow
 */

/** @param {PlatformMembersSummary | null | undefined} members */
export function platformMemberStatus(members) {
  if (!members || members.status === "unavailable") return "Member totals are unavailable.";
  const unavailable = members.guilds_unavailable
    ? ` Member totals cover ${members.guilds_counted ?? 0} of ${members.servers ?? 0} servers; the rest were unavailable.`
    : "";
  const incomplete = members.guilds_incomplete
    ? ` ${members.guilds_incomplete} counted ${members.guilds_incomplete === 1 ? "server has" : "servers have"} incomplete member-directory coverage.`
    : "";
  return `Member totals are ${members.status || "complete"}.${unavailable}${incomplete}`;
}

// Enforcement actions counted once each: automod enforcement (including
// dedicated spam bans) plus moderator commands, as in the activity heat map.
/** @param {PlatformMetricTotals | null | undefined} totals */
export function platformActions(totals) {
  return (totals?.automod ?? 0) + (totals?.mod_actions ?? 0);
}

/** @param {{ guild_id: string, name?: string | null }} row */
export function platformServerLabel(row) {
  return row.name || `Server ${row.guild_id}`;
}

// One server row with its display facts, enforcement actions and directory state.
/**
 * @param {PlatformAnalytics | { guilds?: readonly PlatformGuildSnapshot[] | null } | null | undefined} snapshot
 * @param {PlatformMembersSummary | null | undefined} members
 * @param {boolean} membersLoading
 * @param {ReadonlySet<string> | null | undefined} snapshotGuildIds
 * @returns {PlatformRow[]}
 */
export function platformRows(snapshot, members, membersLoading, snapshotGuildIds) {
  const byGuild = members?.by_guild ?? {};
  return (snapshot?.guilds ?? []).map((guild) => {
    const outsideSnapshot = Boolean(snapshotGuildIds && !snapshotGuildIds.has(guild.guild_id));
    const directory = guild.active && Object.hasOwn(byGuild, guild.guild_id) ? (byGuild[guild.guild_id] ?? null) : null;
    /** @type {PlatformRow["coverage"]} */
    let coverage = null;
    if (guild.active && !membersLoading) {
      if (outsideSnapshot) coverage = "outside_snapshot";
      else if (!directory) coverage = "unavailable";
      else if (directory.coverage !== "complete") coverage = directory.coverage ?? null;
    }
    return {
      ...guild,
      actions: platformActions(guild),
      previousActions: platformActions(guild.previous),
      members: directory ? (directory.current ?? null) : null,
      directory,
      coverage,
    };
  });
}

/**
 * @param {number} value
 * @param {number | null | undefined} total
 * @returns {string}
 */
export function sharePercentText(value, total) {
  if (!total) return "0%";
  const percent = (value * 100) / total;
  return percent >= 10 || percent === 0 ? `${Math.round(percent)}%` : `${percent.toFixed(1).replace(/\.0$/, "")}%`;
}

/**
 * @param {readonly PlatformRow[]} rows
 * @param {(row: PlatformRow) => number} value
 * @param {(row: PlatformRow) => string | undefined} [text]
 * @returns {PlatformRankRow[]}
 */
export function platformRankRows(rows, value, text) {
  return rows.map((row) => ({
    key: row.guild_id,
    label: platformServerLabel(row),
    title: `${platformServerLabel(row)} (${row.guild_id})`,
    count: value(row),
    text: text?.(row),
  }));
}

// Most and least active current servers, the largest changes against the
// previous window, and which servers drive a metric's fleet total.
/**
 * @param {readonly PlatformRow[]} rows
 * @param {Partial<Record<PlatformMetricKey, number>>} totals
 */
export function platformRankings(rows, totals) {
  /**
   * @param {PlatformRow} a
   * @param {PlatformRow} b
   */
  const byName = (a, b) =>
    platformServerLabel(a).localeCompare(platformServerLabel(b)) || a.guild_id.localeCompare(b.guild_id);
  // Keep the first five in comparator order. Later ties stay behind earlier rows.
  /**
   * @param {(row: PlatformRow) => boolean} include
   * @param {(a: PlatformRow, b: PlatformRow) => number} compare
   * @returns {PlatformRow[]}
   */
  const leaders = (include, compare) => {
    /** @type {PlatformRow[]} */
    const best = [];
    for (const row of rows) {
      const fifth = best[4];
      if (!include(row) || (best.length === 5 && fifth !== undefined && compare(row, fifth) >= 0)) continue;
      let index = best.length;
      while (index > 0) {
        const prev = best[index - 1];
        if (prev === undefined || compare(row, prev) >= 0) break;
        index--;
      }
      best.splice(index, 0, row);
      if (best.length > 5) best.pop();
    }
    return best;
  };
  const most = leaders((row) => Boolean(row.active) && row.actions > 0, (a, b) => b.actions - a.actions || byName(a, b));
  const least = leaders((row) => Boolean(row.active), (a, b) => a.actions - b.actions || byName(a, b));
  /** @param {PlatformRow} row */
  const change = (row) => row.actions - row.previousActions;
  const movers = leaders(
    (row) => change(row) !== 0,
    (a, b) => Math.abs(change(b)) - Math.abs(change(a)) || byName(a, b),
  );
  /** @param {PlatformMetricKey} field */
  const share = (field) =>
    platformRankRows(
      leaders((row) => (row[field] ?? 0) > 0, (a, b) => (b[field] ?? 0) - (a[field] ?? 0) || byName(a, b)),
      (row) => row[field] ?? 0,
      (row) => sharePercentText(row[field] ?? 0, totals[field]),
    );
  return {
    most: platformRankRows(most, (row) => row.actions),
    least: platformRankRows(least, (row) => row.actions),
    movers: platformRankRows(
      movers,
      (row) => Math.abs(change(row)),
      (row) => formatDelta(row.actions, row.previousActions)?.text,
    ),
    share,
  };
}

/** @type {Record<string, (row: PlatformRow) => string | number>} */
export const PLATFORM_SORTS = {
  name: (row) => platformServerLabel(row).toLowerCase(),
  members: (row) => row.members ?? -1,
  actions: (row) => row.actions,
  ...Object.fromEntries(PLATFORM_METRICS.map(([field]) => [field, (row) => row[field] ?? 0])),
};
