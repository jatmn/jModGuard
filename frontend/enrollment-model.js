// Pure session access, server-enrollment ranking, and access-role helpers
// shared by frontend/app.js and contract/unit tests.

/**
 * @typedef {import("./api-types.d.ts").AccessLevel} AccessLevel
 * @typedef {import("./api-types.d.ts").EnrollmentsResponseWire} EnrollmentsResponseWire
 * @typedef {import("./api-types.d.ts").ManagedGuildRole} ManagedGuildRole
 * @typedef {import("./api-types.d.ts").ManagedServerStatus} ManagedServerStatus
 * @typedef {import("./api-types.d.ts").ManagedServerWire} ManagedServerWire
 * @typedef {import("./api-types.d.ts").MeGuildAccess} MeGuildAccess
 * @typedef {import("./api-types.d.ts").ServerEnrollmentRequestWire} ServerEnrollmentRequestWire
 * @typedef {Pick<ManagedServerWire, "id" | "name" | "status" | "can_request"> & Partial<Pick<ManagedServerWire, "icon" | "role" | "member_count" | "removal">>} ManagedServerRowInput
 * @typedef {Partial<Omit<EnrollmentsResponseWire, "managed_servers">> & { readonly managed_servers?: readonly ManagedServerRowInput[] }} EnrollmentsProfileInput
 * @typedef {"actionable" | "name" | "status" | "members"} ManagedServerSort
 * @typedef {{
 *   guild: ManagedServerRowInput,
 *   searchName: string,
 *   request: ServerEnrollmentRequestWire | undefined,
 *   approved: boolean,
 *   status: ManagedServerStatus,
 *   detail: string | undefined,
 *   role: string | null,
 *   memberCount: number | null,
 *   canRequest: boolean,
 *   canInstall: boolean,
 *   canFinish: boolean,
 *   canRemove: boolean,
 * }} RankedManagedServerEntry
 * @typedef {{ access: string | null, caseRemoval: string | null }} RoleRevisions
 */

/** @type {Record<MeGuildAccess, number>} */
export const GUILD_ACCESS_RANK = {
  none: 0,
  dashboard: 1,
  moderator: 2,
  settings: 3,
  manage: 4,
};

/** @type {readonly (readonly [AccessLevel, string])[]} */
export const ACCESS_LEVELS = [
  ["dashboard", "Dashboard"],
  ["moderator", "Dashboard and deletion requests"],
  ["settings", "Dashboard, deletion requests and settings"],
];

/** @type {Record<ManagedServerStatus, import("./case-format.js").CaseActionStyle>} */
export const MANAGED_SERVER_STATUS = {
  set_up: { label: "Set up", badge: "badge-success", icon: "check-circle" },
  pending: { label: "Enrollment pending", badge: "badge-warning", icon: "clock" },
  bot_not_invited: { label: "Bot not invited", badge: "badge-info", icon: "bot" },
  not_enrolled: { label: "Not enrolled", badge: "", icon: "server" },
};

/** @type {Record<ManagedGuildRole, string>} */
export const MANAGED_SERVER_ROLES = {
  owner: "Owner",
  administrator: "Administrator",
  manage_server: "Manage Server",
};

/** @type {Record<ManagedServerStatus, number>} */
export const MANAGED_SERVER_STATUS_RANK = {
  set_up: 0,
  pending: 1,
  not_enrolled: 2,
  bot_not_invited: 3,
};

/**
 * @param {Pick<RankedManagedServerEntry, "status" | "memberCount" | "canInstall" | "canFinish" | "canRequest" | "canRemove">} entry
 * @param {ManagedServerSort | string} sort
 */
export function managedServerRank(entry, sort) {
  if (sort === "name") return 0;
  if (sort === "status") {
    return Object.hasOwn(MANAGED_SERVER_STATUS_RANK, entry.status)
      ? MANAGED_SERVER_STATUS_RANK[entry.status]
      : 99;
  }
  if (sort === "members") return -(entry.memberCount ?? -1);
  if (entry.canInstall || entry.canFinish) return 0;
  if (entry.canRequest) return entry.status === "not_enrolled" ? 1 : 2;
  if (entry.canRemove) return 3;
  if (entry.status === "pending") return 4;
  if (entry.status === "not_enrolled") return 5;
  if (entry.status === "bot_not_invited") return 6;
  return 7;
}

/** @param {string | null | undefined} role */
export function managedServerRoleLabel(role) {
  return role && Object.hasOwn(MANAGED_SERVER_ROLES, role)
    ? MANAGED_SERVER_ROLES[/** @type {ManagedGuildRole} */ (role)]
    : null;
}

