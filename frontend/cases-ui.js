/**
 * Cases list tab and CaseView detail dialog (#624).
 */
import React, { useEffect, useRef, useState } from "react";
import { Badge, Table } from "../tools/webui/mantine.js";
import {
  CASE_ACTIONS,
  CASE_OUTCOMES,
  EVIDENCE_PREVIEW_BYTES,
  caseAutomatic,
  caseCleanupState,
  caseEntry,
  casePerson,
  caseSourceKind,
  evidenceSize,
  sniffImageType,
} from "./case-format.js";
import { ACTION_ICONS, Icon } from "./icons.js";
import {
  ListControls,
  ListEmptyRow,
  ListLoadProgress,
  ListSortHeading,
  caseListQuery,
  listLoadProgress,
  readListPage,
  useListControls,
} from "./list-controls.js";
import {
  CasePersonCell,
  CaseTime,
  GoodToKnow,
  LetterAvatar,
  ModalDialogShell,
  SentinelCard,
  pageHeader,
  renderPagedTable,
} from "./ui-primitives.js";
import { CASE_LIST, caseTimeline } from "./workspace-lists.js";

const h = React.createElement;

/**
 * @typedef {import("./api-types.d.ts").CaseData} CaseData
 * @typedef {import("./api-types.d.ts").CaseDetailResponseWire} CaseDetailResponseWire
 * @typedef {import("./api-types.d.ts").CaseEvidenceItemWire} CaseEvidenceItemWire
 * @typedef {import("./api-types.d.ts").CaseEvidenceListResponseWire} CaseEvidenceListResponseWire
 * @typedef {import("./api-types.d.ts").CaseHistoryItemWire} CaseHistoryItemWire
 * @typedef {import("./api-types.d.ts").CaseHistoryResponseWire} CaseHistoryResponseWire
 * @typedef {import("./api-types.d.ts").CaseListResponseWire} CaseListResponseWire
 * @typedef {import("./api-types.d.ts").CaseTextEvidence} CaseTextEvidence
 * @typedef {import("./api-types.d.ts").DirectoryNameEntryWire} DirectoryNameEntryWire
 * @typedef {import("./api-types.d.ts").RemoveCaseResponseWire} RemoveCaseResponseWire
 * @typedef {import("./api-types.d.ts").ServerChannelNameWire} ServerChannelNameWire
 * @typedef {import("./api-types.d.ts").ServerNamesResponseWire} ServerNamesResponseWire
 * @typedef {ReturnType<typeof caseTimeline>[number]} CaseTimelineItem
 */

/**
 * @typedef {{
 *   type?: "button" | "submit" | "reset",
 *   variant?: string,
 *   size?: string,
 *   className?: string,
 *   title?: string,
 *   style?: React.CSSProperties,
 *   disabled?: boolean,
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 *   children?: React.ReactNode,
 * }} CaseActionButtonProps
 */

/**
 * @typedef {{
 *   action: keyof typeof ACTION_ICONS,
 *   label: string,
 *   type?: "button" | "submit" | "reset",
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 * }} CaseIconButtonProps
 */

/**
 * @typedef {{
 *   ref?: React.Ref<HTMLTextAreaElement>,
 *   rows?: string | number,
 *   "aria-label"?: string,
 *   placeholder?: string,
 * }} CaseFieldTextareaProps
 */

/**
 * @typedef {{
 *   status: string,
 *   roles: unknown[],
 *   channels: unknown[],
 *   users: Map<string, string>,
 * }} PickerNamesState
 */

/**
 * @typedef {{
 *   guildId: string,
 *   caseId: string,
 *   onRemoved?: () => void,
 *   onFilter?: (key: string, userId: string, name: string | null) => void,
 *   dialogLabel?: string,
 * }} CaseViewProps
 */

/**
 * @typedef {
 *   | { status: "loading" }
 *   | { status: "error", message: string }
 *   | {
 *       status: "ready",
 *       c: CaseData,
 *       canDelete: boolean,
 *       names: Record<string, DirectoryNameEntryWire>,
 *       history: readonly CaseHistoryItemWire[],
 *       files: readonly CaseEvidenceItemWire[],
 *       channels: readonly ServerChannelNameWire[],
 *     }
 * } CaseViewState
 */

/**
 * @typedef {{
 *   intent: { kind: "empty" } | { kind: "retained", body: { entry_id: string, text: string } },
 *   activity: "idle" | "submitting",
 * }} NoteSubmissionState
 */

/**
 * @typedef {
 *   | { rows: readonly string[], renderRow: (id: string, index: number) => React.ReactElement<{ "aria-rowindex"?: number }>, fallback?: undefined }
 *   | { fallback: React.ReactNode, rows?: undefined, renderRow?: undefined }
 * } CaseRowsState
 */

