/**
 * Moderation list tabs: Audit Log (tabEvents), Bans (tabBans + BanDialog),
 * and Bot Actions (tabActions).
 */
import React, { useContext, useEffect, useMemo, useRef, useState } from "react";
import { Button, Table, Textarea } from "../tools/webui/mantine.js";
import { botActionPhase } from "./api-client.js";
import { AUDIT_EXTRA_EVENT_TYPES, auditEventSummary } from "./audit-model.js";
import { CASE_ACTIONS, CASE_OUTCOMES, banPerson, banPersonText, banReasonParts } from "./case-format.js";
import { Icon } from "./icons.js";
import {
  ListControls,
  ListLoadProgress,
  ListSortHeading,
  ListStateRow,
  filteredListQuery,
  useListControls,
} from "./list-controls.js";
import { banReceiptText, botActionOutcomeText, memberInstant } from "./members-model.js";
import { noAutofill } from "./no-autofill.js";
import {
  AuditRawDetails,
  BanReasonText,
  BusyContext,
  CaseTime,
  DataTable,
  EntryBadge,
  LastUpdated,
  LetterAvatar,
  ModalDialogShell,
  NoPersonCell,
  NotesCard,
  SentinelCard,
  TimeCell,
  afterAllowed,
  eventLabel,
  field,
  pageHeader,
  renderPagedTable,
} from "./ui-primitives.js";
import { BANS_LIST, EVENTS_LIST } from "./workspace-lists.js";
import {
  actionCancelLabel,
  actionCancelNeedsConfirm,
  actionIsLogChannel,
} from "./workspace-model.js";

const h = React.createElement;

/**
 * @typedef {import("./api-types.d.ts").BanReasonEditWire} BanReasonEditWire
 * @typedef {import("./api-types.d.ts").BanRowWire} BanRowWire
 * @typedef {import("./api-types.d.ts").BansResponseWire} BansResponseWire
 * @typedef {import("./api-types.d.ts").BotActionRecord} BotActionRecord
 * @typedef {import("./api-types.d.ts").DirectoryNameEntryWire} DirectoryNameEntryWire
 * @typedef {import("./api-types.d.ts").EventRowWire} EventRowWire
 * @typedef {import("./api-types.d.ts").EventsResponseWire} EventsResponseWire
 * @typedef {ReturnType<typeof banPerson>} BanPerson
 * @typedef {import("./case-format.js").CaseActionStyle} CaseActionStyle
 * @typedef {import("./list-controls.js").ListPageSizeValue} ListPageSizeValue
 */

/**
 * @typedef {{
 *   type?: "button" | "submit" | "reset",
 *   variant?: string,
 *   color?: string,
 *   size?: string,
 *   disabled?: boolean,
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 *   children?: React.ReactNode,
 * }} ModerationActionButtonProps
 */

/**
 * @typedef {{
 *   action: keyof typeof import("./icons.js").ACTION_ICONS,
 *   label: string,
 *   variant?: string,
 *   size?: string,
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 * }} ModerationIconButtonProps
 */

/**
 * @typedef {{
 *   type?: string,
 *   inputMode?: React.HTMLAttributes<HTMLInputElement>["inputMode"],
 *   maxLength?: number,
 *   error?: boolean,
 *   value?: string,
 *   placeholder?: string,
 *   onChange?: (event: React.ChangeEvent<HTMLInputElement>) => void,
 * }} ModerationFieldInputProps
 */

/**
 * @typedef {{
 *   value?: string,
 *   onChange?: (event: React.ChangeEvent<HTMLSelectElement>) => void,
 *   children?: React.ReactNode,
 * }} ModerationFieldSelectProps
 */

/**
 * @typedef {import("./id-picker-ui.js").ServerNamesState} PickerNamesState
 */

/**
 * @typedef {{
 *   kind: "role" | "channel" | "user",
 *   label: string,
 *   ids: string[],
 *   names: PickerNamesState,
 *   rememberUser: (id: string, name: string) => void,
 *   single?: boolean,
 *   pending: Set<() => boolean>,
 *   idLabel?: string,
 *   hint?: string,
 *   onChange: () => void,
 * }} ModerationIdPickerProps
 */

/**
 * @template T
 * @typedef {{
 *   loading: boolean,
 *   data: T | null,
 *   error: (Error & { status?: number }) | null,
 *   canceled?: boolean,
 *   progress?: number | null,
 *   cancel: () => void,
 *   accessFailed?: boolean,
 *   revalidating?: boolean,
 *   updatedAt?: number | null,
 *   refreshError?: { message?: string } | null,
 *   refresh: () => void,
 * }} ModerationReadResult
 */

