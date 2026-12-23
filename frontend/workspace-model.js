// Pure workspace navigation, rule quick-switch, analytics projection, and
// bot-action cancellation helpers shared by frontend/app.js and unit tests.
import { GUILD_ACCESS_RANK } from "./enrollment-model.js";
import { READ_REFRESH_MS } from "./read-cache.js";
import {
  MEDIA_RULE_PRESET,
  ONBOARDING_TRAP_RULE,
  isCustomRuleId,
  spamConfigured,
  spamRule,
} from "./rule-model.js";

/**
 * @typedef {import("./api-types.d.ts").BotActionRecord} BotActionRecord
 * @typedef {import("./api-types.d.ts").DiscoveryFailureReason} DiscoveryFailureReason
 * @typedef {import("./api-types.d.ts").MeDiscoveryFailureWire} MeDiscoveryFailureWire
 * @typedef {import("./api-types.d.ts").MeGuildAccess} MeGuildAccess
 * @typedef {import("./api-types.d.ts").RuleDefWire} RuleDefWire
 * @typedef {MeGuildAccess | "deletions" | "bot-servers" | "enrollment" | "approver" | "system-logs" | "owner"} WorkspaceTabAccess
 * @typedef {readonly [string, string, WorkspaceTabAccess]} WorkspaceNavItem
 * @typedef {readonly [string, readonly WorkspaceNavItem[]]} WorkspaceNavGroup
 * @typedef {{ tab: "server-enrollment" | "rules" | "commands" | "logchannels", label: string }} SetupStep
 * @typedef {{
 *   readonly id: string,
 *   readonly label: string,
 *   readonly icon: import("./icons.js").IconName,
 *   readonly intent: import("./icons.js").IconIntent,
 *   readonly tabs: readonly string[],
 * }} WorkspaceHub
 * @typedef {"off" | "dry" | "on"} QuickRuleMode
 * @typedef {{
 *   readonly rule_id: string,
 *   readonly effective?: (Partial<RuleDefWire> & { readonly params?: Readonly<Record<string, unknown>> }) | null,
 * }} RuleRecordInput
 * @typedef {{
 *   readonly day: string,
 *   readonly warns: number,
 *   readonly bans: number,
 *   readonly automod: number,
 *   readonly mod_actions: number,
 *   readonly timeouts: number,
 *   readonly joins: number,
 *   readonly leaves: number,
 * }} AnalyticsDayInput
 */

/** @type {readonly string[]} */
export const WORKSPACE_FIELDS = [
  "view",
  "startupStatus",
  "previewAvailability",
  "contentRevision",
  "editor",
  "activity",
  "edits",
];

/** @type {readonly string[]} */
export const WORKSPACE_STATE_FIELDS = ["me", "guilds", "guildId", "tab", "config"];

/** @type {readonly WorkspaceHub[]} */
export const WORKSPACE_HUBS = [
  { id: "command", label: "Command Center", icon: "bar-chart", intent: "analytics", tabs: ["analytics", "platform-analytics", "resources", "usage"] },
  { id: "config", label: "Configuration", icon: "sliders", intent: "neutral", tabs: ["rules", "badwords", "known-spam", "known-bad-images", "commands", "templates", "logchannels", "settings"] },
  { id: "records", label: "Records", icon: "list", intent: "neutral", tabs: ["events", "bans", "members", "actions", "cases", "deletions"] },
  { id: "fleet", label: "Fleet & Access", icon: "crown", intent: "info", tabs: ["servers", "server-enrollment", "server-approvals", "system-log-channels", "server-admins", "owner-deletions", "system-admins"] },
];