/** @param {unknown} count */
export function managedServerMemberCount(count) {
  return typeof count === "number" && Number.isFinite(count) && count >= 0 ? count : null;
}

/**
 * @param {readonly RankedManagedServerEntry[]} entries
 * @param {ManagedServerSort | string} sort
 */
export function sortManagedServerEntries(entries, sort) {
  const ranked = [...entries];
  if (ranked.length < 2) return ranked;
  const compare = new Intl.Collator(undefined, { sensitivity: "base" }).compare;
  ranked.sort(
    (a, b) =>
      managedServerRank(a, sort) - managedServerRank(b, sort) ||
      compare(String(a.guild.name || ""), String(b.guild.name || "")) ||
      String(a.guild.id || "").localeCompare(String(b.guild.id || "")),
  );
  return ranked;
}

/**
 * @param {EnrollmentsProfileInput | null | undefined} profile
 * @param {readonly ServerEnrollmentRequestWire[]} requests
 * @returns {readonly ManagedServerRowInput[]}
 */
export function managedServerRows(profile, requests) {
  if (Array.isArray(profile?.managed_servers)) return profile.managed_servers;
  // An older API returns eligible candidates and the user's own requests
  // separately. Keep those actions available during an independent UI update.
  /** @type {Map<string, ManagedServerRowInput>} */
  const rows = new Map(
    (profile?.guilds || []).map((guild) => [
      guild.id,
      { ...guild, status: /** @type {ManagedServerStatus} */ ("not_enrolled"), can_request: true },
    ]),
  );
  for (const request of requests) {
    const guild = rows.get(request.guild_id);
    /** @type {ManagedServerStatus} */
    const status =
      request.status === "active"
        ? "set_up"
        : request.status === "pending" || request.status === "approved"
          ? "pending"
          : "not_enrolled";
    rows.set(request.guild_id, {
      id: request.guild_id,
      name: guild?.name || request.guild_name,
      status,
      can_request: status === "not_enrolled" && guild?.can_request === true,
    });
  }
  return [...rows.values()];
}

/**
 * @param {EnrollmentsProfileInput | null | undefined} profile
 * @param {boolean} hasError
 * @param {ManagedServerSort | string} sort
 */
export function rankedManagedServerPage(profile, hasError, sort) {
  const requests = profile?.requests || [];
  const reserved = requests.some((request) => request.status !== "ended" && request.status !== "denied");
  const maySubmit = Boolean(profile?.grant) || (!reserved && !profile?.unavailable_reservations);
  const guilds = managedServerRows(profile, requests);
  const requestsByGuild = new Map(requests.map((request) => [request.guild_id, request]));
  const entries = guilds.map((guild) => {
    const request = requestsByGuild.get(guild.id);
    const approved = guild.status === "pending" && request?.status === "approved";
    /** @type {ManagedServerStatus} */
    const status = approved
      ? request.needs_install
        ? "bot_not_invited"
        : "not_enrolled"
      : guild.status;
    /** @type {Record<string, string>} */
    const details = {
      pending: request?.needs_admin_approval ? "Awaiting server admin approval" : "Awaiting approval",
      approved: "Enrollment approved",
      ended: "Membership changed. Request approval again.",
      denied: "Enrollment denied",
    };
    const detail =
      request?.status && Object.hasOwn(details, request.status) ? details[request.status] : undefined;
    const canRequest = !hasError && maySubmit && Boolean(guild.can_request);
    const canInstall = !hasError && approved && Boolean(request.needs_install);
    const canFinish = !hasError && approved && !request.needs_install;
    const canRemove = !hasError && Boolean(guild.removal);
    return {
      guild,
      searchName: String(guild.name || "").toLowerCase(),
      request,
      approved,
      status,
      detail,
      role: managedServerRoleLabel(guild.role),
      memberCount: managedServerMemberCount(guild.member_count),
      canRequest,
      canInstall,
      canFinish,
      canRemove,
    };
  });
  const hasMemberCounts = entries.some((entry) => entry.memberCount !== null);
  const effectiveSort = sort === "members" && !hasMemberCounts ? "actionable" : sort;
  return { entries: sortManagedServerEntries(entries, effectiveSort), hasMemberCounts, effectiveSort };
}

/**
 * @param {RoleRevisions} revisions
 * @param {"access" | "caseRemoval"} card
 * @param {string | null | undefined} previous
 * @param {string} next
 */
export function advanceRoleRevision(revisions, card, previous, next) {
  const sibling = card === "access" ? "caseRemoval" : "access";
  // A fresh save can carry forward a sibling baseline from the same snapshot.
  // A recovered receipt only establishes the baseline read for its own card.
  if (previous && revisions[sibling] === previous) revisions[sibling] = next;
  revisions[card] = next;
}
