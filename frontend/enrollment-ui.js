/**
 * Bot directory, system admin, system log channel, server admin, and server
 * enrollment UI tabs.
 */
import React, { useEffect, useRef, useState } from "react";
import { flushSync } from "react-dom";
import { Button, NativeSelect, Table, TextInput } from "../tools/webui/mantine.js";
import { apiErrorCode, apiErrorStatus, botActionPhase } from "./api-client.js";
import { banPerson, banPersonText } from "./case-format.js";
import { MANAGED_SERVER_STATUS, rankedManagedServerPage } from "./enrollment-model.js";
import { Icon } from "./icons.js";
import { ListStateRow, ListStateText } from "./list-controls.js";
import { noAutofill } from "./no-autofill.js";
import { setSessionItemWithReadCacheFallback } from "./read-cache.js";
import {
  DataTable,
  EntryBadge,
  LastUpdated,
  ListCard,
  NoPersonCell,
  NotesCard,
  SentinelCard,
  ServerIcon,
  TimeCell,
  emptyPanel,
  field,
  ownerAccessRequired,
  pageHeader,
  renderPagedTable,
} from "./ui-primitives.js";
import { actionReconcileDelays } from "./workspace-model.js";

const h = React.createElement;
const ENROLLMENT_ACTIONS = { request: "Request enrollment", install: "Invite bot", finish: "Finish enrollment" };

/** @typedef {import("./case-format.js").CaseActionStyle} CaseActionStyle */

/** @type {Record<"active" | "unnamed" | "departed" | "removing", CaseActionStyle>} */
const DIRECTORY_STATES = {
  active: { label: "Active", badge: "badge-success", icon: "check-circle" },
  unnamed: { label: "Active (details pending)", badge: "badge-success", icon: "clock" },
  departed: { label: "Departed", badge: "", icon: "log-out" },
  removing: { label: "Removing…", badge: "badge-warning", icon: "clock" },
};

/** @type {Partial<Record<string, CaseActionStyle>>} */
const ASSIGNMENT_STATES = {
  pending: { label: "Pending approval", badge: "badge-warning", icon: "clock" },
  ready: { label: "Approved, ready to install", badge: "badge-info", icon: "bot" },
  approved: { label: "Approved, awaiting completion", badge: "badge-info", icon: "user-check" },
  active: { label: "Active", badge: "badge-success", icon: "check-circle" },
  ended: { label: "Membership ended", badge: "", icon: "log-out" },
};

/** @type {Record<"approved" | "waiting" | "inactive", CaseActionStyle>} */
const DESTINATION_STATES = {
  approved: { label: "Approved", badge: "badge-success", icon: "check-circle" },
  waiting: { label: "Needs approval", badge: "badge-warning", icon: "clock" },
  inactive: { label: "Inactive server", badge: "", icon: "x-circle" },
};

/**
 * @typedef {import("./api-types.d.ts").BotActionRecord} BotActionRecord
 * @typedef {import("./api-types.d.ts").ChangedResponseWire} ChangedResponseWire
 * @typedef {Readonly<Record<string, import("./api-types.d.ts").DirectoryNameEntryWire>>} AccountNames
 * @typedef {import("./api-types.d.ts").DirectoryOverviewResponseWire} DirectoryOverviewResponseWire
 * @typedef {import("./api-types.d.ts").EnrollmentsResponseWire} EnrollmentsResponseWire
 * @typedef {import("./api-types.d.ts").InstallUrlResponseWire} InstallUrlResponseWire
 * @typedef {import("./api-types.d.ts").ManagedServerAdminWire} ManagedServerAdminWire
 * @typedef {import("./api-types.d.ts").MeResponseWire} MeResponseWire
 * @typedef {import("./api-types.d.ts").OwnerServerRowWire} OwnerServerRowWire
 * @typedef {import("./api-types.d.ts").ServerAdminsListResponseWire} ServerAdminsListResponseWire
 * @typedef {import("./api-types.d.ts").ServerEnrollmentReviewQueueWire} ServerEnrollmentReviewQueueWire
 * @typedef {import("./api-types.d.ts").SystemAdminGrantWire} SystemAdminGrantWire
 * @typedef {import("./api-types.d.ts").SystemAdminsListResponseWire} SystemAdminsListResponseWire
 * @typedef {import("./api-types.d.ts").SystemLogDestinationRowWire} SystemLogDestinationRowWire
 * @typedef {import("./api-types.d.ts").SystemLogDestinationsResponseWire} SystemLogDestinationsResponseWire
 * @typedef {import("./enrollment-model.js").ManagedServerRowInput} ManagedServerRowInput
 * @typedef {import("./enrollment-model.js").RankedManagedServerEntry} RankedManagedServerEntry
 */

/**
 * @typedef {{
 *   id?: string,
 *   type?: "button" | "submit" | "reset",
 *   variant?: string,
 *   color?: string,
 *   size?: string,
 *   disabled?: boolean,
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 *   children?: React.ReactNode,
 * }} EnrollmentActionButtonProps
 */

/**
 * @typedef {{
 *   action: keyof typeof import("./icons.js").ACTION_ICONS,
 *   label: string,
 *   type?: "button" | "submit" | "reset",
 *   disabled?: boolean,
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 * }} EnrollmentIconButtonProps
 */

/**
 * @typedef {{
 *   size?: string,
 *   type?: string,
 *   inputMode?: React.HTMLAttributes<HTMLInputElement>["inputMode"],
 *   placeholder?: string,
 *   min?: number,
 *   max?: number,
 *   step?: number,
 *   required?: boolean,
 *   "aria-label"?: string,
 *   value?: string,
 *   onChange?: (event: React.ChangeEvent<HTMLInputElement>) => void,
 * }} EnrollmentFieldInputProps
 */

/**
 * @typedef {{
 *   value?: string,
 *   onChange?: (event: React.ChangeEvent<HTMLSelectElement>) => void,
 *   children?: React.ReactNode,
 * }} EnrollmentFieldSelectProps
 */

/**
 * @template T
 * @typedef {{
 *   loading: boolean,
 *   data: T | null,
 *   error: (Error & { status?: number }) | null,
 *   revalidating?: boolean,
 *   updatedAt?: number | null,
 *   refreshError?: { message?: string } | null,
 *   refresh: () => void,
 * }} ApiReadResult
 */