// Each sidebar entry declares the minimum access it needs.
/** @type {readonly WorkspaceNavGroup[]} */
export const workspaceNavigation = [
  ["Overview", [
    ["analytics", "Command Center", "dashboard"],
  ]],
  ["Moderation", [
    ["cases", "Cases", "dashboard"],
    ["bans", "Bans", "dashboard"],
    ["members", "Members", "dashboard"],
    ["actions", "Bot actions", "dashboard"],
    ["events", "Audit Log", "dashboard"],
    ["deletions", "Deletions", "deletions"],
  ]],
  ["Automod", [
    ["rules", "Automod Rules", "settings"],
    ["badwords", "Badwords", "settings"],
    ["known-spam", "Known spam", "settings"],
    ["known-bad-images", "Known-bad images", "settings"],
  ]],
  ["Configuration", [
    ["settings", "Settings", "settings"],
    ["logchannels", "Log Channels", "settings"],
    ["commands", "Commands", "settings"],
    ["templates", "Templates", "settings"],
  ]],
  ["Server access", [
    ["servers", "Bot servers", "bot-servers"],
    ["server-enrollment", "Your servers", "enrollment"],
    ["server-approvals", "Server approvals", "approver"],
    ["system-log-channels", "System log channels", "system-logs"],
  ]],
  ["Owner", [
    ["server-admins", "Server admins", "owner"],
    ["resources", "Bot Resources", "owner"],
    ["usage", "Database Usage", "owner"],
    ["platform-analytics", "Platform analytics", "owner"],
    ["owner-deletions", "Deletions (all servers)", "owner"],
    ["system-admins", "System admins", "owner"],
  ]],
];

/** @type {Map<string, WorkspaceTabAccess>} */
export const tabAccess = new Map(
  workspaceNavigation.flatMap(([, items]) => items.map(([tab, , access]) => [tab, access])),
);

/** @type {readonly number[]} */
export const actionReconcileDelays = [1000, 1500, 2500, 5000, 10000, 20000, 40000, 80000, 120000, 150000];

/** @param {string} tab */
export function hubForTab(tab) {
  return WORKSPACE_HUBS.find((hub) => hub.tabs.includes(tab))?.id ?? "command";
}

/** @param {string | null | undefined} tab */
export function isGuildTab(tab) {
  const access = tab ? tabAccess.get(tab) : undefined;
  return access === "deletions" || (typeof access === "string" && Object.hasOwn(GUILD_ACCESS_RANK, access));
}

/**
 * @param {{
 *   preview: boolean,
 *   botOwner: boolean,
 *   access: MeGuildAccess,
 *   systemAdmin: boolean,
 * }} ctx
 */
export function workspaceRoleBadgeFor({ preview, botOwner, access, systemAdmin }) {
  if (preview) return "Preview";
  if (botOwner) return "Owner";
  if (access === "manage") return "Admin";
  if (access === "settings") return "Settings";
  if (access === "moderator") return "Moderator";
  if (access === "dashboard") return "Read-only";
  if (systemAdmin) return "System admin";
  return null;
}

/**
 * @param {{ activity: string, edits: string }} uiState
 * @param {{ preview: boolean, access: MeGuildAccess, canEditSettings: boolean, canBanMembers: boolean }} ctx
 */
export function workspaceStatusFor({ activity, edits }, { preview, access, canEditSettings, canBanMembers }) {
  if (preview) return "Preview — changes disabled";
  if (access === "none") return "";
  if (!canEditSettings) return canBanMembers ? "Dashboard access" : "Read-only access";
  if (activity === "busy") return "Working…";
  if (edits === "dirty") return "Unsaved changes";
  return "Changes saved with each action";
}

/** @type {Readonly<Record<DiscoveryFailureReason, string>>} */
export const DISCOVERY_REASONS = {
  rate_limited: "Discord is limiting requests",
  timed_out: "no answer in time",
  discord_unavailable: "Discord did not answer",
  database_unavailable: "the database did not answer",
  internal: "the check stopped unexpectedly",
};
const DISCOVERY_NAMES_SHOWN = 5;

/**
 * One line per kind of unfinished access check and its reason.
 *
 * @param {readonly MeDiscoveryFailureWire[]} [failures]
 */
