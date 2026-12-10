// Pure Audit Log formatting and event-summary helpers shared by
// frontend/app.js and contract/unit tests.

/**
 * @typedef {import("./api-types.d.ts").AuditExtraEventType} AuditExtraEventType
 * @typedef {import("./api-types.d.ts").CoreLogEventType} CoreLogEventType
 * @typedef {import("./api-types.d.ts").EventRowWire} EventRowWire
 * @typedef {CoreLogEventType | AuditExtraEventType} KnownAuditEventType
 * @typedef {(data: Record<string, unknown>) => readonly (string | null)[]} AuditEventFormatter
 */

// Audit Log events written outside the log-channel routes in event_types.
/** @type {readonly AuditExtraEventType[]} */
export const AUDIT_EXTRA_EVENT_TYPES = [
  "ban_reason_edit",
  "command_enabled",
  "server_admin_requested",
  "server_admin_approved",
  "server_admin_denied",
  "server_enrollment_requested",
  "server_enrollment_approved",
  "server_enrollment_denied",
  "server_enrollment_removed",
];

// Command rows are written after the command succeeds, but `!timeout` stores
// "timeout" both when it adds and when it removes a timeout.
/** @type {Record<string, string>} */
export const AUDIT_MOD_ACTION_DONE = {
  ban: "Banned",
  kick: "Kicked",
  softban: "Softbanned",
  unban: "Unbanned",
  timeout: "Timeout changed",
  warn: "Warned",
  warnclear: "Warnings cleared",
  purge: "Purged",
  slowmode: "Slowmode set",
};

/** @param {unknown} value */
export function auditText(value) {
  return typeof value === "string" && value.trim() ? value.trim() : typeof value === "number" ? String(value) : null;
}

/**
 * @param {string} label
 * @param {Record<string, unknown>} data
 * @param {string} [empty]
 */
export function auditReason(label, data, empty = "No reason given") {
  return `${label}: ${auditText(data.reason) ?? empty}`;
}

/** @param {Record<string, unknown>} data */
export function auditSource(data) {
  return data.source === "discord" ? "via Discord" : data.source === "webui" ? "via the Web UI" : null;
}

/** @param {unknown} value */
export function auditTime(value) {
  const date = new Date(/** @type {string | number} */ (value));
  return Number.isNaN(date.getTime())
    ? null
    : date.toLocaleString(undefined, { month: "numeric", day: "numeric", hour: "numeric", minute: "2-digit" });
}

// One readable line per event type. Each returns only fields people need:
// internal payload fields such as audit_after_ms or action_id stay in Raw.
/** @type {Record<KnownAuditEventType, AuditEventFormatter>} */
export const AUDIT_EVENT_SUMMARIES = {
  member_join: () => ["Joined the server"],
  member_leave: () => ["Left the server"],
  member_ban: (data) => [
    auditReason("Banned", data, "Reason unavailable"),
    auditSource(data),
  ],
  member_unban: (data) => [
    auditText(data.reason) ? auditReason("Unbanned", data) : "Unbanned",
    auditSource(data),
    data.outcome === "already_unbanned" ? "Already unbanned" : null,
  ],
  member_kick: (data) => [auditReason("Kicked", data)],
  message_edit: () => ["Message edited"],
  message_delete: () => ["Message deleted"],
  message_bulk_delete: () => ["Messages deleted in bulk"],
  // Automod rows store the rule's action, also after a failed or skipped attempt.
  automod: (data) => [
    auditReason(auditText(data.action) ? `Automod ${auditText(data.action)} action` : "Automod action", data),
    auditText(data.rule) ? `Rule: ${data.rule}` : null,
  ],
  mod_action: (data) => {
    const actionKey = typeof data.action === "string" ? data.action : "";
    const verb = Object.hasOwn(AUDIT_MOD_ACTION_DONE, actionKey) ? AUDIT_MOD_ACTION_DONE[actionKey] : undefined;
    return [auditReason(verb ?? "Moderation command", data), "via command"];
  },
  timeout_add: (data) => [auditTime(data.until) ? `Timed out until ${auditTime(data.until)}` : "Timed out"],
  timeout_remove: () => ["Timeout removed"],
  plan_executed: (data) => [
    auditText(data.command) ? `Ran command ${data.command}` : "Ran a command",
    Number.isInteger(data.steps) ? `${data.steps} ${data.steps === 1 ? "step" : "steps"}` : null,
  ],
  system: (data) => ["System event", auditText(data.message) ?? auditText(data.reason)],
  ban_reason_edit: (data) => [
    `Ban reason changed from “${auditText(data.previous_reason) ?? "No reason given"}” to “${auditText(data.reason) ?? "No reason given"}”`,
  ],
  server_admin_requested: () => ["Requested server admin access"],
  server_admin_approved: () => ["Server admin request approved"],
  server_admin_denied: () => ["Server admin request denied"],
  server_enrollment_requested: () => ["Requested server enrollment"],
  server_enrollment_approved: () => ["Server enrollment request approved"],
  server_enrollment_denied: () => ["Server enrollment request denied"],
  server_enrollment_removed: () => ["Removed server enrollment"],
  command_enabled: (data) => [
    `Command ${auditText(data.command) ?? "unknown"} turned ${data.enabled ? "on" : "off"}`,
    data.scope === "global" ? "for every server" : "for this server",
  ],
};

// The readable summary, or null when the type is unknown or the data is not a JSON object.
/**
 * @param {Pick<EventRowWire, "event_type" | "data">} record
 * @returns {{ text: string, banId: unknown } | null}
 */
export function auditEventSummary(record) {
  const format = Object.hasOwn(AUDIT_EVENT_SUMMARIES, record.event_type)
    ? AUDIT_EVENT_SUMMARIES[/** @type {KnownAuditEventType} */ (record.event_type)]
    : null;
  if (!format) return null;
  /** @type {unknown} */
  let data;
  try {
    data = JSON.parse(record.data || "{}");
  } catch {
    return null;
  }
  if (!data || typeof data !== "object" || Array.isArray(data)) return null;
  const obj = /** @type {Record<string, unknown>} */ (data);
  return { text: format(obj).filter(Boolean).join(" · "), banId: obj.ban_id ?? null };
}