/**
 * @typedef {{
 *   ActionButton: React.ComponentType<EnrollmentActionButtonProps>,
 *   BanPersonCell: React.ComponentType<{ person: ReturnType<typeof banPerson>, label: string }>,
 *   FieldInput: React.ComponentType<EnrollmentFieldInputProps>,
 *   FieldSelect: React.ComponentType<EnrollmentFieldSelectProps>,
 *   IconButton: React.ComponentType<EnrollmentIconButtonProps>,
 *   IdChip: React.ComponentType<{ id: string, label: string }>,
 *   api: <T = unknown>(path: string, method?: string, body?: unknown) => Promise<T>,
 *   apiRequest: <T = unknown>(path: string, method?: string, body?: unknown, signal?: AbortSignal, headers?: Record<string, string>) => Promise<T>,
 *   confirmAction: (message: string, options?: { title?: string, confirmLabel?: string, destructive?: boolean }) => Promise<boolean>,
 *   getGuildId: () => string,
 *   getMe: () => MeResponseWire | null,
 *   handleAuthLoss: (error: unknown) => boolean,
 *   handleEvent: (handler: (event: unknown) => unknown, event: unknown) => Promise<void>,
 *   init: () => Promise<void>,
 *   isBotOwner: () => boolean,
 *   isPreview: () => boolean,
 *   isSystemAdmin: () => boolean,
 *   navigate: (tab: string, destination?: URLSearchParams | null) => unknown,
 *   reportApiError: (error: unknown) => void,
 *   toast: (message: string, kind?: "info" | "success" | "error") => void,
 *   useApiRead: <T = unknown>(path: string | null) => ApiReadResult<T>,
 *   useCachedApiRead: <T = unknown>(path: string | null, name: string, options?: { cache?: boolean }) => ApiReadResult<T>,
 *   workspaceKey: () => string,
 * }} EnrollmentDeps
 */

/** @typedef {Record<string, BotActionRecord>} RemovalReceiptMap */

/**
 * @param {OwnerServerRowWire} server
 * @param {boolean} removing
 * @returns {keyof typeof DIRECTORY_STATES}
 */
function directoryState(server, removing) {
  if (removing) return "removing";
  if (!server.active) return "departed";
  return server.name ? "active" : "unnamed";
}

/**
 * A server as one line of text, for a select.
 *
 * @param {string} id
 * @param {string | null} name
 */
const serverLabel = (id, name) => (name ? `${name} (${id})` : id);

/**
 * @param {string} value
 * @returns {number | null}
 */
function parseEnrollmentLimit(value) {
  if (!/^\d+$/.test(value)) return null;
  const limit = Number(value);
  return limit <= 4294967295 ? limit : null;
}

/**
 * Bind bot directory, system admin, system log channel, server admin, and
 * server enrollment tabs to the workspace runtime helpers.
 *
 * @param {EnrollmentDeps} deps
 */