export function discoveryFailureLines(failures = []) {
  /** @type {Map<string, { failure: MeDiscoveryFailureWire, names: string[] }>} */
  const groups = new Map();
  for (const failure of failures) {
    const key = `${failure.check}:${failure.reason}`;
    const group = groups.get(key) ?? { failure, names: [] };
    const name = failure.guild_name || failure.guild_id;
    if (name) group.names.push(name);
    groups.set(key, group);
  }
  return [...groups.values()].map(({ failure, names }) => {
    const more = names.length - DISCOVERY_NAMES_SHOWN;
    const servers = names.slice(0, DISCOVERY_NAMES_SHOWN).join(", ") + (more > 0 ? ` and ${more} more` : "");
    const check = failure.check === "server_list" ? "Your Discord server list" : `Your roles in ${servers || "your servers"}`;
    return `${check}: ${DISCOVERY_REASONS[failure.reason]}.`;
  });
}

/**
 * Wait before the access checks run again: doubling from five seconds, and no
 * sooner than Discord takes at least one of the refused requests.
 *
 * @param {readonly MeDiscoveryFailureWire[]} [failures]
 * @param {number} [attempt]
 */
export function discoveryRecheckMs(failures = [], attempt = 0) {
  const retryAfter = failures.length ? Math.min(...failures.map((failure) => failure.retry_after ?? 0)) : 0;
  return Math.max(Math.min(5000 * 2 ** attempt, READ_REFRESH_MS), retryAfter * 1000);
}

// One enabled automod rule, one enabled command and one routed log channel: one
// per setup step. Missing collections count as incomplete, so the guide stays.
/**
 * @param {{
 *   readonly rules?: readonly ({ readonly effective?: { readonly enabled?: boolean } | null } | null | undefined)[],
 *   readonly commands?: readonly ({ readonly effective?: { readonly enabled?: boolean } | null } | null | undefined)[],
 *   readonly log_channels?: readonly ({ readonly effective?: string | number | null } | null | undefined)[],
 * } | null | undefined} cfg
 */
export function setupProgress(cfg) {
  /** @param {readonly ({ readonly effective?: { readonly enabled?: boolean } | null } | null | undefined)[] | undefined} records */
  const enabled = (records) => (records ?? []).some((record) => Boolean(record?.effective?.enabled));
  const routed = (cfg?.log_channels ?? []).some(
    (entry) => Boolean(entry?.effective) && String(entry?.effective) !== "0",
  );
  return { rules: enabled(cfg?.rules), commands: enabled(cfg?.commands), logchannels: routed };
}

/**
 * @param {RuleRecordInput | null | undefined} record
 * @returns {QuickRuleMode}
 */
export function quickRuleState(record) {
  const rule = record?.effective;
  if (!record || !rule?.enabled) return "off";
  if (!isCustomRuleId(record.rule_id) && spamRule(record.rule_id) && !spamConfigured(record.rule_id, rule)) {
    return "off";
  }
  return rule.dry_run ? "dry" : "on";
}

/**
 * @param {RuleRecordInput | null | undefined} record
 * @param {QuickRuleMode} targetMode
 * @param {{ canEditSettings: boolean, isPreview: boolean, canManageServer: boolean }} ctx
 */
export function canQuickSwitchRuleFor(record, targetMode, { canEditSettings, isPreview, canManageServer }) {
  if (!canEditSettings || isPreview) return false;
  if (record?.rule_id === ONBOARDING_TRAP_RULE) {
    const rule = record.effective;
    if (!rule) return false;
    if (targetMode !== "off" && !rule.params?.role_id) return false;
    const rawRemoveRoleIds = rule.params?.remove_role_ids;
    const hasRoleRemovals = Array.isArray(rawRemoveRoleIds)
      ? rawRemoveRoleIds.length > 0
      : rawRemoveRoleIds !== undefined && rawRemoveRoleIds !== null;
    if (targetMode === "on" && !canManageServer && hasRoleRemovals && (!rule.enabled || rule.dry_run)) {
      return false;
    }
    return true;
  }
  if (targetMode === "off") return true;
  const rule = record?.effective;
  if (!record || !rule) return false;
  if (isCustomRuleId(record.rule_id) && rule.params?.preset === MEDIA_RULE_PRESET) {
    return Array.isArray(rule.include_channels) && rule.include_channels.length > 0;
  }
  if (!isCustomRuleId(record.rule_id) && spamRule(record.rule_id)) {
    return spamConfigured(record.rule_id, rule);
  }
  return true;
}