/**
 * @typedef {{
 *   run?: () => Promise<void>,
 *   cancel?: () => void,
 *   first?: () => void,
 *   next?: () => void,
 *   recovery?: () => void,
 * }} CaseListHandlers
 */

/**
 * @typedef {{
 *   ActionButton: React.ComponentType<CaseActionButtonProps>,
 *   FieldTextarea: React.ComponentType<CaseFieldTextareaProps>,
 *   IconButton: React.ComponentType<CaseIconButtonProps>,
 *   IdPicker: React.ComponentType<Record<string, unknown>>,
 *   api: <T = unknown>(path: string, method?: string, body?: unknown, signal?: AbortSignal) => Promise<T>,
 *   apiRead: <T = unknown>(path: string, signal?: AbortSignal) => Promise<T>,
 *   canManageServer: () => boolean,
 *   clearCaseLocation: (push?: boolean) => void,
 *   clearEdits: () => void,
 *   closeOverlay: () => void,
 *   confirmAction: (message: string, options?: { title?: string, confirmLabel?: string, destructive?: boolean }) => Promise<boolean>,
 *   downloadPrivate: (path: string, filename: string) => Promise<void>,
 *   fetchPrivate: (path: string) => Promise<Blob>,
 *   getGuildId: () => string,
 *   getGuildName: (guildId: string) => string | undefined,
 *   isPreview: () => boolean,
 *   isRestoringWorkspaceHistory: () => boolean,
 *   openEditor: (editor: React.ReactElement) => void,
 *   openMemberPage: (guildId: string, userId: string) => void,
 *   pageEnrollment: (path: string, method: string) => string | null | undefined,
 *   renderTab: () => void,
 *   runAfterLeave: (action: () => void) => boolean | Promise<boolean>,
 *   tabAllowed: (tab: string) => boolean,
 *   takePendingCase: () => { guildId: string, caseId: string } | null,
 *   toast: (message: string, kind?: string) => void,
 *   trackDraft: (event: React.FormEvent<HTMLDivElement>) => void,
 *   workspaceQuery: (destination?: URLSearchParams | null) => URLSearchParams,
 *   writeWorkspaceLocation: (query: URLSearchParams, push?: boolean) => void,
 * }} CasesDeps
 */

// The case-history contract admits at most this many entries per case, so one
// page of this size holds the whole history.
const CASE_HISTORY_MAX_ENTRIES = 64;

/**
 * @param {{ kind: "action" | "outcome", value: string | null | undefined }} props
 */
function CaseBadge({ kind, value }) {
  const known = caseEntry(kind === "action" ? CASE_ACTIONS : CASE_OUTCOMES, value);
  return h(
    Badge,
    { component: "span", className: `badge case-badge${known ? ` ${known.badge}` : ""}` },
    known ? h(Icon, { name: known.icon }) : null,
    known ? known.label : String(value || "Unknown").replaceAll("_", " "),
  );
}

/**
 * @param {{ items: readonly CaseTimelineItem[] }} props
 */
function CaseTimeline({ items }) {
  return h(
    "ol",
    { className: "case-timeline" },
    items.map((item) =>
      h(
        "li",
        { key: item.key },
        h("span", { className: "case-timeline-icon" }, h(Icon, { name: item.icon, intent: item.intent })),
        h(
          "div",
          { className: "case-timeline-body" },
          h("div", { className: "case-timeline-head" }, h("strong", {}, item.title), item.at ? h(CaseTime, { ms: item.at }) : null),
          item.detail ? h("p", {}, item.detail) : null,
          item.note ? h("p", { className: "case-note" }, item.note) : null,
          item.meta ? h("p", { className: "muted" }, item.meta) : null,
        ),
      ),
    ),
  );
}

/**
 * Bind Cases list tab and CaseView dialog to workspace runtime helpers.
 *
 * @param {CasesDeps} deps
 */