export function createEnrollmentTabs(deps) {
  const {
    ActionButton,
    BanPersonCell,
    FieldInput,
    FieldSelect,
    IconButton,
    IdChip,
    api,
    apiRequest,
    confirmAction,
    getGuildId,
    getMe,
    handleAuthLoss,
    handleEvent,
    init,
    isBotOwner,
    isPreview,
    isSystemAdmin,
    navigate,
    reportApiError,
    toast,
    useApiRead,
    useCachedApiRead,
    workspaceKey,
  } = deps;

  /**
   * A server in the shape of the person cell: its icon, its name and a copyable ID.
   *
   * @param {{ id: string, name?: string | null, icon?: string | null, children?: React.ReactNode }} props
   */
  function ServerCell({ id, name = null, icon = null, children }) {
    return h("div", { className: "ban-person" },
      h(ServerIcon, { guild: { id, name, icon }, size: 24 }),
      h("div", { className: "ban-person-text" },
        h("strong", { className: "ban-person-name" }, name || "Unknown server"),
        h(IdChip, { id, label: "server" }),
        children,
      ),
    );
  }

  /**
   * The access reads name only the people jModGuard has a name saved for.
   *
   * @param {{ id: string, names: AccountNames | undefined }} props
   */
  function AccountCell({ id, names }) {
    const person = banPerson(id, null, null, names);
    return h(BanPersonCell, { person: { ...person, name: person.name || "Discord user" }, label: "user" });
  }

  /**
   * An account in a confirmation. The ID always shows: it is what the action uses.
   *
   * @param {string} id
   * @param {AccountNames | undefined} names
   */
  function accountText(id, names) {
    const person = banPerson(id, null, null, names);
    return person.name ? `${banPersonText(person)}, Discord user ${id}` : `Discord user ${id}`;
  }

  // A departure's request identity is saved before the first submission and kept
  // across lost responses, reloads and navigation. Resubmitting with that same
  // key recovers the original queued receipt instead of superseding it with a
  // second request. It is cleared only once the outcome is known or the server
  // refuses the identity for good. The reviewed membership (its enrollment token,
  // also sent with the request so the server refuses a rejoined server) scopes
  // it, so a rejoined server starts a fresh request.
  /** @param {OwnerServerRowWire} server */
  function ownerLeaveRequestKey(server) {
    return `${workspaceKey()}:owner-leave:${server.guild_id}:${server.enrollment_id}`;
  }

  /** @param {OwnerServerRowWire} server */
  function ownerLeaveRequestId(server) {
    const key = ownerLeaveRequestKey(server);
    try {
      let requestId = window.sessionStorage.getItem(key);
      if (typeof requestId !== "string" || !requestId) {
        requestId = `${Math.floor(Date.now() / 1000)}_${crypto.randomUUID()}`;
        setSessionItemWithReadCacheFallback(window.sessionStorage, key, requestId);
      }
      return requestId;
    } catch (_) {
      throw new Error("Browser session storage must be available to safely submit a server removal.");
    }
  }

  /** @param {OwnerServerRowWire} server */
  function clearOwnerLeaveRequest(server) {
    try {
      window.sessionStorage.removeItem(ownerLeaveRequestKey(server));
    } catch (_) {
      /* Storage may be unavailable; a stale key is refused by the server. */
    }
  }

  // A denied profile stays stale across directory retries and tab navigation.
  /** @type {WeakSet<MeResponseWire>} */
  const deniedDirectoryProfiles = new WeakSet();

  function TabOwnerServers() {
    const owner = isBotOwner();
    /** @type {ApiReadResult<DirectoryOverviewResponseWire>} */
    const result = useCachedApiRead("/api/owner-servers", "servers", { cache: owner });
    const accessDenied = !owner && result.error?.status === 403;
    useEffect(() => {
      const profile = getMe();
      if (!accessDenied || !profile || deniedDirectoryProfiles.has(profile)) return;
      deniedDirectoryProfiles.add(profile);
      void init();
    }, [accessDenied]);
    const [receipts, setReceipts] = useState(/** @type {RemovalReceiptMap} */ ({}));
    /** @type {React.MutableRefObject<Set<ReturnType<typeof setTimeout>>>} */
    const timers = useRef(new Set());
    const mounted = useRef(true);
    useEffect(() => () => {
      mounted.current = false;
      for (const timer of timers.current) clearTimeout(timer);
      timers.current.clear();
    }, []);
    if (!owner && !isSystemAdmin()) {
      return emptyPanel(
        "System admin access required",
        "This section is available to the configured bot owner and system admins.",
      );
    }
    /** @param {string} guildId */
    const clearReceipt = (guildId) => {
      setReceipts((current) => {
        const next = { ...current };
        delete next[guildId];
        return next;
      });
    };
    /**
     * @param {OwnerServerRowWire} server
     * @param {BotActionRecord} job
     * @param {number} attempt
     */
    const pollRemoval = (server, job, attempt) => {
      if (!mounted.current) return;
      setReceipts((current) => ({ ...current, [server.guild_id]: job }));
      if (botActionPhase(job) !== "active") {
        clearReceipt(server.guild_id);
        clearOwnerLeaveRequest(server);
        const label = server.name || `server ${server.guild_id}`;
        if (job.state === "succeeded") {
          toast(`The bot left ${label}. It can only return if someone adds it again.`, "success");
        } else {
          toast(`Removal ${job.state}: ${job.outcome || "verify the outcome in Discord."}`, "error");
        }
        result.refresh();
        return;
      }
      if (attempt >= actionReconcileDelays.length) {
        clearReceipt(server.guild_id);
        toast("The removal is still running. Refresh the directory to verify the outcome.", "info");
        return;
      }
      const timer = setTimeout(async () => {
        timers.current.delete(timer);
        try {
          /** @type {BotActionRecord} */
          const next = await api(
            `/api/owner-servers/${server.guild_id}/actions/${encodeURIComponent(job.id)}`,
            "POST",
          );
          pollRemoval(server, next, attempt + 1);
        } catch (error) {
          if (handleAuthLoss(error)) return;
          // Once the bot departs, the enrollment retirement hides the row from
          // enrollment-bound receipt reads; the refreshed directory tells the
          // truth.
          const status = apiErrorStatus(error);
          if (status === 404 || status === 409) {
            clearReceipt(server.guild_id);
            clearOwnerLeaveRequest(server);
            toast("The removal receipt is no longer listed. Refresh shows the current state.", "info");
            result.refresh();
            return;
          }
          // A lost response keeps the queued identity; retry the same receipt
          // instead of inventing an outcome.
          if (attempt + 1 < actionReconcileDelays.length) pollRemoval(server, job, attempt + 1);
          else {
            clearReceipt(server.guild_id);
            toast("Removal receipt unavailable. Refresh the directory to verify the outcome.", "error");
          }
        }
      }, actionReconcileDelays[attempt] || 30000);
      timers.current.add(timer);
    };
    /** @param {OwnerServerRowWire} server */
    const requestRemoval = async (server) => {
      if (!server.active) return;
      const label = server.name || `server ${server.guild_id}`;
      if (
        !(await confirmAction(
          `Remove the bot from ${label}? It will leave immediately and stop moderating that server. Someone must add it again for the bot to return.`,
          { title: "Remove bot from server", confirmLabel: "Remove bot", destructive: true },
        ))
      )
        return;
      if (!server.enrollment_id) {
        toast("This server's membership is not known. Refresh the directory and try again.", "error");
        return;
      }
      let requestId;
      try {
        requestId = ownerLeaveRequestId(server);
      } catch (error) {
        toast(error instanceof Error ? error.message : String(error), "error");
        return;
      }
      /** @type {BotActionRecord} */
      let job;
      try {
        job = await apiRequest(
          `/api/owner-servers/${server.guild_id}/leave`,
          "POST",
          { request_id: requestId },
          undefined,
          { "x-jmodguard-enrollment": server.enrollment_id },
        );
      } catch (error) {
        // An ambiguous failure (lost response, timeout, server error) keeps the
        // saved identity so the next attempt recovers the same request. A
        // definitive refusal can never succeed with that key, so it is released.
        const status = apiErrorStatus(error);
        const code = apiErrorCode(error);
        if (
          (status === 410 && code === "action_request_expired") ||
          (status === 400 && code === "action_request_invalid") ||
          status === 409
        )
          clearOwnerLeaveRequest(server);
        reportApiError(error);
        return;
      }
      if (botActionPhase(job) === "invalid") {
        toast("Removal acknowledgment was invalid. Refresh the directory to verify the outcome.", "error");
        return;
      }
      pollRemoval(server, job, 0);
    };
    const servers = result.data?.servers || [];
    const me = getMe();
    const canInstall = owner || (!accessDenied && Boolean(me) && !deniedDirectoryProfiles.has(/** @type {MeResponseWire} */ (me)));
    const installUrl = canInstall ? me?.install_url ?? null : null;
    return h(
      "div",
      null,
      pageHeader(
        "Bot servers",
        "Every server the bot is in or has left, who added it and when.",
        installUrl &&
          h(Button, {
            component: "a",
            variant: "filled",
            size: "sm",
            href: installUrl,
            target: "_blank",
            rel: "noreferrer noopener",
            "aria-label": "Add server (opens Discord in a new tab)",
          }, "Add server"),
        owner && h(ActionButton, { variant: "default", size: "sm", onClick: () => navigate("server-admins") }, "Manage server access"),
        h(ActionButton, { variant: "default", size: "sm", onClick: () => result.refresh() }, "Refresh"),
      ),
      h(
        SentinelCard,
        { component: "section", className: "sf-data-card" },
        h(
          "div",
          { className: "sf-card-body" },
          result.data && h("div", { className: "row list-pagination" },
            h("span", { className: "muted", role: "status" }, `${servers.length.toLocaleString()} ${servers.length === 1 ? "server" : "servers"}`),
            h(LastUpdated, { result }),
          ),
          // Every row stays in the page, so the browser's Find covers the whole directory.
          h(DataTable, {
            className: "record-table server-table",
            headings: ["Server", "Added by", "Members", "Added", "Status", ...(owner ? ["Actions"] : [])],
          }, servers.length
            ? servers.map((server) => h(
                Table.Tr,
                { key: server.guild_id },
                h(Table.Td, null, h(ServerCell, { id: server.guild_id, name: server.name, icon: server.icon_hash })),
                h(Table.Td, null, server.added_by
                  ? h(BanPersonCell, { person: banPerson(server.added_by, null, server.added_by_name, null), label: "user" })
                  : h(NoPersonCell, { text: "Unknown" })),
                h(Table.Td, null, server.member_count == null ? h("span", { className: "muted" }, "Unknown") : Number(server.member_count).toLocaleString()),
                h(TimeCell, { ms: server.joined_at_ns ? Number(server.joined_at_ns) / 1e6 : null }),
                h(Table.Td, null, h(EntryBadge, { table: DIRECTORY_STATES, value: directoryState(server, Boolean(receipts[server.guild_id])) })),
                owner && h(Table.Td, null, server.active && h(IconButton, {
                  action: "leave",
                  label: "Remove",
                  disabled: Boolean(receipts[server.guild_id]),
                  onClick: () => requestRemoval(server),
                })),
              ))
            : h(ListStateRow, {
                result, colSpan: owner ? 6 : 5, what: "the directory", empty: "No servers yet. The bot appears here when someone adds it to a server.",
              }),
          ),
        ),
      ),
      installUrl && h(NotesCard, { notes: ["After adding a server in Discord, refresh this list to see it."] }),
    );
  }

  /**
   * @param {{
   *   endpoint: string,
   *   grantedMessage: string,
   *   existingMessage: string,
   *   onGrant?: () => void,
   * }} props
   */
  function AccessGrantForm({ endpoint, grantedMessage, existingMessage, onGrant }) {
    const [userId, setUserId] = useState("");
    return h(
      "div", { className: "row form-actions", "data-no-draft": true },
      field("Discord user ID", h(FieldInput, {
        inputMode: "numeric",
        placeholder: "123456789012345678",
        value: userId,
        onChange: (event) => setUserId(event.target.value),
      })),
      h(ActionButton, {
        variant: "filled",
        disabled: !/^[1-9]\d{0,18}$/.test(userId.trim()),
        onClick: async () => {
          /** @type {ChangedResponseWire} */
          const result = await api(endpoint, "POST", { user_id: userId.trim() });
          setUserId("");
          onGrant?.();
          toast(result.changed ? grantedMessage : existingMessage, "success");
        },
      }, "Grant access"),
    );
  }

  /** @param {{ onGrant?: () => void }} props */
  function ServerAdminGrantForm({ onGrant }) {
    return h(AccessGrantForm, {
      endpoint: "/api/server-admins/grant",
      grantedMessage: "Server admin access granted.",
      existingMessage: "That server admin already has access.",
      onGrant,
    });
  }

  /**
   * @param {{
   *   requestId: string,
   *   path: string,
   *   blocked?: boolean,
   *   refresh: () => void,
   *   label: string,
   * }} props
   */
  function EnrollmentReviewButtons({ requestId, path, blocked, refresh, label }) {
    /** @param {"approve" | "deny"} decision */
    const review = async (decision) => {
      await api(path + "/" + decision, "POST", { request_id: requestId });
      refresh();
      toast(decision === "approve" ? label + " approved." : label + " denied.", "success");
    };
    return h("div", { className: "sf-list-actions" },
      h(ActionButton, {
        variant: "filled", size: "sm", disabled: blocked, onClick: () => review("approve"),
      }, "Approve"),
      h(ActionButton, { variant: "default", size: "sm", onClick: () => review("deny") }, "Deny"),
    );
  }

  /**
   * @param {{
   *   result: ApiReadResult<ServerEnrollmentReviewQueueWire>,
   *   onReview?: () => void,
   * }} props
   */
  function ServerAdminApplications({ result, onReview }) {
    const applications = result.error ? [] : result.data?.admin_requests || [];
    if (!applications.length) return null;
    return h(ListCard, { title: "Server admin requests" },
      h("ul", { className: "sf-list" }, applications.map((application) =>
        h("li", { key: application.request_id, className: "sf-list-row" },
          h("div", { className: "sf-list-main" }, h(AccountCell, { id: application.user_id, names: result.data?.names })),
          h(EnrollmentReviewButtons, {
            requestId: application.request_id,
            path: `/api/server-admin-requests/${application.user_id}`,
            refresh: () => { result.refresh(); onReview?.(); },
            label: "Server admin request",
          }),
        ),
      )),
    );
  }

  /**
   * @param {{
   *   result: ApiReadResult<ServerEnrollmentReviewQueueWire>,
   *   onApprove?: () => void,
   * }} props
   */
  function ServerEnrollmentApprovals({ result, onApprove }) {
    const requests = result.error ? [] : result.data?.requests || [];
    return h(ListCard, { title: "Enrollment requests" }, requests.length
      ? h("ul", { className: "sf-list" }, requests.map((request) =>
          h("li", { key: request.request_id, className: "sf-list-row" },
            h("div", { className: "sf-list-main" },
              h(ServerCell, { id: request.guild_id, name: request.guild_name },
                request.needs_admin_approval && h("span", { className: "muted" }, "Approve the server admin request first."))),
            h("div", { className: "sf-list-main" }, h(AccountCell, { id: request.user_id, names: result.data?.names })),
            h(EnrollmentReviewButtons, {
              requestId: request.request_id,
              path: `/api/server-enrollments/${request.guild_id}`,
              blocked: request.needs_admin_approval,
              refresh: () => { result.refresh(); onApprove?.(); },
              label: "Server enrollment",
            }),
          ),
        ))
      : h(ListStateText, { result, what: "enrollment requests", empty: "No requests awaiting approval." }));
  }

  function TabSystemAdmins() {
    /** @type {ApiReadResult<SystemAdminsListResponseWire>} */
    const grants = useCachedApiRead("/api/system-admins", "admins", { cache: false });
    const admins = grants.error ? [] : grants.data?.admins || [];
    /** @param {SystemAdminGrantWire} admin */
    const revoke = async (admin) => {
      if (
        !(await confirmAction(`Revoke system admin access for ${accountText(admin.user_id, grants.data?.names)}?`, {
          title: "Revoke system admin",
          confirmLabel: "Revoke access",
          destructive: true,
        }))
      )
        return;
      /** @type {ChangedResponseWire} */
      const result = await api(`/api/system-admins/${admin.user_id}`, "DELETE", { grant_id: admin.grant_id });
      grants.refresh();
      if (result.changed) toast("System admin access revoked.", "success");
      else toast("That grant changed. Review the refreshed list.");
    };
    return h("div", null,
      pageHeader("System admins", "Delegate server admin grants and enrollment approvals.",
        h(ActionButton, { variant: "default", size: "sm", onClick: grants.refresh }, "Refresh")),
      h(ListCard, { title: "Grant system admin access" },
        h(AccessGrantForm, {
          endpoint: "/api/system-admins/grant",
          grantedMessage: "System admin access granted.",
          existingMessage: "That system admin already has access.",
          onGrant: grants.refresh,
        }),
      ),
      h(ListCard, { title: "Current system admins" }, admins.length
        ? h("ul", { className: "sf-list" }, admins.map((admin) =>
            h("li", { key: admin.grant_id, className: "sf-list-row" },
              h("div", { className: "sf-list-main" }, h(AccountCell, { id: admin.user_id, names: grants.data?.names })),
              h("div", { className: "sf-list-actions" },
                h(ActionButton, { size: "sm", variant: "outline", color: "red", onClick: () => revoke(admin) }, "Revoke access")),
            ),
          ))
        : h(ListStateText, { result: grants, what: "system admins", empty: "No system admins." })),
    );
  }

  /**
   * @param {{
   *   row: SystemLogDestinationRowWire & { enrollment: NonNullable<SystemLogDestinationRowWire["enrollment"]> },
   *   refresh: () => void,
   * }} props
   */
  function SystemLogDestinationEditor({ row, refresh }) {
    const [channelId, setChannelId] = useState(row.channel_id || "");
    const channel = channelId.trim();
    /** @param {string | null} destination */
    const save = async (destination) => {
      try {
        await api(`/api/system-log-channels/${row.guild_id}`, "PUT", {
          enrollment_id: row.enrollment.id,
          channel_id: destination,
        });
      } catch (error) {
        const status = apiErrorStatus(error);
        if (status === 403 || status === 409) refresh();
        throw error;
      }
      refresh();
      toast(destination ? "System log channel approved." : "System log destination removed.", "success");
    };
    return h(React.Fragment, null,
      field("Discord channel ID", h(FieldInput, {
        inputMode: "numeric",
        placeholder: "123456789012345678",
        value: channelId,
        onChange: (event) => setChannelId(event.target.value),
      })),
      h(ActionButton, {
        variant: "filled",
        disabled: !/^[1-9][0-9]{0,18}$/.test(channel) || (row.approved && row.channel_id === channel),
        onClick: () => save(channel),
      }, "Approve channel"),
      row.channel_id && h(ActionButton, { variant: "outline", color: "red", onClick: () => save(null) },
        "Remove destination"),
    );
  }

  function TabSystemLogChannels() {
    /** @type {ApiReadResult<SystemLogDestinationsResponseWire>} */
    const result = useCachedApiRead("/api/system-log-channels", "destinations", { cache: false });
    const [guildId, setGuildId] = useState("");
    const destinations = result.data?.destinations || [];
    const enrolled = destinations.filter((row) => Boolean(row.enrollment));
    const selected = enrolled.find((row) => row.guild_id === guildId);
    const configured = destinations.filter((row) => Boolean(row.channel_id));
    return h("div", null,
      pageHeader("System log channels", "Approve where each server gets the bot's own system logs.",
        h(ActionButton, { variant: "default", size: "sm", onClick: result.refresh }, "Refresh")),
      result.data && h(ListCard, { title: "Configure destination" },
        enrolled.length ? h("div", { className: "row form-actions server-picker", "data-no-draft": true },
          field("Server", h(FieldSelect, {
            value: selected?.guild_id || "",
            onChange: (event) => setGuildId(event.target.value),
          },
            h("option", { value: "" }, "Choose a server"),
            enrolled.map((row) => h("option", { key: row.guild_id, value: row.guild_id }, serverLabel(row.guild_id, row.guild_name))),
          )),
          selected && selected.enrollment && h(SystemLogDestinationEditor, {
            key: JSON.stringify([selected.enrollment.id, selected.channel_id, selected.approved]),
            row: { ...selected, enrollment: selected.enrollment },
            refresh: result.refresh,
          }),
        ) : h("p", { className: "muted" }, "The bot has no active servers."),
      ),
      h(ListCard, { title: "Saved destinations" },
        h(DataTable, { className: "record-table", headings: ["Server", "Channel", "Status"] },
          configured.length
            ? configured.map((row) => h(Table.Tr, { key: row.guild_id },
                h(Table.Td, null, h(ServerCell, { id: row.guild_id, name: row.guild_name })),
                h(Table.Td, null, h(IdChip, { id: String(row.channel_id), label: "channel" })),
                h(Table.Td, null, h(EntryBadge, {
                  table: DESTINATION_STATES, value: row.approved ? "approved" : row.enrollment ? "waiting" : "inactive",
                })),
              ))
            : h(ListStateRow, { result, colSpan: 3, what: "system log destinations", empty: "No saved destinations." }),
        ),
      ),
      h(NotesCard, {
        notes: [
          "Use a text or announcement channel where the bot can view the channel, send messages and embed links.",
          "Old per-server mappings need approval before delivery resumes. Old global mappings cannot receive system logs.",
        ],
      }),
    );
  }

  function TabServerApprovals() {
    /** @type {ApiReadResult<ServerEnrollmentReviewQueueWire>} */
    const pending = useCachedApiRead("/api/server-enrollments/pending", "requests", { cache: false });
    return h("div", null,
      pageHeader("Server approvals", "Grant server admin access and review new enrollments.",
        h(ActionButton, { variant: "default", size: "sm", onClick: pending.refresh }, "Refresh")),
      h(ListCard, { title: "Grant server admin access" }, h(ServerAdminGrantForm, { onGrant: pending.refresh })),
      h(ServerAdminApplications, { result: pending }),
      h(ServerEnrollmentApprovals, { result: pending }),
    );
  }

  function canRequestServerEnrollment() {
    const me = getMe();
    return !isPreview() &&
      (me?.can_request_server_enrollment === true || me?.can_enroll_server === true);
  }

  /**
   * @typedef {{
   *   entry: RankedManagedServerEntry,
   *   refresh: () => Promise<void>,
   *   requestEnrollment: (id: string) => Promise<void>,
   *   removeEnrollment: (guild: ManagedServerRowInput) => Promise<void>,
   * }} ManagedServerCardProps
   */

  const ManagedServerCard = React.memo(/** @param {ManagedServerCardProps} props */ function ManagedServerCard({ entry, refresh, requestEnrollment, removeEnrollment }) {
    const { guild, request, approved, status, detail, role, memberCount, canRequest, canInstall, canFinish, canRemove } = entry;
    /** @type {Array<{ key: string, node: React.ReactElement }>} */
    const metaItems = [];
    if (role) {
      metaItems.push({ key: "role", node: h("span", { key: "role", className: "sf-enrollment-meta-item" }, role) });
    }
    if (memberCount !== null) {
      metaItems.push({
        key: "members",
        node: h("span", { key: "members", className: "sf-enrollment-meta-item" },
          `${memberCount.toLocaleString()} ${memberCount === 1 ? "member" : "members"}`),
      });
    }
    if (detail) {
      metaItems.push({
        key: "detail",
        node: h("span", {
          key: "detail",
          className: `sf-enrollment-meta-item sf-enrollment-detail${request?.status === "denied" ? " err" : ""}`,
        }, detail),
      });
    }
    /** @type {React.ReactElement[]} */
    const actions = [];
    if (canRequest) {
      actions.push(h(ActionButton, {
        key: "request", id: `enrollment-request-${guild.id}`, variant: "filled", size: "sm", onClick: () => requestEnrollment(guild.id),
      }, ENROLLMENT_ACTIONS.request));
    }
    if (canInstall && request) {
      actions.push(h(ActionButton, {
        key: "install",
        id: `enrollment-install-${guild.id}`,
        variant: "filled",
        size: "sm",
        onClick: async () => {
          /** @type {InstallUrlResponseWire} */
          const { install_url } = await api(`/api/server-enrollments/${guild.id}/install`, "POST", { request_id: request.request_id });
          window.location.assign(install_url);
        },
      }, ENROLLMENT_ACTIONS.install));
    }
    if (canFinish && request) {
      actions.push(h(ActionButton, {
        key: "finish",
        id: `enrollment-finish-${guild.id}`,
        variant: "filled",
        size: "sm",
        onClick: async () => {
          await api(`/api/server-enrollments/${guild.id}/finish`, "POST", { request_id: request.request_id });
          await refresh();
          toast("Server enrolled.", "success");
        },
      }, ENROLLMENT_ACTIONS.finish));
    }
    if (canRemove) {
      actions.push(h(ActionButton, {
        key: "remove", variant: "outline", color: "red", size: "sm", onClick: () => removeEnrollment(guild),
      }, "Remove from system"));
    }
    return h(
      "li",
      { className: "sf-list-row sf-enrollment-row", id: `enrollment-${guild.id}`, tabIndex: -1 },
      h(
        "div",
        { className: "sf-enrollment-identity" },
        h(ServerIcon, { guild, size: 40 }),
        h(
          "div",
          { className: "sf-list-main sf-enrollment-main" },
          h(
            "div",
            { className: "sf-enrollment-head" },
            h("strong", { className: "sf-enrollment-name" }, guild.name),
            h(EntryBadge, {
              table: approved ? { [status]: { ...MANAGED_SERVER_STATUS[status], badge: "badge-info" } } : MANAGED_SERVER_STATUS,
              value: status,
            }),
          ),
          h("div", { className: "sf-enrollment-meta" }, h(IdChip, { id: guild.id, label: "server" }), ...metaItems.map((item, index) =>
            h(React.Fragment, { key: item.key },
              index > 0 && h("span", { className: "sf-enrollment-sep", "aria-hidden": "true" }, " · "),
              item.node,
            ),
          )),
        ),
      ),
      actions.length > 0 && h("div", { className: "sf-list-actions sf-enrollment-actions" }, ...actions),
    );
  });

  /**
   * @param {{
   *   result: ApiReadResult<EnrollmentsResponseWire>,
   *   refresh: () => Promise<void>,
   *   requestEnrollment: (id: string) => Promise<void>,
   *   removeEnrollment: (guild: ManagedServerRowInput) => Promise<void>,
   * }} props
   */
  function ManagedServerPage({ result, refresh, requestEnrollment, removeEnrollment }) {
    const [query, setQuery] = useState("");
    const [sort, setSort] = useState("actionable");
    /** @type {React.MutableRefObject<HTMLInputElement | null>} */
    const searchInputRef = useRef(null);
    const grant = result.data?.grant;
    const application = result.data?.admin_request;
    const hiddenReservations = result.data?.unavailable_reservations || 0;
    const { entries, hasMemberCounts, effectiveSort } = React.useMemo(
      () => rankedManagedServerPage(result.data, Boolean(result.error), sort),
      [result.data, result.error, sort, navigator.language],
    );
    const needle = query.trim().toLowerCase();
    const visible = needle
      ? entries.filter((entry) => entry.searchName.includes(needle))
      : entries;
    // This page also opens directly from the rail for servers without a workspace.
    // The profile alone cannot distinguish awaiting approval from an approved request.
    const selected = !result.loading && !result.error && !result.refreshError
      ? entries.find(entry => entry.guild.id === getGuildId() && entry.status !== "set_up")
      : null;
    const nextAction = selected?.canInstall ? "install" : selected?.canFinish ? "finish" : selected?.canRequest ? "request" : null;

    /**
     * @typedef {{
     *   key: string,
     *   tone: string,
     *   icon: keyof typeof import("./icons.js").ICON_PATHS,
     *   intent: import("./icons.js").IconIntent,
     *   text: string,
     * }} EnrollmentNotice
     */
    /** @type {EnrollmentNotice[]} */
    const notices = [];
    if (getMe()?.role_scope_missing) {
      notices.push({
        key: "role-scope",
        tone: "alert-warning",
        icon: "alert-triangle",
        intent: "warning",
        text: "Sign out and sign in again so jModGuard can check your server roles.",
      });
    }
    if (hiddenReservations > 0) {
      notices.push({
        key: "hidden-reservations",
        tone: "alert-warning",
        icon: "alert-triangle",
        intent: "warning",
        text: "A reservation for a server you can no longer manage still uses an enrollment slot. Ask the instance owner to release it.",
      });
    }
    if (application) {
      notices.push({
        key: "admin-request",
        tone: application.denied ? "alert-error" : "alert-warning",
        icon: application.denied ? "alert-circle" : "clock",
        intent: application.denied ? "danger" : "warning",
        text: application.denied
          ? "Your server admin request was denied."
          : "Your server admin request is awaiting approval.",
      });
    }
    if (grant) {
      notices.push({
        key: "admin-grant",
        tone: "alert-success",
        icon: "check-circle",
        intent: "success",
        text: "Your server admin access is approved.",
      });
    }

    return h(
      "div",
      null,
      pageHeader(
        "Your servers",
        "Manage Discord servers where you have permission to enroll or remove jModGuard.",
        h(ActionButton, { variant: "default", size: "sm", onClick: refresh }, "Refresh"),
      ),
      h(
        ListCard,
        { title: "Discord servers" },
        selected && h(
          "section",
          { className: "alert alert-warning setup-guidance", "aria-label": "Server enrollment" },
          h("strong", null, selected.guild.name),
          h("span", null, selected.detail || MANAGED_SERVER_STATUS[selected.status]?.label),
          h(ActionButton, {
            size: "sm",
            variant: "default",
            onClick: () => {
              if (!visible.includes(selected)) flushSync(() => setQuery(""));
              const id = nextAction ? `enrollment-${nextAction}-${selected.guild.id}` : `enrollment-${selected.guild.id}`;
              document.getElementById(id)?.focus();
            },
          }, nextAction ? `Go to “${ENROLLMENT_ACTIONS[nextAction]}”` : "Show server"),
        ),
        notices.length > 0 && h(
          "div",
          { className: "sf-enrollment-notices" },
          ...notices.map((notice) =>
            h(
              "p",
              { key: notice.key, className: `alert ${notice.tone} sf-enrollment-notice`, role: "status" },
              h(Icon, { name: notice.icon, intent: notice.intent }),
              h("span", { className: "sf-enrollment-notice-copy" }, notice.text),
            ),
          ),
        ),
        entries.length === 0
          ? h(ListStateText, {
              result,
              what: "your servers",
              empty: "No manageable Discord servers found. jModGuard lists the servers you own or where you have Manage Server permission. Refresh after your permissions change in Discord.",
            })
          : h(
              "div",
              { className: "list-toolbar", "data-no-draft": true },
              h(TextInput, noAutofill({
                ref: searchInputRef,
                type: "search",
                placeholder: "Search servers by name…",
                "aria-label": "Search servers by name",
                value: query,
                onChange: (/** @type {React.ChangeEvent<HTMLInputElement>} */ event) => setQuery(event.target.value),
              })),
              h(
                NativeSelect,
                {
                  "aria-label": "Sort servers",
                  value: effectiveSort,
                  onChange: (/** @type {React.ChangeEvent<HTMLSelectElement>} */ event) => setSort(event.target.value),
                },
                h("option", { value: "actionable" }, "Actionable first"),
                h("option", { value: "name" }, "Name (A–Z)"),
                h("option", { value: "status" }, "Status"),
                hasMemberCounts && h("option", { value: "members" }, "Most members"),
              ),
              h(
                "span",
                { className: "entry-count muted", role: "status" },
                needle
                  ? `${visible.length} of ${entries.length} ${entries.length === 1 ? "server" : "servers"}`
                  : `${entries.length} ${entries.length === 1 ? "server" : "servers"}`,
              ),
            ),
        entries.length > 0 && visible.length === 0 && h(
          "div",
          { className: "sf-enrollment-filtered-empty", role: "status" },
          h("p", null, `No servers match “${query.trim()}”.`),
          h(
            Button,
            {
              type: "button",
              variant: "default",
              size: "sm",
              onClick: () => {
                setQuery("");
                searchInputRef.current?.focus();
              },
            },
            "Clear search",
          ),
        ),
        visible.length > 0 && h(
          "ul",
          { className: "sf-list" },
          ...visible.map((entry) => h(ManagedServerCard, { key: entry.guild.id, entry, refresh, requestEnrollment, removeEnrollment })),
        ),
      ),
    );
  }

  function TabServerEnrollment() {
    /** @type {ApiReadResult<EnrollmentsResponseWire>} */
    const result = useCachedApiRead("/api/server-enrollments", "requests", { cache: false });
    const grant = result.data?.grant;
    const refresh = async () => {
      await init();
      result.refresh();
    };
    /** @param {string} id */
    const requestEnrollment = async (id) => {
      await api(`/api/server-enrollments/${id}/request`, "POST", grant ? { grant_id: grant.grant_id } : {});
      await refresh();
      toast("Enrollment request sent.", "success");
    };
    /** @param {ManagedServerRowInput} guild */
    const removeEnrollment = async (guild) => {
      if (
        !(await confirmAction(
          `Remove ${guild.name} from the system? This ends dashboard access. The bot stays installed and continues moderation. Saved configuration and retained data are kept, and removing the server is recorded in the Audit Log.`,
          { title: "Remove server from system", confirmLabel: "Remove server", destructive: true },
        ))
      )
        return;
      await api(`/api/server-enrollments/${guild.id}`, "DELETE", guild.removal);
      await refresh();
      toast("Server enrollment removed.", "success");
    };

    return h(ManagedServerPage, { result, refresh, requestEnrollment, removeEnrollment });
  }

  /**
   * @param {{
   *   admin: ManagedServerAdminWire,
   *   names: AccountNames | undefined,
   *   refresh: () => void,
   *   limit: string,
   *   setLimitDraft: (value: string | null) => void,
   *   "aria-rowindex"?: number,
   * }} props
   */
  function ServerAdminRow({ admin, names, refresh, limit, setLimitDraft, "aria-rowindex": ariaRowIndex }) {
    const limitValue = parseEnrollmentLimit(limit);
    const validLimit = limitValue !== null;
    const path = `/api/server-admins/${admin.user_id}`;
    /**
     * @param {string} suffix
     * @param {string} method
     * @param {Record<string, unknown>} body
     * @param {string} message
     */
    const change = async (suffix, method, body, message) => {
      try {
        await api(path + suffix, method, { grant_id: admin.grant_id, ...body });
      } catch (error) {
        if (apiErrorStatus(error) === 409) refresh();
        throw error;
      }
      if (suffix === "") setLimitDraft(null);
      toast(message, "success");
      refresh();
    };
    return h(Table.Tr, { "aria-rowindex": ariaRowIndex },
      h(Table.Th, { scope: "row" }, h(AccountCell, { id: admin.user_id, names })),
      h(Table.Td, null, !Array.isArray(admin.guilds) ? "Server details unavailable"
        : admin.guilds.length ? h("ul", { className: "sf-inline-list" }, admin.guilds.map((guild) => {
          const label = `Revoke access to ${guild.guild_name || `Server ${guild.guild_id}`}`;
          return h("li", { key: guild.guild_id, className: "server-access" },
            h(ServerCell, { id: guild.guild_id, name: guild.guild_name }),
            h("div", null,
              h(EntryBadge, { table: ASSIGNMENT_STATES, value: guild.status === "approved" && guild.needs_install ? "ready" : guild.status }),
              h(IconButton, {
                action: "remove",
                label,
                type: "button",
                onClick: async () => {
                  if (
                    !(await confirmAction(`${label} for ${accountText(admin.user_id, names)}?`, {
                      title: "Revoke server access",
                      confirmLabel: "Revoke access",
                      destructive: true,
                    }))
                  )
                    return;
                  await change(`/servers/${guild.guild_id}`, "DELETE", { request_id: guild.request_id }, "Server access revoked.");
                },
              }),
            ),
          );
        })) : h("span", { className: "muted" }, "No servers")),
      h(Table.Td, null,
        h("form", {
          className: "row limit-form",
          "data-no-draft": true,
          onSubmit: (/** @type {React.FormEvent<HTMLFormElement>} */ event) => {
            event.preventDefault();
            if (Array.isArray(admin.guilds) && validLimit && limitValue !== admin.server_limit) {
              void handleEvent(() => change("", "PUT", { server_limit: limitValue }, "Enrollment limit saved."), event);
            }
          },
        },
        h(FieldInput, {
          size: "sm",
          type: "number",
          min: 0,
          max: 4294967295,
          step: 1,
          required: true,
          "aria-label": `Enrollment limit for ${admin.user_id}`,
          value: limit,
          onChange: (event) => {
            const value = event.target.value;
            setLimitDraft(parseEnrollmentLimit(value) === admin.server_limit ? null : value);
          },
        }),
        h(ActionButton, {
          variant: "default",
          size: "sm",
          type: "submit",
          disabled: !Array.isArray(admin.guilds) || !validLimit || limitValue === admin.server_limit,
        }, "Save limit")),
      ),
      h(Table.Td, null, h(ActionButton, {
        variant: "outline",
        color: "red",
        size: "sm",
        type: "button",
        onClick: async () => {
          if (
            !(await confirmAction(`Revoke this server admin grant for ${accountText(admin.user_id, names)}?`, {
              title: "Revoke server admin grant",
              confirmLabel: "Revoke grant",
              destructive: true,
            }))
          )
            return;
          await change("", "DELETE", {}, "Server admin access revoked.");
        },
      }, "Revoke grant")),
    );
  }

  function TabServerAdmins() {
    const owner = isBotOwner();
    /** @type {ApiReadResult<ServerAdminsListResponseWire>} */
    const result = useApiRead(owner ? "/api/server-admins" : null);
    /** @type {ApiReadResult<ServerEnrollmentReviewQueueWire>} */
    const pending = useApiRead(owner ? "/api/server-enrollments/pending" : null);
    /** @typedef {Map<string, string>} LimitDraftMap */
    const [limitDrafts, setLimitDrafts] = useState(/** @type {() => LimitDraftMap} */ (() => new Map()));
    const admins = result.data?.admins;
    useEffect(() => {
      if (!Array.isArray(admins)) return;
      setLimitDrafts((current) => {
        if (current.size === 0) return current;
        /** @type {LimitDraftMap} */
        const next = new Map();
        for (const { grant_id, server_limit } of admins) {
          const draft = current.get(grant_id);
          if (draft !== undefined && parseEnrollmentLimit(draft) !== server_limit) {
            next.set(grant_id, draft);
          }
        }
        return next.size === current.size ? current : next;
      });
    }, [admins]);
    if (!owner) return ownerAccessRequired();
    const refresh = () => { result.refresh(); pending.refresh(); };
    /**
     * @param {string} grantId
     * @param {string | null} value
     */
    const updateLimitDraft = (grantId, value) => {
      setLimitDrafts((current) => {
        const next = new Map(current);
        if (value === null) next.delete(grantId);
        else next.set(grantId, value);
        return next;
      });
    };
    return h("div", null,
      pageHeader("Server admins", "Review server access and set enrollment limits.",
        h(ActionButton, { variant: "default", size: "sm", onClick: refresh }, "Refresh")),
      h(ListCard, { title: "Grant server admin access" }, h(ServerAdminGrantForm, { onGrant: refresh })),
      h(ServerAdminApplications, { result: pending, onReview: result.refresh }),
      h(ServerEnrollmentApprovals, { result: pending, onApprove: result.refresh }),
      h(ListCard, { title: "Granted server admins" },
        renderPagedTable({
          className: "record-table",
          headings: ["Server admin", "Servers", "Enrollment limit", "Access"],
          rows: admins?.length ? admins : null,
          fallback: h(ListStateRow, { result, colSpan: 4, what: "server admins", empty: "No server admins have been granted access." }),
          renderRow: (admin) => h(ServerAdminRow, {
            key: admin.grant_id,
            admin,
            names: result.data?.names,
            refresh,
            limit: limitDrafts.get(admin.grant_id) ?? String(admin.server_limit),
            setLimitDraft: (value) => updateLimitDraft(admin.grant_id, value),
          }),
        }),
      ),
    );
  }

  return {
    TabOwnerServers,
    TabSystemAdmins,
    TabSystemLogChannels,
    TabServerApprovals,
    TabServerEnrollment,
    TabServerAdmins,
    canRequestServerEnrollment,
  };
}