/** @type {readonly string[]} */
export const ANALYTICS_HELP = [
  "Counts come from what the bot recorded, by UTC day. Nothing is fetched from Discord.",
  "Days before the bot started, or while it was offline, show zero.",
  "Each change compares with the previous period of the same length.",
  "Members has no 90-day change: join and leave counts are kept for 92 days.",
  "Some numbers overlap (a warn is also a mod action), so they're never added up.",
  "The heat map counts each automod action, moderator command and spam ban once.",
  "Members is partial while the first import runs.",
  "Open Members to see recovery progress, retry timing, and available controls.",
];

/** @type {Readonly<Record<string, string>>} */
export const MOD_ACTION_LABELS = {
  warn: "Warn",
  warnclear: "Clear warnings",
  ban: "Ban",
  softban: "Softban",
  unban: "Unban",
  kick: "Kick",
  timeout: "Timeout",
  purge: "Purge",
  slowmode: "Slowmode",
};

/** @param {readonly AnalyticsDayInput[] | null | undefined} series */
export function toTrendPoints(series) {
  return (series ?? []).map((point) => ({
    day: point.day,
    warns: point.warns,
    bans: point.bans,
    automod: point.automod,
    modActions: point.mod_actions,
    timeouts: point.timeouts,
    joins: point.joins,
    leaves: point.leaves,
  }));
}

// Running net membership change, shifted to start at zero so the sparkline
// shows its shape even when the server shrinks.
/** @param {readonly { readonly joins?: number, readonly leaves?: number }[]} points */
export function runningNetShape(points) {
  let running = 0;
  const net = points.map((point) => (running += (point.joins ?? 0) - (point.leaves ?? 0)));
  const floor = Math.min(0, ...net);
  return net.map((value) => value - floor);
}

/** @param {Pick<BotActionRecord, "action"> | null | undefined} job */
export function actionIsLogChannel(job) {
  return job?.action?.kind === "set_log_channel" && job.action.event !== "system";
}

/**
 * @param {Pick<BotActionRecord, "action" | "state"> | null | undefined} job
 * @param {{ isPreview: boolean, canEditSettings: boolean, canManageServer: boolean, canBanMembers: boolean }} ctx
 */
export function actionCanCancelFor(job, { isPreview, canEditSettings, canManageServer, canBanMembers }) {
  if (!job || isPreview) return false;
  const kind = job.action?.kind;
  const unstarted = job.state === "pending" || job.state === "claimed";
  switch (kind) {
    case "set_log_channel":
      return actionIsLogChannel(job) && canEditSettings && (unstarted || job.state === "running" || job.state === "uncertain");
    case "member_sync":
      return canManageServer && unstarted;
    case "ban":
    case "unban":
      return canBanMembers && unstarted;
    default:
      return false;
  }
}

/** @param {Pick<BotActionRecord, "state"> | null | undefined} job */
export function actionCancelLabel(job) {
  return job && (job.state === "running" || job.state === "uncertain") ? "Force cancel" : "Cancel";
}

/** @param {Pick<BotActionRecord, "action" | "state"> | null | undefined} job */
export function actionCancelNeedsConfirm(job) {
  return Boolean(job) && actionIsLogChannel(job) && (job?.state === "running" || job?.state === "uncertain");
}