/** @typedef {{ id: number, draft: string } | null} BanReasonEditorState */
/** @typedef {Record<string, { label: string }>} FilterOptionMap */
/** @typedef {(id: string) => { href: string, onClick: (event: React.MouseEvent<HTMLAnchorElement>) => void }} PersonFilterLink */

/**
 * @typedef {{
 *   ActionButton: React.ComponentType<ModerationActionButtonProps>,
 *   FieldInput: React.ComponentType<ModerationFieldInputProps>,
 *   FieldSelect: React.ComponentType<ModerationFieldSelectProps>,
 *   IconButton: React.ComponentType<ModerationIconButtonProps>,
 *   IdPicker: React.ComponentType<ModerationIdPickerProps>,
 *   actionCanCancel: (job: BotActionRecord) => boolean,
 *   api: <T = unknown>(path: string, method?: string, body?: unknown) => Promise<T>,
 *   apiRead: <T = unknown>(path: string, signal?: AbortSignal) => Promise<T>,
 *   canBanMembers: () => boolean,
 *   clearEdits: () => void,
 *   closeOverlay: () => void,
 *   confirmAction: (message: string, options?: { title?: string, confirmLabel?: string, destructive?: boolean }) => Promise<boolean>,
 *   getConfigEventTypes: () => readonly string[],
 *   getGuildId: () => string,
 *   isBotOwner: () => boolean,
 *   markDirty: () => void,
 *   navigate: (tab: string, destination?: URLSearchParams | null) => unknown,
 *   openEditor: (editor: React.ReactElement) => void,
 *   runAfterLeave: (action: () => void) => boolean | Promise<boolean>,
 *   submitBotAction: (path: string, method: string, body: Record<string, unknown>) => Promise<BotActionRecord>,
 *   toast: (message: string, kind?: "info" | "success" | "error") => void,
 *   useApiRead: <T = unknown>(path: string | null) => ModerationReadResult<T>,
 *   useCachedApiRead: <T = unknown>(path: string | null, shape: string, options?: { listSize?: ListPageSizeValue, holdBackgroundResult?: boolean }) => ModerationReadResult<T>,
 *   useServerNames: (userIds: readonly string[], readNames?: boolean) => [PickerNamesState, (id: string, name: string) => void],
 * }} ModerationListsDeps
 */

// The dialog follows its own receipt for a bounded time, like a log-channel save.
const BAN_RECEIPT_POLLS = 30;
const BAN_RECEIPT_POLL_MS = 2000;

/** @type {Record<"active" | "lifted", CaseActionStyle>} */
const BAN_STATES = {
  active: { ...CASE_ACTIONS.ban, label: "Banned" },
  lifted: { ...CASE_ACTIONS.unban, label: "Unbanned" },
};

/** @type {Record<BotActionRecord["action"]["kind"], CaseActionStyle>} */
const BOT_ACTIONS = {
  ban: CASE_ACTIONS.ban,
  unban: CASE_ACTIONS.unban,
  member_sync: { label: "Member import", badge: "badge-info", icon: "users" },
  set_log_channel: { label: "Log channel", badge: "badge-info", icon: "hash" },
  leave_guild: { label: "Leave server", badge: "badge-error", icon: "log-out" },
};

/** @type {Record<import("./api-types.d.ts").BotActionState, CaseActionStyle>} */
const BOT_ACTION_STATES = {
  pending: { label: "Queued", badge: "badge-warning", icon: "clock" },
  claimed: { label: "Queued", badge: "badge-warning", icon: "clock" },
  running: { label: "Running", badge: "badge-warning", icon: "refresh" },
  succeeded: CASE_OUTCOMES.succeeded,
  failed: CASE_OUTCOMES.failed,
  uncertain: { ...CASE_OUTCOMES.uncertain, label: "Outcome unknown" },
  cancelled: { label: "Cancelled", badge: "", icon: "x-circle" },
  expired: { label: "Expired", badge: "badge-error", icon: "clock" },
};

/**
 * @param {string} id
 * @param {PickerNamesState} names
 */
function botActionPerson(id, names) {
  return { id, name: names.users.get(id) ?? null, handle: null };
}

/**
 * Bind Audit Log, Bans (with BanDialog), and Bot Actions tabs to workspace
 * runtime helpers.
 *
 * @param {ModerationListsDeps} deps
 */
