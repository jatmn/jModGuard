/**
 * Workspace list configurations (Cases, Bans, Members, Audit Log) and readable
 * moderation-case timeline formatting.
 */

import {
  CASE_ACTIONS,
  CASE_OUTCOMES,
  CASE_SOURCES,
  caseAutomatic,
  caseEntry,
  casePersonText,
  caseSourceKind,
} from "./case-format.js";

/** @typedef {import("./list-controls.js").ListConfig} ListConfig */
/** @typedef {import("./case-format.js").DirectoryNameEntry} DirectoryNameEntry */

/**
 * @typedef {{
 *   action?: string | null,
 *   outcome?: string | null,
 *   source?: unknown,
 *   actor_id?: string | null,
 *   redacted?: { actor?: boolean } | null,
 *   occurred_at_ms?: number | null,
 * }} CaseTimelineRecord
 */

/**
 * @typedef {{
 *   id?: string | null,
 *   sequence?: string | number | null,
 *   entry?: {
 *     actor_id?: string | null,
 *     recorded_at_ms?: number | null,
 *     body?: {
 *       note?: { text?: string | null } | null,
 *       correction?: {
 *         reason?: "clear" | { set?: string | null } | null,
 *         outcome?: string | null,
 *         explanation?: string | null,
 *       } | null,
 *       removed?: unknown,
 *       policy?: {
 *         description?: string | null,
 *         rule_id?: string | null,
 *         revision?: string | number | null,
 *       } | null,
 *     } | null,
 *   } | null,
 * }} CaseTimelineHistoryItem
 */

/**
 * @typedef {{
 *   key: string | number | null | undefined,
 *   icon: keyof typeof import("./icons.js").ICON_PATHS,
 *   intent: import("./icons.js").IconIntent,
 *   title: string,
 *   detail?: string | null,
 *   note?: string | null,
 *   meta?: string | null,
 *   at?: number | null,
 * }} CaseTimelineEntry
 */

// Readable timeline entries; never the stored JSON.
/**
 * @param {CaseTimelineRecord} c
 * @param {readonly CaseTimelineHistoryItem[]} history
 * @param {Record<string, DirectoryNameEntry | undefined> | null | undefined} names
 * @returns {CaseTimelineEntry[]}
 */
export function caseTimeline(c, history, names) {
  const action = caseEntry(CASE_ACTIONS, c.action);
  const outcome = caseEntry(CASE_OUTCOMES, c.outcome);
  const source = caseSourceKind(c.source);
  /** @type {CaseTimelineEntry[]} */
  const items = [
    {
      key: "created",
      icon: action?.icon || "briefcase",
      intent: "info",
      title: `${action?.label || "Action"} recorded`,
      detail: c.actor_id
        ? `By ${casePersonText(c.actor_id, names)}`
        : c.redacted?.actor
          ? "Moderator removed on request"
          : caseAutomatic(c.actor_id, source)
            ? "By jModGuard automod"
            : "Moderator not recorded",
      meta: caseEntry(CASE_SOURCES, source),
      at: c.occurred_at_ms,
    },
    {
      key: "result",
      icon: outcome?.icon || "alert-circle",
      intent: outcome?.intent || "neutral",
      title: outcome?.result || `Outcome: ${c.outcome || "unknown"}`,
    },
  ];
  for (const item of history) {
    const entry = item.entry || {};
    const body = entry.body || {};
    const who = casePersonText(entry.actor_id, names);
    const by = who ? ` by ${who}` : "";
    const base = { key: item.id || item.sequence, at: entry.recorded_at_ms };
    if (body.note) {
      items.push({
        ...base,
        icon: "message-square",
        intent: "info",
        title: `Note added${by}`,
        note: body.note.text,
      });
    } else if (body.correction) {
      const fix = body.correction;
      const reason =
        fix.reason === "clear"
          ? "Reason cleared."
          : typeof fix.reason === "object" && fix.reason?.set != null
            ? `Reason changed to: ${fix.reason.set}`
            : null;
      const changed = fix.outcome
        ? `Outcome set to ${caseEntry(CASE_OUTCOMES, fix.outcome)?.label || fix.outcome}.`
        : null;
      items.push({
        ...base,
        icon: "pencil",
        intent: "warning",
        title: `Record corrected${by}`,
        detail: [changed, reason].filter(Boolean).join(" ") || null,
        note: fix.explanation || null,
      });
    } else if (body.removed) {
      items.push({
        ...base,
        icon: "trash",
        intent: "neutral",
        title: "Entry removed on request",
        detail: "A deletion request removed this entry's text.",
      });
    } else if (body.policy) {
      items.push({
        ...base,
        icon: "shield",
        intent: "success",
        title: "Rule matched",
        detail: body.policy.description || null,
        meta: `Rule ${body.policy.rule_id} · revision ${body.policy.revision}`,
      });
    } else {
      items.push({
        ...base,
        icon: "file-text",
        intent: "neutral",
        title: "History entry",
        detail: "This kind of entry can't be shown here yet.",
      });
    }
  }
  return items;
}

