/**
 * Pure moderation case (#624), evidence signature sniffing, and ban reason /
 * display-name formatting (#625) helpers.
 */

/** @typedef {import("./api-types.d.ts").CaseAction} CaseAction */
/** @typedef {import("./api-types.d.ts").CaseOutcome} CaseOutcome */
/** @typedef {import("./api-types.d.ts").CaseSourceKind} CaseSourceKind */
/** @typedef {keyof typeof import("./icons.js").ICON_PATHS} CaseIconName */
/** @typedef {import("./icons.js").IconIntent} CaseIconIntent */
/** @typedef {{ label: string, badge: string, icon: CaseIconName }} CaseActionStyle */
/** @typedef {{ label: string, badge: string, icon: CaseIconName, intent: CaseIconIntent, result: string }} CaseOutcomeStyle */
/** @typedef {{ display_name?: string | null, username?: string | null }} DirectoryNameEntry */

/** @param {boolean | null | undefined} cleanupPending */
export function caseCleanupState(cleanupPending) {
  return cleanupPending ? "pending" : "complete";
}

// Case file (#624): one label, badge color and icon per stored action and outcome.
/** @type {Record<CaseAction, CaseActionStyle>} */
export const CASE_ACTIONS = {
  ban: { label: "Ban", badge: "badge-error", icon: "hammer" },
  kick: { label: "Kick", badge: "badge-error", icon: "log-out" },
  timeout: { label: "Timeout", badge: "badge-warning", icon: "clock" },
  warning: { label: "Warning", badge: "badge-warning", icon: "alert-triangle" },
  delete: { label: "Message delete", badge: "badge-info", icon: "message-x" },
  unban: { label: "Unban", badge: "badge-success", icon: "user-check" },
  timeout_removal: { label: "Timeout removed", badge: "badge-success", icon: "clock" },
};

/** @type {Record<CaseOutcome, CaseOutcomeStyle>} */
export const CASE_OUTCOMES = {
  succeeded: { label: "Succeeded", badge: "badge-success", icon: "check-circle", intent: "success", result: "Discord action succeeded" },
  failed: { label: "Failed", badge: "badge-error", icon: "x-circle", intent: "danger", result: "Discord action failed" },
  uncertain: { label: "Uncertain", badge: "badge-warning", icon: "alert-circle", intent: "warning", result: "Discord result uncertain" },
  attempted: { label: "Attempted", badge: "badge-info", icon: "clock", intent: "info", result: "Waiting for Discord's result" },
};

/** @type {Record<CaseSourceKind, string>} */
export const CASE_SOURCES = {
  application: "Recorded by jModGuard when it acted",
  discord_audit: "From the Discord audit log",
  gateway_observation: "Seen in Discord; who did it was not reported",
};

/**
 * @template T
 * @param {Partial<Record<string, T>>} table
 * @param {string | null | undefined} value
 * @returns {T | null}
 */
export function caseEntry(table, value) {
  const key = value || "";
  return Object.hasOwn(table, key) ? (table[key] ?? null) : null;
}

// Names come from the Members directory through the case API; an unknown user keeps their ID.
/**
 * @param {string | null | undefined} id
 * @param {Record<string, DirectoryNameEntry | undefined> | null | undefined} names
 * @returns {{ id: string | null, name: string | null, handle: string | null }}
 */
export function casePerson(id, names) {
  const known = id && names && Object.hasOwn(names, id) ? names[id] : null;
  return { id: id || null, name: known?.display_name || null, handle: known?.username || null };
}

// No actor is not jModGuard: only the case source can say automod acted.
/**
 * @param {string | null | undefined} id
 * @param {Record<string, DirectoryNameEntry | undefined> | null | undefined} names
 * @returns {string | null}
 */
export function casePersonText(id, names) {
  if (!id) return null;
  return casePerson(id, names).name || `user ${id}`;
}

/**
 * @param {unknown} source
 * @returns {string | null}
 */