export function createCasesTab(deps) {
  const {
    ActionButton,
    FieldTextarea,
    IconButton,
    IdPicker,
    api,
    apiRead,
    canManageServer,
    clearCaseLocation,
    clearEdits,
    closeOverlay,
    confirmAction,
    downloadPrivate,
    fetchPrivate,
    getGuildId,
    getGuildName,
    isPreview,
    isRestoringWorkspaceHistory,
    openEditor,
    openMemberPage,
    pageEnrollment,
    renderTab,
    runAfterLeave,
    tabAllowed,
    takePendingCase,
    toast,
    trackDraft,
    workspaceQuery,
    writeWorkspaceLocation,
  } = deps;

  /**
   * Leave the case dialog for another view, asking first about an unsent note.
   *
   * @param {() => void} next
   */
  function leaveCaseView(next) {
    if (isRestoringWorkspaceHistory()) return;
    runAfterLeave(() => {
      closeOverlay();
      next();
    });
  }

  /**
   * @param {{
   *   role: "Subject" | "Moderator",
   *   id: string | null | undefined,
   *   names: Readonly<Record<string, DirectoryNameEntryWire>>,
   *   automatic?: boolean,
   *   guildId: string,
   *   onFilter?: (key: string, userId: string, name: string | null) => void,
   *   filterKey: string,
   *   redacted?: boolean,
   * }} props
   */
  function CasePersonCard({ role, id, names, automatic, guildId, onFilter, filterKey, redacted }) {
    if (redacted) {
      return h(
        "div",
        { className: "case-person-card" },
        h("span", { className: "case-avatar case-avatar-lg", "aria-hidden": "true" }, h(Icon, { name: "trash" })),
        h(
          "div",
          { className: "case-person-body" },
          h("span", { className: "case-role" }, role),
          h("strong", {}, "Removed on request"),
          h("span", { className: "muted" }, "A deletion request removed this person from the case."),
        ),
      );
    }
    if (!id) {
      return h(
        "div",
        { className: "case-person-card" },
        h("span", { className: "case-avatar case-avatar-lg", "aria-hidden": "true" }, h(Icon, { name: automatic ? "bot" : "users" })),
        h(
          "div",
          { className: "case-person-body" },
          h("span", { className: "case-role" }, role),
          h("strong", {}, automatic ? "jModGuard automod" : "Not recorded"),
          h("span", { className: "muted" }, automatic ? "Acted automatically; no moderator involved." : "Discord didn't report who did this."),
        ),
      );
    }
    const person = casePerson(id, names);
    return h(
      "div",
      { className: "case-person-card" },
      h(LetterAvatar, { name: person.name || "?", large: true }),
      h(
        "div",
        { className: "case-person-body" },
        h("span", { className: "case-role" }, role),
        h("strong", { className: "case-person-name" }, person.name || "Unknown member"),
        person.handle ? h("span", { className: "muted" }, `@${person.handle}`) : null,
        h(
          "span",
          { className: "case-id-line" },
          h("code", {}, id),
          h(IconButton, { action: "copy", label: `Copy ${role.toLowerCase()} ID ${id}`, onClick: () => navigator.clipboard.writeText(id) }),
        ),
        h(
          "span",
          { className: "case-person-links" },
          h(
            ActionButton,
            {
              type: "button",
              variant: "transparent",
              size: "sm",
              onClick: () => leaveCaseView(() => openMemberPage(guildId, id)),
            },
            "Member page",
          ),
          onFilter
            ? h(
                ActionButton,
                // Shows all of this member's cases: the link replaces any other list filters.
                { type: "button", variant: "transparent", size: "sm", onClick: () => leaveCaseView(() => onFilter(filterKey, id, person.name)) },
                role === "Subject" ? "Their other cases" : "Their other actions",
              )
            : null,
        ),
      ),
    );
  }

  /**
   * @param {{ guildId: string, caseId: string, item: CaseEvidenceItemWire }} props
   */
  function CaseEvidenceFile({ guildId, caseId, item }) {
    const [preview, setPreview] = useState(/** @type {string | null} */ (null));
    const path = `/api/guilds/${guildId}/cases/${caseId}/evidence/${item.id}`;
    useEffect(() => {
      if (!(Number(item.bytes) <= EVIDENCE_PREVIEW_BYTES) || typeof URL.createObjectURL !== "function") return undefined;
      /** @type {string | null} */
      let url = null;
      let live = true;
      fetchPrivate(path)
        .then(async (blob) => {
          const type = sniffImageType(new Uint8Array(await blob.slice(0, 12).arrayBuffer()));
          if (!live || !type) return;
          url = URL.createObjectURL(new Blob([blob], { type }));
          setPreview(url);
        })
        .catch(() => {});
      return () => {
        live = false;
        if (url) URL.revokeObjectURL(url);
      };
    }, [path]);
    return h(
      "figure",
      { className: "case-file" },
      preview
        ? h("img", { src: preview, alt: `Attachment ${item.attachment_id || item.id}` })
        : h("span", { className: "case-file-placeholder", "aria-hidden": "true" }, h(Icon, { name: "paperclip", intent: "neutral" })),
      h(
        "figcaption",
        { className: "case-file-meta" },
        h("span", {}, preview ? "Image" : "Attachment", item.bytes ? ` · ${evidenceSize(item.bytes)}` : ""),
        h(IconButton, { action: "download", label: `Download ${item.id}`, type: "button", onClick: () => downloadPrivate(path, item.id) }),
      ),
    );
  }

  /**
   * @param {{
   *   guildId: string,
   *   caseId: string,
   *   texts: readonly CaseTextEvidence[],
   *   files: readonly CaseEvidenceItemWire[],
   *   names: Readonly<Record<string, DirectoryNameEntryWire>>,
   *   channels: readonly ServerChannelNameWire[],
   * }} props
   */
  function CaseEvidence({ guildId, caseId, texts, files, names, channels }) {
    /** @param {string | null | undefined} id */
    const channelName = (id) => channels.find((channel) => channel.id === id)?.name;
    /** @param {string | null | undefined} id */
    const where = (id) => (channelName(id) ? `#${channelName(id)}` : id ? `channel ${id}` : "");
    /** @type {Map<string, CaseEvidenceItemWire[]>} */
    const byMessage = new Map();
    for (const file of files) {
      const group = byMessage.get(file.message_id);
      if (group) group.push(file);
      else byMessage.set(file.message_id, [file]);
    }
    /** @param {readonly CaseEvidenceItemWire[]} list */
    const fileList = (list) =>
      list.length ? h("div", { className: "case-files" }, list.map((item) => h(CaseEvidenceFile, { key: item.id, guildId, caseId, item }))) : null;
    const cards = texts.map((item, index) => {
      const author = casePerson(item.author_id, names);
      const attached = byMessage.get(item.message_id) || [];
      byMessage.delete(item.message_id);
      return h(
        "article",
        { className: "case-message", key: `text-${index}` },
        h(LetterAvatar, { name: author.name || "?", large: true }),
        h(
          "div",
          { className: "case-message-body" },
          h(
            "div",
            { className: "case-message-head" },
            h("strong", { title: item.author_id }, author.name || `User ${item.author_id}`),
            h("span", { className: "muted", title: item.channel_id }, `in ${where(item.channel_id)}`),
            h("small", { className: "muted" }, h(CaseTime, { ms: item.occurred_at_ms })),
          ),
          h("pre", { className: "case-message-text" }, item.text),
          fileList(attached),
        ),
      );
    });
    for (const [messageId, list] of byMessage) {
      const firstFile = list[0];
      cards.push(
        h(
          "article",
          { className: "case-message", key: `files-${messageId}` },
          h("span", { className: "case-avatar case-avatar-lg", "aria-hidden": "true" }, h(Icon, { name: "paperclip" })),
          h(
            "div",
            { className: "case-message-body" },
            h("div", { className: "case-message-head" }, h("strong", {}, "Saved attachments"), h("span", { className: "muted", title: firstFile?.channel_id }, `in ${where(firstFile?.channel_id)}`)),
            fileList(list),
          ),
        ),
      );
    }
    return cards.length ? cards : h("p", { className: "muted" }, "No private evidence was saved for this case.");
  }

  /**
   * @param {string} base
   * @param {AbortSignal} [signal]
   */
  async function loadCaseHistory(base, signal) {
    /** @type {CaseHistoryResponseWire | null | undefined} */
    const page = await api(`${base}/history?limit=${CASE_HISTORY_MAX_ENTRIES}&after=0`, "GET", null, signal);
    return { entries: page?.history || [], names: page?.names || {} };
  }

  /**
   * The case file dialog (#624). Opens at once and reads the case, its history,
   * and its evidence together. Evidence channel names can arrive after rendering.
   *
   * @param {CaseViewProps} props
   */
  function CaseView({ guildId, caseId, onRemoved, onFilter }) {
    const base = `/api/guilds/${guildId}/cases/${caseId}`;
    const [attempt, setAttempt] = useState(0);
    const [view, setView] = useState(/** @type {CaseViewState} */ ({ status: "loading" }));
    /** @type {React.MutableRefObject<HTMLTextAreaElement | null>} */
    const noteRef = useRef(null);
    /** @type {NoteSubmissionState} */
    const note = useRef(/** @type {NoteSubmissionState} */ ({ intent: { kind: "empty" }, activity: "idle" })).current;
    useEffect(() => {
      const controller = new AbortController();
      const enrollment = pageEnrollment(base, "POST");
      const canReadChannelNames = () =>
        getGuildId() === guildId && pageEnrollment(base, "POST") === enrollment && tabAllowed("settings");
      let timedOut = false;
      let timer = setTimeout(() => {
        timedOut = true;
        controller.abort();
      }, 30000);
      setView({ status: "loading" });
      Promise.all([
        /** @type {Promise<CaseDetailResponseWire | null>} */ (apiRead(base, controller.signal)),
        loadCaseHistory(base, controller.signal),
        /** @type {Promise<CaseEvidenceListResponseWire | null>} */ (apiRead(`${base}/evidence`, controller.signal)),
      ]).then(
        ([payload, history, evidence]) => {
          clearTimeout(timer);
          if (controller.signal.aborted) return;
          const c = /** @type {CaseData} */ (payload?.case || {});
          const files = Array.isArray(evidence?.evidence) ? evidence.evidence : [];
          setView({
            status: "ready",
            c,
            canDelete: !!payload?.can_delete,
            names: { ...(payload?.names || {}), ...history.names },
            history: history.entries,
            files,
            channels: [],
          });
          const texts = c.evidence && typeof c.evidence === "object" && Array.isArray(c.evidence.text) ? c.evidence.text : [];
          if (!canReadChannelNames() || !(texts.some((item) => item.channel_id) || files.some((item) => item.channel_id))) return;
          timer = setTimeout(() => controller.abort(), 30000);
          return /** @type {Promise<ServerNamesResponseWire | null>} */ (apiRead(`/api/guilds/${guildId}/server-names`, controller.signal)).then(
            (data) => {
              if (controller.signal.aborted || !canReadChannelNames() || !Array.isArray(data?.channels)) return;
              const channels = data.channels;
              setView((/** @type {CaseViewState} */ current) => (current.status === "ready" ? { ...current, channels } : current));
            },
            () => {},
          );
        },
        (error) => {
          if (controller.signal.aborted && !timedOut) return;
          const message = timedOut ? "Request timed out." : error instanceof Error ? error.message : String(error);
          setView({ status: "error", message });
        },
      ).finally(() => clearTimeout(timer));
      return () => {
        clearTimeout(timer);
        controller.abort();
      };
    }, [base, attempt]);
    const short = caseId.slice(0, 8);
    const shellProps = {
      className: "case-view",
      headerClassName: "case-header",
      title: `Case ${short}`,
      titleProps: { title: caseId },
      titleExtra: h(IconButton, { action: "copy", label: `Copy case ID ${caseId}`, onClick: () => navigator.clipboard.writeText(caseId) }),
      closeLabel: "Close case",
      bodyClassName: "case-view-body",
      headerSub: view.status === "ready"
        ? h(
            "div",
            { className: "case-tags" },
            h(CaseBadge, { kind: "action", value: view.c.action }),
            h(CaseBadge, { kind: "outcome", value: view.c.outcome }),
            h("span", { className: "muted" }, h(CaseTime, { ms: view.c.occurred_at_ms })),
            h(Badge, { component: "span", className: "badge" }, getGuildName(guildId) || "This server"),
          )
        : null,
    };
    if (view.status !== "ready") {
      return h(
        ModalDialogShell,
        { ...shellProps, "aria-busy": view.status === "loading" },
        view.status === "loading"
          ? h("p", { className: "case-loading", role: "status", "aria-live": "polite" }, "Loading case…")
          : h(
              "div",
              { className: "case-error", role: "alert" },
              h("p", { className: "err" }, `Could not load this case: ${view.message}`),
              h(ActionButton, { type: "button", size: "sm", onClick: () => setAttempt((n) => n + 1) }, "Try again"),
            ),
      );
    }
    const { c, names } = view;
    const automatic = caseAutomatic(c.actor_id, caseSourceKind(c.source));
    /** @type {Array<{ rule_id: string, description: string }>} */
    const policies = [];
    for (const item of view.history) {
      if (item.entry?.body && "policy" in item.entry.body && item.entry.body.policy) {
        policies.push(item.entry.body.policy);
      }
    }
    const texts = c.evidence && typeof c.evidence === "object" && Array.isArray(c.evidence.text) ? c.evidence.text : [];
    const addNote = async () => {
      if (note.activity === "submitting") return;
      const textarea = noteRef.current;
      const text = textarea ? textarea.value.trim() : "";
      if (!text) throw new Error("Write a note first.");
      if (note.intent.kind === "empty" || note.intent.body.text !== text) {
        note.intent = { kind: "retained", body: { entry_id: crypto.randomUUID().replaceAll("-", ""), text } };
      }
      note.activity = "submitting";
      try {
        await api(`${base}/history`, "POST", note.intent.body);
        note.intent = { kind: "empty" };
        if (textarea) textarea.value = "";
        clearEdits();
        try {
          const history = await loadCaseHistory(base);
          setView((/** @type {CaseViewState} */ current) => (current.status === "ready" ? { ...current, history: history.entries, names: { ...current.names, ...history.names } } : current));
          toast("Note added", "success");
        } catch (_) {
          // The note is saved; only the timeline refresh failed.
          toast("Note added. Reopen the case to see it in the timeline.", "success");
        }
      } finally {
        note.activity = "idle";
      }
    };
    const remove = async () => {
      if (
        !(await confirmAction("Remove this case record? This does not undo the Discord action.", {
          title: "Remove case record",
          confirmLabel: "Remove record",
          destructive: true,
        }))
      )
        return;
      /** @type {RemoveCaseResponseWire | null | undefined} */
      const result = await api(base, "DELETE");
      clearCaseLocation();
      closeOverlay();
      toast(
        caseCleanupState(result?.cleanup_pending) === "pending"
          ? "Case record removed. Cleanup is pending. Use Removed records / retry cleanup."
          : "Case record removed",
        "success",
      );
      onRemoved?.();
    };
    const footer = !isPreview() && (canManageServer() || view.canDelete)
      ? h(
          React.Fragment,
          null,
          canManageServer()
            ? h(
                "div",
                { className: "case-note-form" },
                h(FieldTextarea, {
                  ref: noteRef,
                  rows: "2",
                  "aria-label": "Note",
                  placeholder: "Add a note for other moderators. Discord isn't changed.",
                }),
                h(ActionButton, { variant: "filled", size: "sm", type: "button", onClick: addNote }, "Add note"),
              )
            : null,
          view.canDelete
            ? h(
                ActionButton,
                {
                  type: "button",
                  size: "sm",
                  className: "case-remove",
                  title: "Deletes jModGuard's private record only. Discord isn't changed.",
                  onClick: remove,
                },
                h(Icon, { name: ACTION_ICONS.remove.icon, intent: ACTION_ICONS.remove.intent }),
                "Remove case record",
              )
            : null,
        )
      : null;
    return h(
      ModalDialogShell,
      { ...shellProps, onInput: trackDraft, footerClassName: "case-actions", footer },
      h(
        "section",
        { className: "case-section", "aria-label": "Who" },
        h("h3", {}, "Who"),
        h(
          "div",
          { className: "case-who" },
          h(CasePersonCard, { role: "Subject", id: c.subject_id, names, guildId, onFilter, filterKey: "subject", redacted: c.redacted?.subject }),
          h(CasePersonCard, { role: "Moderator", id: c.actor_id, names, automatic, guildId, onFilter, filterKey: "actor", redacted: c.redacted?.actor }),
        ),
      ),
      h(
        "section",
        { className: "case-section", "aria-label": "Why" },
        h("h3", {}, "Why"),
        c.reason ? h("p", { className: "case-reason" }, c.reason) : h("p", { className: "muted" }, "No reason recorded."),
        automatic ? h("p", { className: "muted" }, "Automatic action: jModGuard automod acted on its own.") : null,
        ...policies.map((policy, index) =>
          h("p", { key: `policy-${index}`, className: "muted" }, `Rule: ${policy.description || policy.rule_id}`),
        ),
      ),
      h("section", { className: "case-section", "aria-label": "Timeline" }, h("h3", {}, "Timeline"), h(CaseTimeline, { items: caseTimeline(c, view.history, names) })),
      h(
        "section",
        { className: "case-section", "aria-label": "Evidence" },
        h("h3", {}, "Evidence"),
        h(CaseEvidence, { guildId, caseId, texts, files: view.files, names, channels: view.channels }),
      ),
    );
  }

  /** @param {CaseViewProps} props */
  function openCaseView(props) {
    openEditor(h(CaseView, { ...props, dialogLabel: `Case ${props.caseId.slice(0, 8)}`, key: `${props.guildId}:${props.caseId}:${Date.now()}` }));
  }

  function tabCases() {
    const guildId = getGuildId();
    /** @type {React.MutableRefObject<CaseListHandlers>} */
    const handlers = useRef({});
    const [rows, setRows] = useState(/** @type {CaseRowsState | null} */ (null));
    const [loading, setLoading] = useState(true);
    const [progress, setProgress] = useState(/** @type {number | null} */ (null));
    const [total, setTotal] = useState(/** @type {number | null} */ (null));
    const [pagination, setPagination] = useState({ first: true, next: true });
    const [canDelete, setCanDelete] = useState(false);
    const [removedView, setRemovedView] = useState(false);
    const controls = useListControls(CASE_LIST, guildId, () => handlers.current.first?.());
    const [pickerNames, setPickerNames] = useState(
      /** @type {() => PickerNamesState} */ (() => ({ status: "loaded", roles: [], channels: [], users: new Map() })),
    );
    /**
     * @param {string} id
     * @param {string} name
     */
    const rememberUser = (id, name) =>
      setPickerNames((current) => ({ ...current, users: new Map(current.users).set(id, name) }));
    const [handoff] = useState(() => takePendingCase());
    useEffect(() => {
      let lifecycle = "active";
      let request = 0;
      /** @type {AbortController | undefined} */
      let listController;
      let after = "";
      let listMode = "live";
      let nextAfter = "";
      /** @param {string} id */
      const open = (id) => openCaseView({
        guildId,
        caseId: id,
        onRemoved: () => renderTab(),
        onFilter: (key, userId, name) => {
          clearCaseLocation(true);
          if (name) rememberUser(userId, name);
          controls.replaceFilters({ [key]: userId });
        },
      });
      /** @param {string} id */
      const selectCase = (id) => {
        if (isRestoringWorkspaceHistory()) return;
        runAfterLeave(() => {
          const destination = caseListQuery(guildId, id);
          if (destination) writeWorkspaceLocation(workspaceQuery(destination), true);
          open(id);
        });
      };
      const run = async () => {
        const current = ++request;
        listController?.abort();
        const controller = new AbortController();
        listController = controller;
        const size = listMode === "live" ? controls.pageSize() : 50;
        setLoading(true);
        setProgress(listLoadProgress(size));
        setTotal(null);
        setPagination({ next: true, first: true });
        try {
          const query = listMode === "live" ? controls.query() : new URLSearchParams();
          query.set("removed", String(listMode === "removed"));
          if (after) query.set("after", after);
          const payload = /** @type {CaseListResponseWire} */ (/** @type {unknown} */ (await readListPage({
            read: apiRead,
            path: `/api/guilds/${guildId}/cases`,
            query,
            collection: "cases",
            size,
            signal: controller.signal,
            onProgress: setProgress,
          })));
          if (lifecycle === "disposed" || current !== request || getGuildId() !== guildId) return;
          setCanDelete(!!payload.can_delete);
          const ids = payload.cases;
          const names = payload.names;
          if (Object.keys(names).length) {
            setPickerNames((value) => {
              const users = new Map(value.users);
              for (const [id, person] of Object.entries(names)) users.set(id, person.display_name);
              return { ...value, users };
            });
          }
          nextAfter = payload.next_cursor || "";
          setPagination({ next: !nextAfter, first: !after });
          setTotal(payload.total ?? null);
          if (!ids.length) {
            setRows({
              fallback: listMode === "removed"
                ? h(Table.Tr, null, h(Table.Td, { colSpan: 6, className: "muted" }, "No more removed records."))
                : h(ListEmptyRow, {
                    controls,
                    colSpan: 6,
                    empty: "No selected cases on this page.",
                    filtered: "No cases match these filters.",
                  }),
            });
            return;
          }
          /** @type {(id: string) => React.ReactElement<{ "aria-rowindex"?: number }>} */
          const renderRow = listMode === "removed"
            ? (id) => h(
                  Table.Tr,
                  { key: id },
                  h(Table.Td, {}, id),
                  h(
                    Table.Td,
                    { colSpan: 5 },
                    !isPreview() && h(
                      IconButton,
                      {
                        action: "retry",
                        label: "Retry cleanup",
                        onClick: async () => {
                          /** @type {RemoveCaseResponseWire} */
                          const result = await api(`/api/guilds/${guildId}/cases/${id}`, "DELETE");
                          toast(
                            caseCleanupState(result.cleanup_pending) === "pending"
                              ? "Cleanup is pending. Retry when storage is available."
                              : "Live record cleanup complete. This does not delete backup copies.",
                            "success",
                          );
                        },
                      },
                    ),
                  ),
                )
            : (id) => {
              const c = payload.summaries?.[id];
              return h(
                Table.Tr,
                {
                  key: id,
                  className: "case-row",
                  // The whole row opens the case; its own controls keep their action.
                  onClick: (/** @type {React.MouseEvent<HTMLTableRowElement>} */ event) => {
                    if (event.target instanceof Element && !event.target.closest("button, a, input, select, textarea")) selectCase(id);
                  },
                },
                h(
                  Table.Td,
                  {},
                  h("span", { className: "mono", title: id }, id.slice(0, 8)),
                  " ",
                  h(IconButton, { action: "view", label: `Open case ${id}`, onClick: () => selectCase(id) }),
                ),
                h(Table.Td, {}, c ? h(CaseBadge, { kind: "action", value: c.action }) : "Summary unavailable"),
                h(Table.Td, {}, c?.outcome ? h(CaseBadge, { kind: "outcome", value: c.outcome }) : ""),
                h(Table.Td, {}, c?.subject_redacted ? h("span", { className: "muted" }, "Removed on request") : c?.subject_id ? h(CasePersonCell, { id: String(c.subject_id), names }) : ""),
                h(Table.Td, {}, c ? h(CasePersonCell, { id: c.actor_id ? String(c.actor_id) : null, names, empty: c.actor_redacted ? "Removed on request" : caseAutomatic(c.actor_id, c.source_kind) ? "jModGuard automod" : "Not recorded" }) : ""),
                h(Table.Td, { className: "muted" }, c?.occurred_at_ms ? h(CaseTime, { ms: c.occurred_at_ms }) : ""),
              );
            };
          setRows({ rows: ids, renderRow });
        } catch (e) {
          if (lifecycle === "disposed" || current !== request || getGuildId() !== guildId) return;
          setPagination({ first: !after, next: true });
          const message = e instanceof Error ? e.message : String(e);
          setRows({
            fallback: h(
              Table.Tr,
              {},
              h(
                Table.Td,
                { colSpan: 6, className: "err", role: "alert" },
                "Could not load cases: " + message,
              ),
            ),
          });
        } finally {
          if (lifecycle === "active" && current === request && getGuildId() === guildId) {
            setLoading(false);
            setProgress(null);
          }
        }
      };
      handlers.current = {
        run,
        cancel: () => {
          ++request;
          listController?.abort();
          setLoading(false);
          setProgress(null);
          setPagination({ first: !after, next: true });
          setRows({
            fallback: h(Table.Tr, null, h(Table.Td, { colSpan: 6, role: "status" }, "Loading canceled. Refresh to try again.")),
          });
        },
        first: () => {
          after = "";
          run();
        },
        next: () => {
          if (nextAfter) {
            after = nextAfter;
            run();
          }
        },
        recovery: () => {
          listMode = listMode === "removed" ? "live" : "removed";
          setRemovedView(listMode === "removed");
          after = "";
          run();
        },
      };
      run();
      if (handoff?.guildId === guildId) open(handoff.caseId);
      return () => {
        lifecycle = "disposed";
        listController?.abort();
        ++request;
      };
    }, [guildId, handoff]);
    return h(
      "div",
      null,
      pageHeader(
        "Cases",
        "Moderation cases for this server. Select a case to open its file.",
        h(ActionButton, { variant: "default", size: "sm", onClick: () => handlers.current.run?.() }, "Refresh"),
        h(
          ActionButton,
          {
            variant: "default",
            size: "sm",
            style: { display: canDelete ? "" : "none" },
            onClick: () => handlers.current.recovery?.(),
          },
          removedView ? "Back to cases" : "Removed records / retry cleanup",
        ),
      ),
      h(GoodToKnow, {
        items: [
          "Only moderation details are kept, never ordinary messages.",
          "Removing a record doesn't undo the ban, kick, timeout or warning in Discord.",
          "Removed records can retry cleanup. Their private content stays deleted.",
        ],
      }),
      h(
        SentinelCard,
        { component: "section", className: "sf-data-card" },
        h(
          "div",
          { className: "sf-card-body" },
          removedView ? null : h(ListControls, {
            controls,
            UserPicker: IdPicker,
            userPickerProps: { names: pickerNames, rememberUser, memberStatus: "all" },
          }),
          h(
            "div",
            { className: "row" },
            h(
              ActionButton,
              { variant: "default", size: "sm", disabled: pagination.first, onClick: () => handlers.current.first?.() },
              "First page",
            ),
            h(
              ActionButton,
              { variant: "default", size: "sm", disabled: pagination.next, onClick: () => handlers.current.next?.() },
              "Next page",
            ),
            typeof total === "number" && Number.isInteger(total)
              ? h("span", { className: "muted", role: "status" }, `${total.toLocaleString()} matching cases`)
              : null,
          ),
          progress !== null ? h(ListLoadProgress, { loaded: progress, onCancel: () => handlers.current.cancel?.() }) : null,
          rows === null
            ? h("p", { className: "muted", role: "status", "aria-live": "polite" }, "Loading cases…")
            : renderPagedTable({
                headings: CASE_LIST.columns.map((column) =>
                  removedView ? column.label : h(ListSortHeading, { key: column.key, column, controls })),
                className: "case-table",
                rows: loading ? null : rows.rows,
                renderRow: rows.renderRow ?? (() => h(Table.Tr, null)),
                fallback: loading
                  ? h(Table.Tr, null, h(Table.Td, { colSpan: 6, role: "status" }, "Loading cases…"))
                  : rows.fallback,
              }),
        ),
      ),
    );
  }

  return { CaseView, tabCases };
}