/** @type {ListConfig} */
export const CASE_LIST = {
  list: "cases",
  filterLabel: "Filter cases",
  searchPlaceholder: "Reason, case or user ID, action, outcome",
  defaultSort: "date",
  defaultDir: "desc",
  filters: [
    { key: "action", label: "Action", options: CASE_ACTIONS },
    { key: "outcome", label: "Outcome", options: CASE_OUTCOMES },
    { key: "subject", label: "Subject", kind: "user", idLabel: "Subject user ID" },
    { key: "actor", label: "Moderator", kind: "user", idLabel: "Moderator user ID" },
  ],
  columns: [
    { key: "case", label: "Case" },
    { key: "action", label: "Action" },
    { key: "outcome", label: "Outcome" },
    { key: "subject", label: "Subject", title: "Sort by subject ID" },
    { key: "actor", label: "Moderator", title: "Sort by moderator ID" },
    { key: "date", label: "When", initialDir: "desc", orderLabels: { desc: "Newest first", asc: "Oldest first" } },
  ],
};

/** @type {ListConfig} */
export const BANS_LIST = {
  list: "bans",
  filterLabel: "Filter bans",
  defaultSort: "date",
  defaultDir: "desc",
  searchPlaceholder: "User, ID, reason or moderator",
  columns: [
    { key: "subject", label: "Banned user" },
    { key: "id", label: "ID" },
    { key: "status", label: "Status" },
    { key: "actor", label: "Moderator" },
    { key: "reason", label: "Reason" },
    { key: "date", label: "Time", initialDir: "desc", orderLabels: { desc: "Newest first", asc: "Oldest first" } },
  ],
  filters: [
    { key: "subject", label: "User", kind: "text", placeholder: "Name or ID" },
    { key: "actor", label: "Moderator" },
    { key: "reason", label: "Reason contains", kind: "text" },
    { key: "status", label: "Status", options: { active: { label: "Active" }, unbanned: { label: "Unbanned" } } },
  ],
};

/** @type {ListConfig} */
export const MEMBERS_LIST = {
  list: "members",
  filterLabel: "Filter members",
  searchPlaceholder: "User ID, mention, display name or username",
  defaultSort: "joined",
  defaultDir: "desc",
  dateLabels: { from: "Joined from", to: "Joined to" },
  filters: [
    {
      key: "status",
      label: "Status",
      emptyLabel: "Current members",
      options: {
        banned: { label: "Currently banned" },
        previously_banned: { label: "Previously banned" },
        all: { label: "All retained" },
      },
    },
  ],
  columns: [
    { key: "name", label: "Member" },
    { key: "user_id", label: "User ID" },
    { key: "joined", label: "Joined", initialDir: "desc", orderLabels: { desc: "Newest first", asc: "Oldest first" } },
    { key: "status", label: "Status" },
  ],
};

/** @type {ListConfig} */
export const EVENTS_LIST = {
  list: "events",
  filterLabel: "Filter the audit log",
  searchPlaceholder: "Reason, name, ID or event",
  defaultSort: "date",
  defaultDir: "desc",
  filters: [
    { key: "event", label: "Event", emptyLabel: "All events" },
    { key: "subject", label: "User", kind: "text", placeholder: "Name or ID" },
    { key: "actor", label: "Actor", kind: "text", placeholder: "Name or ID" },
  ],
  // Older Audit Log links name the user ID filter `user`.
  legacyFilters: { user: "subject" },
  columns: [
    { key: "date", label: "Time", initialDir: "desc", orderLabels: { desc: "Newest first", asc: "Oldest first" } },
    { key: "event", label: "Event" },
    { key: "user", label: "User", title: "Sort by user ID" },
    { key: "actor", label: "Actor", title: "Sort by actor ID" },
  ],
};

/** @type {Map<string, ListConfig>} */
export const WORKSPACE_LISTS = new Map(
  [CASE_LIST, BANS_LIST, MEMBERS_LIST, EVENTS_LIST].map((config) => [config.list, config]),
);