export function caseSourceKind(source) {
  return source && typeof source === "object" ? Object.keys(source)[0] || null : null;
}

// A case jModGuard recorded itself with no moderator is automod; any other missing
// moderator is unknown. Lists pass the summary's source_kind, the case file its source.
/**
 * @param {string | null | undefined} actorId
 * @param {string | null | undefined} sourceKind
 */
export function caseAutomatic(actorId, sourceKind) {
  return !actorId && sourceKind === "application";
}

/** @type {readonly (readonly [string, readonly number[]])[]} */
const IMAGE_SIGNATURES = [
  ["image/png", [0x89, 0x50, 0x4e, 0x47]],
  ["image/jpeg", [0xff, 0xd8, 0xff]],
  ["image/gif", [0x47, 0x49, 0x46, 0x38]],
];

// Evidence is served as opaque bytes; only known image signatures get a preview.
/**
 * @param {Uint8Array} bytes
 * @returns {string | null}
 */
export function sniffImageType(bytes) {
  for (const [type, signature] of IMAGE_SIGNATURES) {
    if (signature.every((byte, i) => bytes[i] === byte)) return type;
  }
  /**
   * @param {number} from
   * @param {number} to
   */
  const text = (from, to) => String.fromCharCode(...bytes.slice(from, to));
  return text(0, 4) === "RIFF" && text(8, 12) === "WEBP" ? "image/webp" : null;
}

export const EVIDENCE_PREVIEW_BYTES = 8 * 1024 * 1024;

/** @param {unknown} bytes */
export function evidenceSize(bytes) {
  const value = Number(bytes);
  if (!Number.isFinite(value) || value <= 0) return "";
  return value < 1024 * 1024
    ? `${Math.max(1, Math.round(value / 1024))} KB`
    : `${(value / (1024 * 1024)).toFixed(1)} MB`;
}

// Bans page (#625). Rows come from the ban records; display names come from the
// row or the member directory, and IDs only appear as copyable chips.
export const AUTOMOD_BAN_REASON = /^\[automod:([^\]]+)\]\s*/;

// Texts the bot stores in place of a reason: Discord's audit entry had none, or
// no audit entry named the ban yet. Both show as a muted placeholder.
/** @type {Record<string, string>} */
export const BAN_REASON_PLACEHOLDERS = {
  "No reason provided": "No reason given",
  "Reason unavailable": "Reason unavailable",
};

/**
 * @param {unknown} reason
 * @returns {{ rule: string | null, text: string, placeholder: string | null }}
 */
export function banReasonParts(reason) {
  const raw = String(reason || "");
  const automod = AUTOMOD_BAN_REASON.exec(raw);
  const rest = (automod ? raw.slice(automod[0].length) : raw).trim();
  const placeholder = Object.hasOwn(BAN_REASON_PLACEHOLDERS, rest)
    ? (BAN_REASON_PLACEHOLDERS[rest] ?? null)
    : rest
      ? null
      : "No reason given";
  return { rule: automod ? (automod[1] ?? null) : null, text: placeholder ? "" : rest, placeholder };
}

/**
 * @param {string} id
 * @param {string | null | undefined} storedName
 * @param {string | null | undefined} storedDisplay
 * @param {Record<string, DirectoryNameEntry | undefined> | null | undefined} names
 * @returns {{ id: string, name: string | null, handle: string | null }}
 */
export function banPerson(id, storedName, storedDisplay, names) {
  const known = id && names && Object.hasOwn(names, id) ? names[id] : null;
  const handle = storedName || known?.username || null;
  return { id, name: storedDisplay || known?.display_name || handle, handle };
}

// The one place a ban names its user: "Name (@handle)", else "user <id>".
/** @param {{ id: string, name: string | null, handle: string | null }} person */
export function banPersonText(person) {
  if (!person.name) return `user ${person.id}`;
  return person.handle && person.handle !== person.name ? `${person.name} (@${person.handle})` : person.name;
}
