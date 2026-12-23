// Pure member-directory and ban-receipt domain helpers shared by
// frontend/app.js and contract/unit tests.

/**
 * @typedef {import("./api-types.d.ts").BotActionRecord} BotActionRecord
 * @typedef {import("./api-types.d.ts").DirectoryCoverage} DirectoryCoverage
 * @typedef {import("./api-types.d.ts").DirectoryTotalsWire} DirectoryTotalsWire
 * @typedef {import("./api-types.d.ts").MemberSyncState} MemberSyncState
 * @typedef {Exclude<DirectoryCoverage, "complete"> | "unavailable"} MemberCoverageBadgeKey
 * @typedef {{ readonly label: string, readonly tone: "warn", readonly title: string }} MemberCoverageBadgeSpec
 * @typedef {{
 *   readonly coverage?: DirectoryCoverage | "unavailable" | (string & {}) | null,
 *   readonly reconciliation_reason?: DirectoryTotalsWire["reconciliation_reason"] | null,
 *   readonly gap_at?: DirectoryTotalsWire["gap_at"] | null,
 *   readonly status_reason?: DirectoryTotalsWire["status_reason"] | null,
 *   readonly next_attempt_at?: DirectoryTotalsWire["next_attempt_at"] | null,
 * }} MemberDirectoryBadgeInput
 * @typedef {{
 *   readonly label: string,
 *   readonly tone: "warn",
 *   readonly title: string,
 *   readonly importLink: string | null,
 * }} MemberDirectoryBadge
 */

/** @type {Record<MemberCoverageBadgeKey, MemberCoverageBadgeSpec>} */
export const MEMBER_DIRECTORY_COVERAGE = {
  not_started: { label: "not imported", tone: "warn", title: "Open Members to check initial import availability." },
  importing: { label: "importing", tone: "warn", title: "The initial member import has yet to finish." },
  stalled: { label: "stalled", tone: "warn", title: "The initial member import has stopped progressing." },
  reconciling: { label: "reconciling", tone: "warn", title: "The bot is scheduled to recover member coverage." },
  uncertain: { label: "unverified", tone: "warn", title: "The member list may be out of date. Open Members for recovery options." },
  unavailable: { label: "unavailable", tone: "warn", title: "This server's member directory could not be read." },
};

// Gap reasons are stored by the bot. Connection reasons get a label; anything
// else is a member or ban change the bot could not save.
/** @type {Record<string, string>} */
export const MEMBER_CONNECTION_GAPS = {
  "bot restarted": "planned bot restart",
  "bot stopped unexpectedly": "the bot stopped unexpectedly",
  "gateway continuity interrupted": "Discord connection was interrupted",
  "guild gateway unavailable": "Discord reported the server as unavailable",
};

/** @type {Record<MemberSyncState, string>} */
export const MEMBER_SYNC_STATUS_LABELS = {
  queued: "Queued",
  running: "Running",
  waiting: "Waiting",
  paused: "Paused",
  needs_attention: "Needs attention",
  complete: "Complete",
};

/** @param {import("./api-types.d.ts").MemberSyncStatusWire["status"] | null | undefined} status */
export function memberSyncStatusLabel(status) {
  const key = status || "needs_attention";
  return Object.hasOwn(MEMBER_SYNC_STATUS_LABELS, key)
    ? MEMBER_SYNC_STATUS_LABELS[/** @type {MemberSyncState} */ (key)]
    : String(key);
}

// Readable bot-action results, in Bot actions and the ban and unban receipts.
/** @type {Record<string, string>} */
export const BAN_ACTION_OUTCOMES = {
  banned: "Banned in Discord.",
  unbanned: "Unbanned in Discord.",
  already_unbanned: "Already unbanned in Discord.",
  cannot_ban_owner: "Refused: the server owner can't be banned.",
  cannot_ban_bot: "Refused: jModGuard can't ban itself.",
  bot_missing_ban_permission: "Refused: jModGuard needs the Ban Members permission.",
  bot_missing_permissions: "Discord refused: jModGuard lacks Ban Members or its role is too low.",
  target_role_not_below_bot: "Refused: this member's highest role is not below jModGuard's.",
  target_role_not_below_moderator: "Refused: this member's highest role is not below yours.",
  unknown_user: "Refused: Discord has no user with this ID.",
  ban_in_progress: "Refused: another ban or unban for this user was in progress. Try again.",
  permission_revoked: "Refused: you no longer have permission for this action.",
  permission_check_unavailable: "Discord couldn't confirm your permissions. Try again.",
  ban_check_unavailable: "Discord couldn't be checked before the ban. Try again.",
  discord_rejected: "Discord rejected the request.",
  discord_outcome_unknown: "Discord's answer was lost. Check Discord before trying again.",
  request_timed_out: "Discord didn't answer in time. Check Discord before trying again.",
  expired_before_execution: "The bot didn't pick this up in time. It may be offline.",
  worker_outcome_unknown: "The bot stopped before it saved a result. Check Discord.",
  cancelled_before_execution: "Cancelled on request.",
  superseded_by_newer_request: "Replaced by a newer request.",
  superseded_by_config_write: "Replaced by a newer save.",
  enrollment_ended: "The bot left this server before the request ran.",
  log_channel_set: "Log channel saved.",
  log_channel_cleared: "Log channel cleared.",
  invalid_log_channel: "Refused: this isn't a text channel in this server.",
  member_sync_updated: "Member import updated.",
  member_sync_already_completed: "The member import was already finished.",
  left_guild: "The bot left this server.",
  already_left: "The bot had already left this server.",
};