export function createModerationListTabs(deps) {
  const {
    ActionButton,
    FieldInput,
    FieldSelect,
    IconButton,
    IdPicker,
    actionCanCancel,
    api,
    apiRead,
    canBanMembers,
    clearEdits,
    closeOverlay,
    confirmAction,
    getConfigEventTypes,
    getGuildId,
    isBotOwner,
    markDirty,
    navigate,
    openEditor,
    runAfterLeave,
    submitBotAction,
    toast,
    useApiRead,
    useCachedApiRead,
    useServerNames,
  } = deps;

  /**
   * A small ID chip with the shared copy icon action (#588), never inline ID text.
   *
   * @param {{ id: string, label: string }} props
   */
  function IdChip({ id, label }) {
    return h(
      "span",
      { className: "id-chip" },
      h("code", null, id),
      h(IconButton, {
        action: "copy",
        label: `Copy ${label} ID ${id}`,
        variant: "subtle",
        size: "xs",
        onClick: async () => {
          try {
            await navigator.clipboard.writeText(id);
            toast("ID copied", "success");
          } catch (_) {
            toast("Could not copy the ID.", "error");
          }
        },
      }),
    );
  }

  /**
   * @param {{
   *   person: BanPerson,
   *   label: string,
   *   filterLink?: PersonFilterLink,
   *   showId?: boolean,
   * }} props
   */
  function BanPersonCell({ person, label, filterLink, showId = true }) {
    return h(
      "div",
      { className: "ban-person" },
      h(LetterAvatar, { name: person.name || "?" }),
      h(
        "div",
        { className: "ban-person-text" },
        h("strong", { className: "ban-person-name" }, person.id && filterLink
          ? h("a", {
              ...filterLink(String(person.id)),
              className: "list-person-filter",
              "aria-label": `Filter by ${label} ${banPersonText(person)}`,
            }, person.name || "Unknown user")
          : person.name || "Unknown user"),
        person.handle && person.handle !== person.name ? h("span", { className: "muted" }, `@${person.handle}`) : null,
        showId ? h(IdChip, { id: person.id, label }) : null,
      ),
    );
  }

  /**
   * @param {{ record: EventRowWire, guildId: string }} props
   */
  function AuditEventDetails({ record, guildId }) {
    const summary = auditEventSummary(record);
    const openBan = () => navigate("bans", filteredListQuery(BANS_LIST, guildId, { subject: String(record.user_id) }));
    return h(
      "div",
      { className: "audit-details" },
      h("span", { className: summary ? undefined : "muted" }, summary ? summary.text : "No readable summary for this event."),
      summary?.banId != null && record.user_id
        ? h(Button, { type: "button", variant: "transparent", size: "xs", onClick: openBan }, "View ban")
        : null,
      isBotOwner() && record.data ? h(AuditRawDetails, { data: record.data }) : null,
    );
  }

  /**
   * @param {{
   *   id: string | null | undefined,
   *   names: Readonly<Record<string, DirectoryNameEntryWire>>,
   *   label: string,
   *   filterLink: PersonFilterLink,
   * }} props
   */
  function AuditPersonCell({ id, names, label, filterLink }) {
    if (!id) return h("span", { className: "muted" }, "-");
    return h(BanPersonCell, { person: banPerson(id, null, null, names), label, filterLink });
  }

  function tabEvents() {
    const guildId = getGuildId();
    const [after, setAfter] = useState("");
    const controls = useListControls(EVENTS_LIST, guildId, () => setAfter(""));
    const query = controls.query();
    if (after) query.set("after", after);
    /** @type {ModerationReadResult<EventsResponseWire>} */
    const result = useCachedApiRead(`/api/guilds/${guildId}/events?${query}`, "events", { listSize: controls.view.pageSize });
    const data = result.data;
    const rows = data ? ("events" in data ? data.events : data) : undefined;
    const names = data && "names" in data ? data.names : {};
    const next = data && "next_cursor" in data ? data.next_cursor : null;
    const eventTypes = Object.fromEntries([...new Set([...getConfigEventTypes(), ...AUDIT_EXTRA_EVENT_TYPES])]
      .map((value) => [value, { label: value }]));
    const fallback = result.canceled
      ? "Loading canceled. Refresh to try again."
      : result.error
        ? "Could not load records: " + result.error.message
        : result.loading
          ? "Loading…"
          : rows?.length ? null : controls.filtered() ? "No events match these filters." : "No events recorded.";
    /**
     * @param {EventRowWire} record
     * @param {number} i
     */
    const renderRow = (record, i) => h(
      Table.Tr,
      { key: record.id ?? i },
      h(Table.Td, { className: "muted" }, new Date(record.created_at).toLocaleString()),
      h(Table.Td, null, record.event_type),
      h(Table.Td, null, h(AuditPersonCell, {
        id: record.user_id,
        names,
        label: "user",
        filterLink: (id) => controls.filterLink({ subject: id }),
      })),
      h(Table.Td, null, h(AuditPersonCell, {
        id: record.actor_id,
        names,
        label: "actor",
        filterLink: (id) => controls.filterLink({ actor: id }),
      })),
      h(Table.Td, null, h(AuditEventDetails, { record, guildId })),
    );
    return h(
      "div",
      null,
      pageHeader(
        "Audit log",
        "Recent moderation, automod, and server access events.",
        h(ActionButton, { type: "button", variant: "default", size: "sm", onClick: result.refresh }, "Refresh"),
      ),
      h(
        SentinelCard,
        { component: "section", className: "sf-data-card" },
        h(
          "div",
          { className: "sf-card-body" },
          h(ListControls, { controls, filterOptions: { event: eventTypes } }),
          h("div", { className: "row list-pagination" },
            h(ActionButton, { type: "button", variant: "default", size: "sm", disabled: !after || result.loading, onClick: () => setAfter("") }, "First page"),
            h(ActionButton, { type: "button", variant: "default", size: "sm", disabled: !next || !!fallback, onClick: () => { if (next) setAfter(next); } }, "Next page"),
            h(LastUpdated, { result }),
          ),
          result.progress != null ? h(ListLoadProgress, { loaded: result.progress, onCancel: result.cancel }) : null,
          renderPagedTable({
            headings: [
              ...EVENTS_LIST.columns.map((column) => h(ListSortHeading, { key: column.key, column, controls })),
              "Details",
            ],
            className: "record-table",
            rows: fallback ? null : rows,
            renderRow,
            fallback: fallback
              ? h(Table.Tr, null, h(Table.Td, {
                colSpan: EVENTS_LIST.columns.length + 1,
                className: result.error ? "err" : result.loading ? "" : "muted",
              }, fallback))
              : null,
          }),
        ),
      ),
    );
  }

  /**
   * @param {{
   *   record: BanRowWire,
   *   names: Readonly<Record<string, DirectoryNameEntryWire>>,
   *   rule: string | null,
   *   filterLink: PersonFilterLink,
   * }} props
   */
  function BanModeratorCell({ record, names, rule, filterLink }) {
    if (record.moderator_id) {
      const moderator = h(BanPersonCell, { person: banPerson(record.moderator_id, record.moderator_name, null, names), label: "moderator", filterLink });
      // The reason cell drops the automod prefix, so its rule is named here
      // beside the person who acted rather than replacing them.
      return rule
        ? h("div", { className: "ban-moderator" }, moderator, h("span", { className: "muted ban-moderator-rule" }, `jModGuard (automod: ${rule})`))
        : moderator;
    }
    return h(NoPersonCell, rule ? { bot: true, text: `jModGuard (automod: ${rule})` } : { text: "Unknown" });
  }

  /**
   * The Bans page holds its one open reason editor ({ id, draft }) so a list reload keeps the
   * draft, and the page's single unsaved-changes flag belongs to that one editor.
   *
   * @param {{
   *   record: BanRowWire,
   *   names: Readonly<Record<string, DirectoryNameEntryWire>>,
   *   guildId: string,
   *   editor: BanReasonEditorState,
   *   onEdit: (draft: string) => void,
   *   onDraft: (draft: string) => void,
   *   onClose: () => void,
   *   onSaved: () => void,
   * }} props
   */
  function BanReasonCell({ record, names, guildId, editor: reasonEditor, onEdit, onDraft, onClose, onSaved }) {
    // Like the shared draft controls: no typing while a save is in flight, so a
    // newer draft cannot be closed and dropped when the earlier save completes.
    const working = useContext(BusyContext);
    const editing = reasonEditor?.id === record.id;
    const draft = editing && reasonEditor ? reasonEditor.draft : "";
    const parts = banReasonParts(record.reason);
    const current = record.edited_reason != null ? record.edited_reason : parts.text;
    if (editing) {
      return h(
        "div",
        { className: "ban-reason-editor" },
        h(Textarea, noAutofill({
          size: "sm",
          "aria-label": "jModGuard reason",
          maxLength: 512,
          rows: 2,
          value: draft,
          autoFocus: true,
          disabled: working,
          onChange: (/** @type {React.ChangeEvent<HTMLTextAreaElement>} */ event) => {
            onDraft(event.target.value.replace(/[\r\n]+/g, " "));
            markDirty();
          },
        })),
        h("p", { className: "field-help" }, "Changes jModGuard's record only. Discord keeps the original reason."),
        h(
          "div",
          { className: "row" },
          h(
            ActionButton,
            {
              type: "button",
              variant: "filled",
              size: "sm",
              disabled: !draft.trim(),
              onClick: async () => {
                /** @type {BanReasonEditWire | undefined} */
                const result = await api(`/api/guilds/${guildId}/bans/${record.id}/reason`, "PUT", { reason: draft.trim() });
                onClose();
                toast(result?.changed === false ? "Reason unchanged." : "Reason updated.", "success");
                onSaved();
              },
            },
            "Save reason",
          ),
          h(ActionButton, { type: "button", size: "sm", onClick: onClose }, "Cancel"),
        ),
      );
    }
    const editor = record.reason_edited_by
      ? banPerson(record.reason_edited_by, record.reason_edited_by === record.moderator_id ? record.moderator_name : null, null, names)
      : null;
    return h(
      "div",
      { className: "ban-reason-cell" },
      current ? h(BanReasonText, { text: current }) : h("span", { className: "muted" }, parts.placeholder || "No reason given"),
      record.edited_reason != null
        ? h(
            "p",
            { className: "ban-reason-history muted" },
            `Edited${editor ? ` by ${banPersonText(editor)}` : ""} `,
            h(CaseTime, { ms: memberInstant(record.reason_edited_at)?.getTime() }),
            h("br"),
            `Original: ${parts.text || (parts.placeholder || "No reason given").toLowerCase()}`,
          )
        : null,
      canBanMembers()
        ? h(IconButton, {
            action: "edit",
            label: "Edit reason",
            variant: "subtle",
            size: "xs",
            onClick: () => onEdit(current || ""),
          })
        : null,
    );
  }

  /**
   * @param {{ guildId: string, onDone: () => void, dialogLabel?: string }} props
   */
  function BanDialog({ guildId, onDone }) {
    const [userIds] = useState(/** @type {() => string[]} */ (() => []));
    const [, bump] = useState(0);
    const [pickerNames, setPickerNames] = useState(
      /** @type {() => PickerNamesState} */ (() => ({ status: "loaded", roles: [], channels: [], users: new Map() })),
    );
    const [reason, setReason] = useState("");
    const [days, setDays] = useState("0");
    const [duration, setDuration] = useState("");
    const [receipt, setReceipt] = useState(/** @type {BotActionRecord | null} */ (null));
    /** @type {Set<() => boolean>} */
    const pending = useRef(/** @type {Set<() => boolean>} */ (new Set())).current;
    const alive = useRef(true);
    useEffect(() => () => {
      alive.current = false;
    }, []);
    /**
     * @param {string} id
     * @param {string} name
     */
    const rememberUser = (id, name) => setPickerNames((current) => ({ ...current, users: new Map(current.users).set(id, name) }));
    const userId = userIds[0] || "";
    const who = userId ? pickerNames.users.get(userId) || `user ${userId}` : "";
    const minutes = duration.trim() ? Number(duration) : null;
    const durationValid = minutes === null || (Number.isInteger(minutes) && minutes > 0 && minutes <= 4294967295);
    const close = () => {
      runAfterLeave(closeOverlay);
    };
    /** @param {BotActionRecord} job */
    const watch = async (job) => {
      for (let poll = 0; poll < BAN_RECEIPT_POLLS && alive.current && botActionPhase(job) === "active"; poll++) {
        await new Promise((resolve) => setTimeout(resolve, BAN_RECEIPT_POLL_MS));
        if (!alive.current) return;
        try {
          /** @type {BotActionRecord[] | unknown} */
          const jobs = await apiRead(`/api/guilds/${guildId}/actions`);
          const next = Array.isArray(jobs) ? jobs.find((candidate) => candidate.id === job.id) : null;
          if (!next) return;
          job = next;
          if (alive.current) setReceipt(job);
        } catch (_) {
          return;
        }
      }
      if (alive.current && botActionPhase(job) !== "active") onDone();
    };
    const submit = async () => {
      for (const flush of pending) if (!flush()) return;
      const id = userIds[0];
      if (!id) throw new Error("Choose a member or paste a user ID.");
      if (!durationValid) throw new Error("Enter the duration as a whole number of minutes, or leave it empty.");
      if (
        !(await confirmAction(`Ban ${pickerNames.users.get(id) || `user ${id}`} from this server? This runs in Discord.`, {
          title: "Ban user",
          confirmLabel: "Ban user",
          destructive: true,
        }))
      )
        return;
      const job = await submitBotAction(`/api/guilds/${guildId}/ban`, "POST", {
        user_id: id,
        reason: reason.trim() || null,
        delete_message_days: Number(days),
        ...(minutes === null ? {} : { duration_minutes: minutes }),
      });
      clearEdits();
      setReceipt(job);
      if (botActionPhase(job) === "active") watch(job);
      else onDone();
    };
    return h(
      ModalDialogShell,
      {
        className: "ban-dialog",
        title: "Ban a user",
        closeLabel: "Close",
        footer: receipt
          ? h(ActionButton, { type: "button", size: "sm", onClick: closeOverlay }, "Close")
          : h(
              React.Fragment,
              null,
              h(ActionButton, { type: "button", variant: "filled", color: "red", disabled: !durationValid, onClick: submit }, h(Icon, { name: "hammer" }), "Ban user"),
              h(ActionButton, { type: "button", variant: "default", onClick: close }, "Cancel"),
            ),
      },
      receipt
        ? h(
            "div",
            { className: "ban-receipt", role: "status", "aria-live": "polite" },
            h(
              "p",
              { className: receipt.state === "succeeded" ? "" : ["failed", "uncertain", "cancelled", "expired"].includes(receipt.state) ? "err" : "muted" },
              h("strong", null, who ? `${who}: ` : ""),
              banReceiptText(receipt),
            ),
            h("p", { className: "field-help" }, "Bot actions keeps this result."),
          )
        : h(
            "div",
            { className: "ban-form" },
            h(IdPicker, {
              kind: "user",
              label: "Member",
              ids: userIds,
              names: pickerNames,
              rememberUser,
              single: true,
              pending,
              idLabel: "User ID",
              hint: "Search this server's members, or paste the ID of someone who isn't in it.",
              onChange: () => bump((n) => n + 1),
            }),
            field(
              "Reason",
              h(FieldInput, {
                type: "text",
                maxLength: 512,
                value: reason,
                placeholder: "Shown in Discord's audit log",
                onChange: (event) => {
                  setReason(event.target.value);
                  markDirty();
                },
              }),
            ),
            field(
              "Delete their messages from",
              h(
                FieldSelect,
                { value: days, onChange: (event) => setDays(event.target.value) },
                h("option", { value: "0" }, "Don't delete any"),
                h("option", { value: "1" }, "The last day"),
                h("option", { value: "3" }, "The last 3 days"),
                h("option", { value: "7" }, "The last 7 days"),
              ),
            ),
            field(
              "Unban after (minutes, optional)",
              h(FieldInput, {
                type: "text",
                inputMode: "numeric",
                error: !durationValid,
                value: duration,
                placeholder: "Leave empty for a permanent ban",
                onChange: (event) => {
                  setDuration(event.target.value);
                  markDirty();
                },
              }),
            ),
          ),
    );
  }

  /**
   * @param {string} guildId
   * @param {() => void} onDone
   */
  function openBanDialog(guildId, onDone) {
    openEditor(h(BanDialog, { guildId, onDone, dialogLabel: "Ban a user", key: `ban:${guildId}:${Date.now()}` }));
  }

  function tabBans() {
    const guildId = getGuildId();
    const [reasonEditor, setReasonEditor] = useState(/** @type {BanReasonEditorState} */ (null));
    const [after, setAfter] = useState("");
    const [moderators, setModerators] = useState(/** @type {FilterOptionMap} */ ({}));
    // Closing the open reason editor for another task asks before discarding its draft.
    /** @param {{ silent?: boolean }} [options] */
    const leaveReasonEditor = ({ silent = false } = {}) => {
      if (!reasonEditor) return true;
      if (silent) return false;
      return runAfterLeave(() => {
        setReasonEditor(null);
        clearEdits();
      });
    };
    const closeReasonEditor = () => {
      setReasonEditor(null);
      clearEdits();
    };
    const controls = useListControls(BANS_LIST, guildId, () => setAfter(""), leaveReasonEditor);
    const query = controls.query();
    if (after) query.set("after", after);
    /** @type {ModerationReadResult<BansResponseWire>} */
    const result = useCachedApiRead(`/api/guilds/${guildId}/bans?${query}`, "bans", {
      listSize: controls.view.pageSize,
      holdBackgroundResult: reasonEditor !== null,
    });
    const rows = Array.isArray(result.data?.bans) ? result.data.bans : [];
    const names = result.data?.names || {};
    const availableModerators = result.data?.moderators;
    useEffect(() => {
      if (result.accessFailed) setModerators({});
      else if (Array.isArray(availableModerators)) {
        setModerators(Object.fromEntries(availableModerators.map(({ id, name }) =>
          [id, { label: name ? `${name} (${id})` : id }],
        )));
      }
    }, [availableModerators, result.accessFailed]);
    const next = result.data?.next_cursor;
    /** @param {string} cursor */
    const changePage = (cursor) => {
      afterAllowed(leaveReasonEditor(), () => setAfter(cursor));
    };
    /**
     * @param {BanRowWire} record
     * @param {number} i
     */
    const renderRow = (record, i) => {
      const user = banPerson(record.user_id, record.user_name, record.user_display_name, names);
      const { rule } = banReasonParts(record.reason);
      return h(
        Table.Tr,
        { key: record.id ?? i },
        h(Table.Td, null, h(BanPersonCell, {
          person: user,
          label: "user",
          showId: false,
          filterLink: (id) => controls.filterLink({ subject: id }),
        })),
        h(Table.Td, null, h(IdChip, { id: user.id, label: "user" })),
        h(
          Table.Td,
          null,
          h(EntryBadge, { table: BAN_STATES, value: record.active ? "active" : "lifted" }),
        ),
        h(Table.Td, null, h(BanModeratorCell, { record, names, rule, filterLink: (id) => controls.filterLink({ actor: id }) })),
        h(
          Table.Td,
          null,
          h(BanReasonCell, {
            record,
            names,
            guildId,
            editor: reasonEditor,
            onEdit: (draft) => afterAllowed(leaveReasonEditor(), () => setReasonEditor({ id: record.id, draft })),
            onDraft: (draft) => setReasonEditor((current) => (current?.id === record.id ? { ...current, draft } : current)),
            onClose: closeReasonEditor,
            onSaved: result.refresh,
          }),
        ),
        h(TimeCell, { ms: memberInstant(record.created_at)?.getTime() }),
        h(
          Table.Td,
          null,
          record.active && canBanMembers() &&
            h(IconButton, {
              action: "unban",
              label: `Unban ${banPersonText(user)}`,
              onClick: async () => {
                if (
                  await confirmAction(`Unban ${banPersonText(user)}?`, {
                    title: "Unban user",
                    confirmLabel: "Unban",
                  })
                )
                  await submitBotAction(`/api/guilds/${guildId}/unban`, "POST", {
                    user_id: String(record.user_id),
                    reason: "unbanned via WebUI",
                  });
              },
            }),
        ),
      );
    };
    const fallback = result.canceled || result.loading || result.error || !rows.length
      ? h(ListStateRow, { controls, result, colSpan: 7, what: "bans", empty: "No bans recorded.", filtered: "No bans match these filters." })
      : null;
    const totalBans = result.data?.total;
    return h(
      "div",
      null,
      pageHeader(
        "Bans",
        "Bans the bot made or saw in Discord.",
        canBanMembers() && h(
          ActionButton,
          { type: "button", variant: "filled", color: "red", size: "sm", onClick: () => afterAllowed(leaveReasonEditor(), () => openBanDialog(guildId, result.refresh)) },
          h(Icon, { name: "hammer" }),
          "Ban user",
        ),
        h(ActionButton, { type: "button", variant: "default", size: "sm", onClick: result.refresh }, "Refresh"),
      ),
      h(
        SentinelCard,
        { component: "section", className: "sf-data-card" },
        h(
          "div",
          { className: "sf-card-body" },
          h(ListControls, { controls, filterOptions: { actor: result.accessFailed ? {} : moderators } }),
          h("div", { className: "row list-pagination" },
            h(ActionButton, { type: "button", variant: "default", size: "sm", disabled: !after || result.loading, onClick: () => changePage("") }, "First page"),
            h(ActionButton, { type: "button", variant: "default", size: "sm", disabled: !next || !!fallback, onClick: () => { if (next) changePage(next); } }, "Next page"),
            typeof totalBans === "number" && Number.isInteger(totalBans)
              ? h("span", { className: "muted", role: "status" }, `${totalBans.toLocaleString()} matching bans`)
              : null,
            h(LastUpdated, { result }),
          ),
          result.progress != null ? h(ListLoadProgress, { loaded: result.progress, onCancel: result.cancel }) : null,
          renderPagedTable({
            headings: [
              ...BANS_LIST.columns.map((column) => h(ListSortHeading, { key: column.key, column, controls })),
              "Actions",
            ],
            className: "record-table",
            rows: fallback ? null : rows,
            renderRow,
            fallback,
            canMove: leaveReasonEditor,
          }),
        ),
      ),
      h(NotesCard, {
        notes: [
          "Bans and unbans you request here run in Discord through the bot. Bot actions shows the result.",
          "Editing a reason changes jModGuard's record only. Discord keeps the original, and the Audit log lists each edit.",
        ],
      }),
    );
  }

  /** @param {{ action: BotActionRecord["action"], names: PickerNamesState }} props */
  function BotActionTarget({ action, names }) {
    switch (action.kind) {
      case "ban":
      case "unban":
        return h(BanPersonCell, { person: botActionPerson(action.user_id, names), label: "user" });
      case "set_log_channel": {
        const { channel_id: id } = action;
        const channel = names.channels.find((entry) => entry.id === id);
        return h(
          "div",
          { className: "ban-person-text" },
          h("strong", null, eventLabel(action.event)),
          channel ? h("span", { className: "muted" }, `#${channel.name}`) : null,
          id ? h(IdChip, { id, label: "channel" }) : h("span", { className: "muted" }, "Clear the channel"),
        );
      }
      case "member_sync":
        return h("strong", null, eventLabel(action.operation));
      default:
        return h("span", { className: "muted" }, "This server");
    }
  }

  function tabActions() {
    const guildId = getGuildId();
    /** @type {ModerationReadResult<readonly BotActionRecord[]>} */
    const result = useApiRead(`/api/guilds/${guildId}/actions`);
    const actions = useMemo(
      () => (result.data || []).filter((job) => job.action.kind !== "set_log_channel" || actionIsLogChannel(job)),
      [result.data],
    );
    const people = useMemo(
      () => actions.flatMap((job) => ("user_id" in job.action ? [job.action.user_id, job.actor_id] : [job.actor_id])),
      [actions],
    );
    const [names] = useServerNames(people, actions.some((job) => "channel_id" in job.action && job.action.channel_id));
    return h(
      "div",
      null,
      pageHeader(
        "Bot actions",
        "The latest 50 requests sent to the bot.",
        h(ActionButton, { type: "button", variant: "default", size: "sm", onClick: result.refresh }, "Refresh"),
      ),
      h(
        SentinelCard,
        { component: "section", className: "sf-data-card" },
        h(
          "div",
          { className: "sf-card-body" },
          h(
            DataTable,
            { className: "record-table", headings: ["Requested", "Action", "Target", "Requested by", "Status", "Actions"] },
            result.loading || result.error || !actions.length
              ? h(ListStateRow, { result, colSpan: 6, what: "bot actions", empty: "No bot actions recorded." })
              : actions.map((job) => {
                  // A code without its own sentence still reads as words.
                  const outcome = job.outcome && eventLabel(botActionOutcomeText(job));
                  return h(
                    Table.Tr,
                    { key: job.id },
                    h(TimeCell, { ms: job.created_at * 1000 }),
                    h(Table.Td, null, h(EntryBadge, { table: BOT_ACTIONS, value: job.action.kind })),
                    h(Table.Td, null, h(BotActionTarget, { action: job.action, names })),
                    h(Table.Td, null, h(BanPersonCell, { person: botActionPerson(job.actor_id, names), label: "moderator" })),
                    h(Table.Td, null, h("div", { className: "ban-person-text" },
                      h(EntryBadge, { table: BOT_ACTION_STATES, value: job.state }),
                      h("span", { className: "muted" }, outcome || (botActionPhase(job) === "active" ? "No result yet." : "No result recorded.")))),
                    h(
                      Table.Td,
                      null,
                      actionCanCancel(job) &&
                        h(
                          IconButton,
                          {
                            action: "cancel",
                            label: actionCancelLabel(job),
                            onClick: async () => {
                              if (
                                actionCancelNeedsConfirm(job) &&
                                !(await confirmAction(
                                  "Clear this stuck log-channel request? This does not change Discord. A new save can then run.",
                                  { title: "Clear stuck request", confirmLabel: "Clear request", destructive: true },
                                ))
                              )
                                return;
                              await api(`/api/guilds/${guildId}/actions/${encodeURIComponent(job.id)}`, "DELETE");
                              result.refresh();
                            },
                          },
                        ),
                    ),
                  );
                }),
          ),
        ),
      ),
      h(NotesCard, {
        notes: [
          "Queued requests need the bot to be online.",
          "A request with an unknown result is not retried. Check Discord to see what happened.",
          "Cancel stops requests that haven't started.",
          "Force-cancel clears a stuck log-channel request so you can save again. It doesn't undo anything in Discord.",
        ],
      }),
    );
  }

  return { BanDialog, BanPersonCell, IdChip, tabEvents, tabBans, tabActions };
}
