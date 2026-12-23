/**
 * Pure data-deletion request metadata, reference formatting, and requester
 * summary generation shared by server and owner deletion views.
 */

/** @typedef {import("./api-types.d.ts").VerificationMethod} VerificationMethod */
/** @typedef {import("./api-types.d.ts").DeletionState} DeletionState */
/** @typedef {import("./api-types.d.ts").ErasureCounts} ErasureCounts */
/** @typedef {import("./api-types.d.ts").DeletionRequest} DeletionRequest */

/** @type {readonly [readonly [VerificationMethod, string], ...(readonly [VerificationMethod, string])[]]} */
export const DELETION_METHODS = [
  ["discord_dm", "A direct message from that account"],
  ["server_message", "A message from that account in this server"],
  ["signed_in_ticket", "A support ticket the account opened while signed in"],
  ["other_channel", "Another reply from that account"],
];

/** @type {Record<DeletionState, import("./case-format.js").CaseActionStyle>} */
export const DELETION_STATES = {
  verifying: { label: "Waiting for verification", badge: "badge-warning", icon: "clock" },
  verified: { label: "Verified, waiting for confirmation", badge: "badge-info", icon: "user-check" },
  queued: { label: "In progress", badge: "badge-info", icon: "refresh" },
  attention: { label: "Needs attention", badge: "badge-error", icon: "alert-circle" },
  complete: { label: "Complete", badge: "badge-success", icon: "check-circle" },
};

/** @type {Record<string, string>} */
export const DELETION_ATTENTION = {
  moderation_in_progress: "A ban for this account is still being recorded. Retry in a few minutes.",
  evidence_cleanup_pending: "Private evidence files could not be deleted yet. Check evidence storage, then retry.",
  cases_remaining: "A moderation case still names this account. Retry, or remove the case.",
  erasure_failed: "The erasure stopped before finishing. Retry. If it keeps stopping, contact the bot operator.",
  servers_missing: "Some servers have no finished request yet. The result is shown once every server is complete.",
};

/** @type {readonly (readonly [Exclude<keyof ErasureCounts, "retained_active_bans">, string])[]} */
export const DELETION_COUNTS = [
  ["directory_entries", "member-directory entries"],
  ["message_snapshots", "saved message snapshots"],
  ["cases_redacted", "moderation cases edited"],
  ["history_entries", "case history entries edited"],
  ["evidence_items", "evidence items removed"],
  ["audit_records", "unresolved audit records"],
  ["core_records", "warnings, ban list and audit log records"],
];

/**
 * @param {{ randomUUID: () => string }} [cryptoImpl]
 * @returns {string}
 */
export function newDeletionRequestId(cryptoImpl) {
  const provider = cryptoImpl ?? (typeof window !== "undefined" ? window.crypto : globalThis.crypto);
  return provider.randomUUID().replaceAll("-", "");
}

/** @param {string | null | undefined} id */
export function deletionReference(id) {
  return String(id || "").slice(0, 8).toUpperCase();
}

/** @param {number | null | undefined} ms */
export function deletionDate(ms) {
  return typeof ms === "number" && Number.isFinite(ms)
    ? new Date(ms).toLocaleDateString(undefined, { year: "numeric", month: "long", day: "numeric" })
    : "an unknown date";
}

/**
 * Private result for the handler to send the requester. It never contains the
 * requester's ID, names or message text.
 *
 * @param {Pick<Partial<DeletionRequest>, "request_id" | "completed_at_ms"> & {
 *   result?: Partial<ErasureCounts> | null,
 * }} request
 * @param {string} where
 */
export function deletionResultText(request, where) {
  /** @type {Partial<ErasureCounts>} */
  const result = request.result || {};
  const removed = DELETION_COUNTS
    .filter(([key]) => Number(result[key]) > 0)
    .map(([key, label]) => `${result[key]} ${label}`);
  const lines = [
    `Your data deletion request (reference ${deletionReference(request.request_id)}) for ${where} was completed on ${deletionDate(request.completed_at_ms)}.`,
    removed.length
      ? `We removed or redacted: ${removed.join(", ")}.`
      : Number(result.retained_active_bans) > 0
        ? "Apart from the active ban described below, we found no stored data about your account to remove."
        : "We found no stored data about your account.",
    "Your Discord ID, message excerpts and other identifying details were removed from moderation cases and their history. Other members' information in those cases was kept.",
    "Moderation actions already taken in Discord, such as bans, were not changed, and messages already posted to Discord are handled by Discord and the server.",
  ];
  if (Number(result.retained_active_bans) > 0) {
    lines.push("An active ban keeps only your Discord ID, so the ban can still be lifted later. Ask us again after it ends if you want that removed too.");
  }
  lines.push("If you stay in or rejoin the server, new activity can create new records. Backups taken earlier expire under our hosting provider's retention period.");
  return lines.join("\n\n");
}