/**
 * @param {string | null | undefined} reason
 * @param {string} when
 */
export function memberGapCause(reason, when) {
  const key = reason || "";
  const label = Object.hasOwn(MEMBER_CONNECTION_GAPS, key) ? MEMBER_CONNECTION_GAPS[key] : null;
  return label
    ? `The bot was offline or reconnected${when} (${label})`
    : reason
      ? `The bot could not save a member or ban change${when} (${reason})`
      : `The bot recorded a coverage gap${when}`;
}

/** @param {unknown} value */
export function memberInstant(value) {
  if (value === null || value === undefined || value === "") return null;
  const date = new Date(typeof value === "string" && !/^\d+$/.test(value) ? value : Number(value));
  return Number.isNaN(date.getTime()) ? null : date;
}

// One zone label across the Members view: "PT" rather than PDT beside PST.
/** @param {unknown} value */
export function memberTime(value) {
  const date = memberInstant(value);
  if (!date) return "Unknown";
  /** @type {Intl.DateTimeFormatOptions} */
  const options = { year: "numeric", month: "short", day: "numeric", hour: "numeric", minute: "2-digit" };
  try {
    return date.toLocaleString(undefined, { ...options, timeZoneName: "shortGeneric" });
  } catch {
    return date.toLocaleString(undefined, options);
  }
}

/** @param {unknown} gapAt */
export function memberGapWhen(gapAt) {
  return gapAt ? ` at ${memberTime(gapAt)}` : "";
}

/** @param {number} ms */
export function memberDuration(ms) {
  const minutes = Math.round(ms / 60000);
  if (minutes < 1) return "under 1 min";
  if (minutes < 60) return `${minutes} min`;
  const rest = minutes % 60;
  return `${Math.floor(minutes / 60)} h${rest ? ` ${rest} min` : ""}`;
}

/**
 * @param {number} number
 * @param {number} offset
 * @param {number} rows
 * @param {number | null | undefined} total
 */
export function memberPageLabel(number, offset, rows, total) {
  if (!rows) return number === 1 ? "No results" : `Page ${number} · no results`;
  const end = (offset + rows).toLocaleString();
  return `Page ${number} · ${(offset + 1).toLocaleString()}–${end}${Number.isInteger(total) ? ` of ${/** @type {number} */ (total).toLocaleString()}` : ""}`;
}

/**
 * @param {MemberDirectoryBadgeInput | null | undefined} directory
 * @param {string} guildId
 * @param {{ importingLabel?: string, canOpenImport?: boolean }} [options]
 * @returns {MemberDirectoryBadge | null}
 */
export function formatMemberDirectoryBadge(directory, guildId, options = {}) {
  const { importingLabel = "importing", canOpenImport = false } = options;
  const coverage = directory?.coverage;
  if (!coverage || !Object.hasOwn(MEMBER_DIRECTORY_COVERAGE, coverage)) return null;
  const badge = MEMBER_DIRECTORY_COVERAGE[/** @type {MemberCoverageBadgeKey} */ (coverage)];
  const details = [badge.title];
  if (directory.reconciliation_reason || directory.gap_at) {
    details.push(memberGapCause(directory.reconciliation_reason, memberGapWhen(directory.gap_at)) + ".");
  }
  if (directory.status_reason) details.push(directory.status_reason);
  if (directory.next_attempt_at) details.push(`Next attempt: ${memberTime(directory.next_attempt_at)}`);
  else if (coverage === "stalled") details.push("Next attempt: not scheduled");
  return {
    ...badge,
    label: coverage === "importing" ? importingLabel : badge.label,
    title: details.join(" "),
    importLink: coverage === "not_started" && canOpenImport
      ? `?list=members&guild=${encodeURIComponent(guildId)}`
      : null,
  };
}

/**
 * @param {{ readonly outcome?: BotActionRecord["outcome"] }} job
 * @returns {string | null}
 */
export function botActionOutcomeText(job) {
  const outcome = job.outcome;
  if (!outcome) return null;
  return (Object.hasOwn(BAN_ACTION_OUTCOMES, outcome) ? BAN_ACTION_OUTCOMES[outcome] : undefined) || outcome;
}

/** @param {{ readonly state: BotActionRecord["state"] | (string & {}), readonly outcome?: BotActionRecord["outcome"] }} job */
export function banReceiptText(job) {
  if (job.state === "succeeded") return botActionOutcomeText(job) || "Banned in Discord.";
  if (job.state === "pending" || job.state === "claimed") return "Queued. Waiting for the bot to pick it up…";
  if (job.state === "running") return "The bot is banning this user…";
  if (job.state === "uncertain") return botActionOutcomeText(job) || "The result is unknown. Check Discord.";
  return botActionOutcomeText(job) || `Ban ${job.state}.`;
}
