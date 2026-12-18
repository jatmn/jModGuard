import { createState, useStore } from "./state.js";
import { Appearance, useAppearance, WebuiTheme } from "./appearance.js";
import {
  API_WARMUP_BUDGET_MS,
  ORIGIN_REACHABILITY_BUDGET_MS,
  apiBase,
  apiError,
  apiErrorRetryAfterMs,
  apiUrl,
  authUrl,
  botActionPhase,
  canonicalSaveBody,
  isApiWarmup,
  isOriginStarting,
  isUnauthenticated,
  originGaveUpMessage,
  pageEnrollmentFor,
  parseRetryAfterMs,
  saveFailureState,
} from "./api-client.js";
import { formatMemberDirectoryBadge } from "./members-model.js";
import { GUILD_ACCESS_RANK, MANAGED_SERVER_STATUS } from "./enrollment-model.js";
import {
  WORKSPACE_FIELDS,
  WORKSPACE_HUBS,
  WORKSPACE_STATE_FIELDS,
  actionCanCancelFor,
  actionIsLogChannel,
  actionReconcileDelays,
  hubForTab,
  isGuildTab,
  quickRuleState,
  setupProgress,
  tabAccess,
  workspaceNavigation,
  workspaceRoleBadgeFor,
  workspaceStatusFor,
} from "./workspace-model.js";
import { applyConfigMutationPatch, applySpamListPatch } from "./config-patch.js";
import {
  READ_REFRESH_MS,
  createReadCache,
  readAccessFailed,
  setSessionItemWithReadCacheFallback,
  validDisplayRead,
  waitForReadVisibility,
} from "./read-cache.js";
import { WORKSPACE_LISTS } from "./workspace-lists.js";
import {
  flushPendingListSearch, listLinkKeys, listPageSize, listLoadProgress, readListLocation, readListPage, workspaceHref,
} from "./list-controls.js";
import { ACTION_ICONS, Icon, NAV_ICONS } from "./icons.js";
import { noAutofill } from "./no-autofill.js";
import { createCasesTab } from "./cases-ui.js";
import { createCommandsTab } from "./commands-ui.js";
import { createDashboardTabs } from "./dashboard-ui.js";
import { createDeletionTabs } from "./deletions-ui.js";
import { createEnrollmentTabs } from "./enrollment-ui.js";
import { createIdPicker, ruleNamesHint } from "./id-picker-ui.js";
import { createMembersTab } from "./members-ui.js";
import { createModerationListTabs } from "./moderation-lists-ui.js";
import { createOwnerOpsTabs } from "./owner-ops-ui.js";
import {
  EditorSection,
  RuleEditorHeader,
  RuleSummary,
  createRulesTab,
} from "./rules-ui.js";
import { createSettingsTab } from "./settings-ui.js";
import { createSpamListTabs } from "./spam-lists-ui.js";
import { createTemplatesAndLogsTabs } from "./templates-and-logs-ui.js";
import {
  BusyContext,
  DraftGroup,
  FieldId,
  ListCard,
  SentinelCard,
  ServerEnrollmentMarker,
  ServerIcon,
  afterAllowed,
  emptyPanel,
} from "./ui-primitives.js";
import React, { useState, useEffect, useLayoutEffect, useRef, useSyncExternalStore, useContext } from "react";
import { flushSync } from "react-dom";
import { createRoot } from "react-dom/client";
import { ActionIcon, Badge, Box, Button, FocusTrap, Modal, NativeSelect, TextInput, Textarea, UnstyledButton, notifications } from "../tools/webui/mantine.js";

const h = React.createElement;
// Activity and edits are independent: an in-flight save may retain other drafts.
/** @typedef {"idle" | "busy"} EditorActivity */
/** @typedef {"clean" | "dirty"} EditorEdits */
/**
 * @typedef {import("./api-types.d.ts").BotActionRecord} BotActionRecord
 * @typedef {import("./api-types.d.ts").CommandConfigRowWire} CommandConfigRowWire
 * @typedef {import("./api-types.d.ts").GuildConfigResponseWire} GuildConfigResponseWire
 * @typedef {import("./api-types.d.ts").LogChannelConfigRowWire} LogChannelConfigRowWire
 * @typedef {import("./api-types.d.ts").LogChannelDetailResponseWire} LogChannelDetailResponseWire
 * @typedef {import("./api-types.d.ts").LogFilterWire} LogFilterWire
 * @typedef {import("./api-types.d.ts").LogoutResponseWire} LogoutResponseWire
 * @typedef {import("./api-types.d.ts").ManagedServerStatus} ManagedServerStatus
 * @typedef {import("./api-types.d.ts").MeGuildAccess} MeGuildAccess
 * @typedef {import("./api-types.d.ts").MeResponseWire} MeResponseWire
 * @typedef {import("./api-types.d.ts").PreviewLaunchResponseWire} PreviewLaunchResponseWire
 * @typedef {import("./list-controls.js").ListPageSizeValue} ListPageSize
 * @typedef {number} ListProgressValue
 */
/**
 * @typedef {{
 *   readonly value: unknown,
 *   readonly group?: string | null,
 *   readonly error?: string,
 * }} DraftEntry
 */
/**
 * @typedef {{
 *   readonly guildId: string | null,
 *   readonly tab: string | null,
 *   readonly drafts: Record<string, DraftEntry>,
 *   readonly enrollmentId: string | null | undefined,
 * }} PendingDraftsState
 */
/**
 * @typedef {{
 *   readonly guildId: string,
 *   readonly id: string,
 * }} CopySourceState
 */
/**
 * @typedef {{
 *   view: "startup-view" | "login-view" | "main-view",
 *   startupStatus: string,
 *   previewAvailability: "unchecked" | "unavailable",
 *   contentRevision: number,
 *   editor: React.ReactElement | null,
 *   modalToast: { message: string, seq: number },
 *   activity: EditorActivity,
 *   edits: EditorEdits,
 *   copySource: CopySourceState | null,
 *   drafts: Record<string, DraftEntry>,
 *   draftBaselines: Record<string, unknown>,
 *   pendingDrafts: PendingDraftsState | null,
 * }} AppUiSnapshot
 */
/**
 * @typedef {{
 *   title: string,
 *   message: string,
 *   confirmLabel: string,
 *   cancelLabel: string,
 *   destructive: boolean,
 * }} ConfirmDialogState
 */
/**
 * @typedef {{
 *   title?: string,
 *   confirmLabel?: string,
 *   cancelLabel?: string,
 *   destructive?: boolean,
 * }} ConfirmActionOptions
 */
/**
 * @typedef {{
 *   readonly id: string,
 *   readonly name: string,
 *   readonly icon: string | null,
 *   readonly enrolled?: boolean,
 *   readonly enrollment_status?: ManagedServerStatus,
 *   readonly manage?: boolean,
 *   readonly access?: MeGuildAccess,
 *   readonly can_ban_members?: boolean,
 *   readonly can_delete_cases?: boolean,
 *   readonly can_handle_deletions?: boolean,
 * }} WorkspaceGuild
 */
/**
 * @typedef {{
 *   id: string,
 *   state: string,
 *   previous: { effective: string | null, guild_override: string | null },
 * }} PendingLogChannelState
 */
/**
 * @typedef {Omit<LogChannelConfigRowWire, "effective" | "guild_override" | "ignore"> & {
 *   effective: string | null,
 *   guild_override: string | null,
 *   ignore: LogFilterWire,
 *   pending_action?: PendingLogChannelState | null,
 * }} MutableLogChannelRow
 */
/**
 * @typedef {Omit<GuildConfigResponseWire, "log_channels"> & {
 *   log_channels: MutableLogChannelRow[],
 * }} WorkspaceConfig
 */
/**
 * @typedef {{
 *   me: MeResponseWire | null,
 *   guilds: WorkspaceGuild[],
 *   guildId: string | null,
 *   config: WorkspaceConfig | null,
 *   tab: string | null,
 *   configRead: { activity: "idle" | "loading", error: string | null, errorCode?: string | null },
 * }} AppState
 */
/**
 * @typedef {{
 *   view: AppUiSnapshot["view"],
 *   startupStatus: string,
 *   previewAvailability: AppUiSnapshot["previewAvailability"],
 *   contentRevision: number,
 *   editor: React.ReactElement | null,
 *   activity: EditorActivity,
 *   edits: EditorEdits,
 *   me: MeResponseWire | null,
 *   guilds: WorkspaceGuild[],
 *   guildId: string | null,
 *   config: WorkspaceConfig | null,
 *   tab: string | null,
 *   configRead: AppState["configRead"],
 * }} WorkspaceSnapshot
 */
/**
 * @typedef {{
 *   guildId: string | null,
 *   enrollmentId: string | null,
 *   rules: { query: string, modeFilter: "all" | "on" | "dry" | "off", selectedId: string | null },
 *   commands: { query: string, category: string, selectedName: string | null },
 *   logs: { event: string },
 * }} WorkbenchViewState
 */
/**
 * @typedef {Error & {
 *   status?: number,
 *   code?: string | null,
 *   retryAfterMs?: number,
 *   saveLookup?: boolean,
 * }} AppApiError
 */
/**
 * @typedef {{
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 *   savedFields?: readonly string[],
 *   disabled?: boolean,
 *   component?: React.ElementType,
 *   children?: React.ReactNode,
 *   [key: string]: unknown,
 * }} ActionButtonProps
 */
/**
 * @typedef {{
 *   action: keyof typeof ACTION_ICONS,
 *   label: string,
 *   variant?: string,
 *   size?: string,
 *   [key: string]: unknown,
 * }} IconButtonProps
 */
/**
 * @typedef {{
 *   draftKey?: string,
 *   defaultValue?: string | number | readonly string[],
 *   disabled?: boolean,
 *   onChange?: (event: never) => void,
 *   [key: string]: unknown,
 * }} DraftControlProps
 */

const ui = createState(/** @type {AppUiSnapshot} */ ({
  view: "startup-view",
  startupStatus: "Waiting for the API to finish starting…",
  previewAvailability: "unchecked",
  contentRevision: 0,
  editor: null,
  modalToast: { message: "", seq: 0 },
  activity: "idle",
  edits: "clean",
  copySource: null,
  drafts: {},
  // Saved values that replace a draft control's default; cleared with drafts.
  draftBaselines: {},
  pendingDrafts: null,
}));
const confirmUi = createState(/** @type {{ dialog: ConfirmDialogState | null }} */ ({ dialog: null }));
/** @type {((accepted: boolean) => void) | null} */
let pendingConfirm = null;
let leaveDiscardSeq = 0;
/** @param {boolean} accepted */
function resolveConfirm(accepted) {
  const current = pendingConfirm;
  pendingConfirm = null;
  confirmUi.set({ dialog: null });
  current?.(Boolean(accepted));
}
/**
 * @param {string} message
 * @param {ConfirmActionOptions} [options]
 * @returns {Promise<boolean>}
 */
function confirmAction(message, options = {}) {
  if (pendingConfirm) return Promise.resolve(false);
  return new Promise((resolve) => {
    pendingConfirm = resolve;
    confirmUi.set({
      dialog: {
        title: options.title || "Confirm action",
        message: String(message),
        confirmLabel: options.confirmLabel || "Confirm",
        cancelLabel: options.cancelLabel || "Cancel",
        destructive: Boolean(options.destructive),
      },
    });
  });
}
function confirmLeave() {
  return confirmAction("Discard unsaved changes?", {
    title: "Discard unsaved changes",
    confirmLabel: "Discard changes",
    cancelLabel: "Keep editing",
    destructive: true,
  }).then((accepted) => {
    if (accepted) leaveDiscardSeq += 1;
    return accepted;
  });
}
/**
 * @param {() => unknown} action
 * @returns {boolean | Promise<boolean>}
 */
function runAfterLeave(action) {
  if (ui.getSnapshot().activity === "busy") return false;
  if (ui.getSnapshot().edits !== "dirty") {
    action();
    return true;
  }
  return afterAllowed(confirmLeave(), action);
}
function ConfirmDialog() {
  const dialog = useStore(confirmUi, (snapshot) => snapshot.dialog);
  const contentRef = useRef(/** @type {HTMLDivElement | null} */ (null));
  useEffect(() => {
    if (!dialog) return undefined;
    const reveal = () => {
      const rootEl = contentRef.current;
      const target = rootEl?.querySelector("[data-autofocus='true']") || rootEl?.querySelector("[data-confirm-cancel='true']");
      if (target && typeof target.scrollIntoView === "function") {
        target.scrollIntoView({ block: "nearest" });
      }
    };
    if (typeof window.requestAnimationFrame !== "function") {
      reveal();
      return undefined;
    }
    const frame = window.requestAnimationFrame(reveal);
    return () => window.cancelAnimationFrame?.(frame);
  }, [dialog]);
  return h(
    Modal.Root,
    {
      opened: Boolean(dialog),
      onClose: () => resolveConfirm(false),
      centered: true,
      radius: "md",
      size: "28rem",
      zIndex: 350,
      yOffset: "var(--dialog-gutter)",
      xOffset: "var(--dialog-gutter)",
      transitionProps: { duration: 0 },
      classNames: { content: "sf-confirm-dialog" },
    },
    h(Modal.Overlay, { color: "var(--overlay)", backgroundOpacity: 1 }),
    h(
      Modal.Content,
      /** @type {import("@mantine/core").ModalContentProps & { ref?: React.Ref<HTMLDivElement>, "data-confirm-dialog"?: string }} */ ({
        ref: contentRef,
        "data-confirm-dialog": "true",
      }),
      h(
        Modal.Header,
        { className: "sf-confirm-header" },
        h(Modal.Title, { className: "sf-confirm-title" }, dialog?.title || "Confirm action"),
        h(Modal.CloseButton, { "aria-label": "Close confirmation" }),
      ),
      h(
        Modal.Body,
        { className: "sf-confirm-body" },
        h("p", { className: "sf-confirm-message" }, dialog?.message || ""),
      ),
      h(
        "footer",
        { className: "sf-confirm-footer" },
        h(
          Button,
          {
            type: "button",
            variant: "default",
            size: "sm",
            "data-confirm-cancel": "true",
            "data-autofocus": dialog?.destructive ? "true" : undefined,
            onClick: () => resolveConfirm(false),
          },
          dialog?.cancelLabel || "Cancel",
        ),
        h(
          Button,
          {
            type: "button",
            variant: "filled",
            color: dialog?.destructive ? "red" : undefined,
            size: "sm",
            "data-confirm-accept": "true",
            "data-autofocus": !dialog?.destructive ? "true" : undefined,
            onClick: () => resolveConfirm(true),
          },
          dialog?.confirmLabel || "Confirm",
        ),
      ),
    ),
  );
}
const appMount = document.getElementById("app");
if (!appMount) throw new Error("Missing #app mount container");
const root = createRoot(appMount);

// The shared busy policy belongs to the application; React owns the controls.
/** @param {ActionButtonProps} props */
function ActionButton({ onClick, savedFields, disabled, component = Button, ...props }) {
  const working = useContext(BusyContext);
  const group = useContext(DraftGroup);
  return h(component, {
    ...props,
    disabled: working || disabled,
    onClick: onClick && ((/** @type {React.MouseEvent<HTMLButtonElement>} */ event) => handleEvent(onClick, event, savedFields, group)),
  });
}

// Row and record actions are compact icon buttons (#582, #588): the shared icon set in
// frontend/icons.js gives each action one icon and one fixed color, sized by the
// .mantine-ActionIcon-root rules in frontend/style.css. The accessible name and hover
// tooltip come from the label, and ActionButton keeps the shared busy/disabled path.
/** @param {IconButtonProps} props */
function IconButton({ action, label, variant = "default", size = "sm", ...props }) {
  const { icon, intent } = ACTION_ICONS[action];
  return h(
    ActionButton,
    { component: ActionIcon, variant, size, "aria-label": label, title: label, ...props },
    h(Icon, { name: icon, intent }),
  );
}
const subscribeWithoutDraft = () => () => {};
/**
 * @param {Pick<AppUiSnapshot, "draftBaselines">} snapshot
 * @param {string} key
 * @param {unknown} fallback
 * @param {boolean} [multiline]
 */
function draftBaseline(snapshot, key, fallback, multiline) {
  const baseline = String(snapshot.draftBaselines[key] ?? fallback ?? "");
  // The DOM exposes textarea values with LF line endings.
  return multiline ? baseline.replace(/\r\n?/g, "\n") : baseline;
}
/**
 * @param {DraftControlProps} controlProps
 * @param {boolean} [multiline]
 * @returns {Record<string, unknown>}
 */
function useDraftControl({ draftKey, defaultValue, onChange, ...props }, multiline = false) {
  const group = useContext(DraftGroup);
  const working = useContext(BusyContext);
  const value = useSyncExternalStore(draftKey ? ui.subscribe : subscribeWithoutDraft, () => {
    if (!draftKey) return undefined;
    const snapshot = ui.getSnapshot();
    return snapshot.drafts[draftKey]?.value ?? draftBaseline(snapshot, draftKey, defaultValue, multiline);
  });
  if (!draftKey) return { ...props, defaultValue, onChange, disabled: working || props.disabled };
  return {
    ...props,
    "data-no-draft": true,
    value,
    disabled: working || props.disabled,
    onChange: (/** @type {React.ChangeEvent<HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement>} */ event) => {
      const nextValue = event.target.value;
      const snapshot = ui.getSnapshot();
      const next = { ...snapshot.drafts };
      if (nextValue === draftBaseline(snapshot, draftKey, defaultValue, multiline)) delete next[draftKey];
      else next[draftKey] = { value: nextValue, group };
      ui.set({ drafts: next, edits: Object.keys(next).length > 0 ? "dirty" : "clean" });
      /** @type {((ev: typeof event) => void) | undefined} */ (onChange)?.(event);
    },
  };
}
/** @param {DraftControlProps} props */
function FieldInput(props) {
  return h(TextInput, /** @type {import("@mantine/core").TextInputProps} */ ({ id: useContext(FieldId), ...noAutofill(useDraftControl(props)) }));
}
/** @param {DraftControlProps} props */
function FieldTextarea(props) {
  return h(Textarea, /** @type {import("@mantine/core").TextareaProps} */ ({ id: useContext(FieldId), ...noAutofill(useDraftControl(props, true)) }));
}
/** @param {DraftControlProps} props */
function FieldSelect(props) {
  return h(NativeSelect, /** @type {import("@mantine/core").NativeSelectProps} */ ({ id: useContext(FieldId), ...useDraftControl(props) }));
}
function OwnerTools() {
  const profile = useRef(/** @type {HTMLSelectElement | null} */ (null));
  if (isPreview())
    return h(
      "div",
      { id: "owner-tools", className: "owner-tools" },
      h(
        ActionButton,
        {
          size: "sm",
          onClick: async () => {
            try {
              await api("/api/preview", "DELETE");
            } catch (_) {}
            clearPreviewToken();
            window.location.href = "/";
          },
        },
        h(Icon, { name: NAV_ICONS["exit-preview"].icon, intent: NAV_ICONS["exit-preview"].intent, className: "nav-icon" }),
        "Exit preview",
      ),
    );
  if (!isBotOwner()) return null;
  return h(
    "div",
    { id: "owner-tools", className: "owner-tools" },
    h(Button, { component: "a", size: "sm", variant: "default", href: "/administration/index.html" }, h(Icon, { name: NAV_ICONS["administration"].icon, intent: NAV_ICONS["administration"].intent, className: "nav-icon" }), "Administration"),
    canManageServer() && h(
      ActionButton,
      {
        size: "sm",
        onClick: async () => {
          const profileEl = profile.current;
          if (!profileEl) return;
          const launched = /** @type {PreviewLaunchResponseWire} */ (
            await api("/api/preview", "POST", {
              guild_id: String(state.guildId),
              profile: profileEl.value,
            })
          );
          window.open(
            `${location.pathname}#preview=${encodeURIComponent(launched.token)}`,
            "_blank",
            "noopener",
          );
        },
      },
      h(Icon, { name: NAV_ICONS["view-as"].icon, intent: NAV_ICONS["view-as"].intent, className: "nav-icon" }),
      "View as…",
    ),
    canManageServer() && h(
      FieldSelect,
      { ref: profile, "aria-label": "Preview profile" },
      h("option", { value: "administrator" }, "Administrator"),
      h("option", { value: "moderator" }, "Moderator (read-only)"),
      h("option", { value: "settings" }, "Settings"),
      h("option", { value: "member" }, "Member"),
    ),
  );
}
/** @param {HTMLElement} list */
function revealActivePickerOption(list) {
  const activeId = list.getAttribute("aria-activedescendant");
  const option = activeId && list.ownerDocument.getElementById(activeId);
  if (!option) return;
  // Scroll the list itself so moving through options leaves the page in place.
  const listTop = list.getBoundingClientRect().top + list.clientTop;
  const listBottom = listTop + list.clientHeight;
  const { top, bottom } = option.getBoundingClientRect();
  if (top < listTop) list.scrollTop += top - listTop;
  else if (bottom > listBottom) list.scrollTop += bottom - listBottom;
}

// Native <option> elements cannot show images, so the sidebar switcher is a
// small listbox: focus moves to the open list, which tracks the active option
// with aria-activedescendant. It makes no requests; choosing a different server
// runs the same guarded switch as before.
/**
 * @param {{
 *   guilds: readonly WorkspaceGuild[],
 *   selectedId: string | null,
 *   onSelect: (guildId: string) => unknown,
 * }} props
 */
function ServerPicker({ guilds, selectedId, onSelect }) {
  const working = useContext(BusyContext);
  const [open, setOpen] = useState(false);
  const [active, setActive] = useState(0);
  const pickerRef = useRef(/** @type {HTMLDivElement | null} */ (null));
  const triggerRef = useRef(/** @type {HTMLButtonElement | null} */ (null));
  const listRef = useRef(/** @type {HTMLUListElement | null} */ (null));
  const selectedIndex = guilds.findIndex((guild) => guild.id === selectedId);
  const selected = selectedIndex >= 0 ? guilds[selectedIndex] : undefined;
  const disabled = working || !guilds.length;
  /** @param {WorkspaceGuild} guild */
  const optionId = (guild) => `guild-option-${guild.id}`;
  useEffect(() => {
    if (disabled && open) setOpen(false);
  }, [disabled, open]);
  useLayoutEffect(() => {
    if (!open) return undefined;
    const picker = pickerRef.current;
    const list = listRef.current;
    if (!picker || !list) return undefined;
    const viewport = picker.ownerDocument.documentElement;
    let listHeight = 0;
    // clientHeight can exceed the visible viewport; the list must stay inside
    // the shorter of the two or the last option paints below the screen.
    const visibleHeight = () => Math.min(window.innerHeight, viewport.clientHeight || window.innerHeight);
    const measure = () => {
      const { top, bottom } = picker.getBoundingClientRect();
      const viewportHeight = visibleHeight();
      // The popup has a four-pixel gap from the trigger and the viewport edge.
      const below = viewportHeight - bottom - 8;
      const above = top - 8;
      const first = list.firstElementChild;
      const borderAndPadding = 10;
      const optionHeight = (first?.getBoundingClientRect().height ?? 0) + borderAndPadding;
      const placeAbove = below < optionHeight && above > below;
      list.toggleAttribute("data-picker-above", placeAbove);
      list.style.setProperty("--picker-space", `${Math.max(0, placeAbove ? above : below)}px`);
      const fitted = list.getBoundingClientRect();
      const past = Math.max(fitted.bottom - viewportHeight, -fitted.top, 0);
      if (past > 0.5) {
        const current = parseFloat(list.style.getPropertyValue("--picker-space")) || 0;
        list.style.setProperty("--picker-space", `${Math.max(0, current - past)}px`);
      }
      const height = list.clientHeight;
      // Scrolling the page can remeasure a sticky list without moving its scrollport.
      if (height < listHeight) revealActivePickerOption(list);
      listHeight = height;
    };
    measure();
    // The trigger can move after the first layout without a resize notification.
    let frame = 0;
    let frames = 0;
    const follow = () => {
      if (!list.isConnected) return;
      measure();
      frames += 1;
      if (frames < 8) frame = window.requestAnimationFrame(follow);
    };
    frame = window.requestAnimationFrame(follow);
    const observer = window.ResizeObserver && new window.ResizeObserver(measure);
    const workspace = picker.closest("#main-view");
    // Wrapping in nearby rows can move the picker without resizing its own box.
    for (const node of [
      picker, picker.closest(".sf-hub-bar"), workspace?.querySelector(".sf-ribbon"),
      workspace?.querySelector(".sf-rail"), picker.ownerDocument.getElementById("preview-banner"),
    ]) {
      if (node) observer?.observe(node, { box: "border-box" });
    }
    window.addEventListener("resize", measure);
    window.addEventListener("scroll", measure, { passive: true });
    return () => {
      window.cancelAnimationFrame(frame);
      observer?.disconnect();
      window.removeEventListener("resize", measure);
      window.removeEventListener("scroll", measure);
    };
  }, [open]);
  useEffect(() => {
    if (!open) return undefined;
    listRef.current?.focus({ preventScroll: true });
    /** @param {MouseEvent} event */
    const outside = (event) => {
      if (!(event.target instanceof Node) || !pickerRef.current?.contains(event.target)) setOpen(false);
    };
    document.addEventListener("mousedown", outside);
    return () => document.removeEventListener("mousedown", outside);
  }, [open]);
  useEffect(() => {
    if (open && listRef.current) revealActivePickerOption(listRef.current);
  }, [open, active]);
  const show = () => {
    setActive(Math.max(selectedIndex, 0));
    setOpen(true);
  };
  /** @param {boolean} refocus */
  const close = (refocus) => {
    setOpen(false);
    if (refocus) triggerRef.current?.focus({ preventScroll: true });
  };
  /** @param {number} index */
  const choose = (index) => {
    close(true);
    const picked = guilds[index];
    if (picked && picked.id !== selectedId) onSelect(picked.id);
  };
  /** @param {React.KeyboardEvent<HTMLUListElement>} event */
  const onListKeyDown = (event) => {
    /** @type {Record<string, number>} */
    const moves = { ArrowDown: Math.min(active + 1, guilds.length - 1), ArrowUp: Math.max(active - 1, 0), Home: 0, End: guilds.length - 1 };
    if (Object.hasOwn(moves, event.key)) {
      event.preventDefault();
      const target = moves[event.key];
      if (target !== undefined) setActive(target);
    } else if (event.key === "Enter" || event.key === " ") {
      event.preventDefault();
      choose(active);
    } else if (event.key === "Escape") {
      event.preventDefault();
      close(true);
    } else if (event.key === "Tab") {
      // Focus returns to the trigger, so Tab continues from there.
      close(true);
    }
  };
  const activeGuild = open ? guilds[active] : undefined;
  return h(
    "div",
    { ref: pickerRef, className: "server-picker" },
    h("label", { id: "guild-select-label", htmlFor: "guild-select", className: "sr-only" }, "Your server"),
    h(
      UnstyledButton,
      {
        ref: triggerRef,
        id: "guild-select",
        type: "button",
        className: "w-full server-picker-trigger",
        disabled,
        "aria-haspopup": "listbox",
        "aria-expanded": open ? "true" : "false",
        "aria-controls": "guild-select-list",
        "aria-labelledby": "guild-select-label guild-select-value",
        "aria-describedby": selected?.enrollment_status && ["set_up", "pending"].includes(selected.enrollment_status) ? "guild-select-status" : undefined,
        onClick: () => (open ? close(false) : show()),
        onKeyDown: (/** @type {React.KeyboardEvent<HTMLButtonElement>} */ event) => {
          if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return;
          event.preventDefault();
          show();
        },
      },
      selected && h(ServerIcon, { guild: selected }),
      h(
        "span",
        { id: "guild-select-value", className: "server-picker-name", title: selected?.name },
        selected ? selected.name : "Select a server",
      ),
      h(ServerEnrollmentMarker, { status: selected?.enrollment_status, id: "guild-select-status" }),
    ),
    h(
      "ul",
      {
        ref: listRef,
        id: "guild-select-list",
        role: "listbox",
        tabIndex: -1,
        className: "menu server-picker-list",
        "aria-labelledby": "guild-select-label",
        "aria-activedescendant": activeGuild ? optionId(activeGuild) : undefined,
        hidden: !open,
        onKeyDown: onListKeyDown,
      },
      open &&
        guilds.map((guild, index) =>
          h(
            "li",
            { key: guild.id, role: "none" },
            h(
              "div",
              {
                id: optionId(guild),
                role: "option",
                "aria-selected": guild.id === selectedId ? "true" : "false",
                className: [guild.id === selectedId && "menu-active", index === active && "menu-focus"].filter(Boolean).join(" ") || undefined,
                onMouseMove: () => index !== active && setActive(index),
                onClick: () => choose(index),
              },
              h(ServerIcon, { guild }),
              h("span", { className: "server-picker-name", title: guild.name }, guild.name),
              h(ServerEnrollmentMarker, { status: guild.enrollment_status }),
            ),
          ),
        ),
    ),
  );
}

/**
 * @param {string} guildId
 * @param {string | null} [targetTab]
 */
async function switchGuild(guildId, targetTab = state.tab) {
  if (restoringWorkspaceHistory || ui.getSnapshot().activity === "busy") return;
  if (ui.getSnapshot().edits === "dirty" && !(await confirmLeave())) return;
  const previousGuild = state.guildId, previousTab = state.tab;
  state.guildId = guildId;
  state.tab = workspaceTab(selectedGuild()?.enrolled === false ? "server-enrollment" : targetTab);
  pendingCase = null;
  writeWorkspaceLocation(workspaceQuery(), true);
  await showWorkspacePage(previousGuild, previousTab);
}

/** @param {string} guildId */
async function selectServerFromRail(guildId) {
  const onFleetOrOwner = !isGuildTab(state.tab);
  if (guildId === state.guildId) {
    if (onFleetOrOwner) {
      navigate(selectedGuild()?.enrolled === false ? "server-enrollment" : "dashboard");
    }
    return;
  }
  await switchGuild(guildId, onFleetOrOwner ? "dashboard" : state.tab);
}

const {
  TabOwnerServers,
  TabSystemAdmins,
  TabSystemLogChannels,
  TabServerApprovals,
  TabServerEnrollment,
  TabServerAdmins,
  canRequestServerEnrollment,
} = createEnrollmentTabs({
  ActionButton,
  FieldInput,
  FieldSelect,
  IconButton,
  api,
  apiRequest,
  confirmAction,
  getGuildId: currentGuildId,
  getMe: () => state.me,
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
});

/**
 * @param {Parameters<typeof formatMemberDirectoryBadge>[0]} directory
 * @param {string} guildId
 * @param {string} [importingLabel]
 */
function memberDirectoryBadge(directory, guildId, importingLabel = "importing") {
  const canOpenImport = !isPreview() &&
    state.guilds.some((guild) => guild.id === guildId && guild.access != null && GUILD_ACCESS_RANK[guild.access] >= GUILD_ACCESS_RANK.dashboard);
  return formatMemberDirectoryBadge(directory, guildId, { importingLabel, canOpenImport });
}

/** @returns {string} */
function currentGuildId() {
  return state.guildId ?? "";
}

/** @returns {WorkspaceConfig} */
function currentConfig() {
  return /** @type {WorkspaceConfig} */ (state.config);
}

const { useServerNames, IdPicker, flushPendingIds } = createIdPicker({
  ActionButton,
  FieldInput,
  FieldSelect,
  api,
  apiRead,
  getGuildId: currentGuildId,
  markDirty,
  toast,
});

const rulesUi = createRulesTab({
  ActionButton,
  FieldInput,
  FieldSelect,
  IconButton,
  IdPicker,
  api,
  applyConfigPatch,
  canEditSettings,
  canManageServer,
  closeOverlay,
  flushPendingIds,
  getConfig: currentConfig,
  getGuildId: currentGuildId,
  getWorkbenchView,
  isPreview,
  itemKey,
  loadConfig,
  markDirty,
  openEditor: (editor) => ui.set({ editor }),
  patchWorkbenchView,
  reloadAfter,
  renderTab,
  runAfterLeave,
  scopeSelect,
  toast,
  trackDraft,
  useServerNames,
});
const { tabRules, editRule, quickSetRuleMode, saveRuleToggle } = rulesUi;

const { TabDatabaseUsage, TabPlatformAnalytics, TabBotResources } = createOwnerOpsTabs({
  ActionButton,
  apiRead,
  useApiRead,
  isBotOwner,
  navigate,
  memberDirectoryBadge,
});

const { TabDeletions, TabOwnerDeletions } = createDeletionTabs({
  ActionButton,
  FieldInput,
  FieldSelect,
  apiRequest,
  confirmAction,
  getGuildId: () => state.guildId,
  isBotOwner,
  isPreview,
  selectedGuild,
  toast,
  useApiRead,
});

const { BanDialog, tabEvents, tabBans, tabActions } = createModerationListTabs({
  ActionButton,
  FieldInput,
  FieldSelect,
  IconButton,
  IdPicker,
  actionCanCancel,
  api,
  apiRead,
  canBanMembers,
  clearEdits: () => ui.set({ edits: "clean" }),
  closeOverlay,
  confirmAction,
  getConfigEventTypes: () => state.config?.event_types ?? [],
  getGuildId: currentGuildId,
  isBotOwner,
  markDirty,
  navigate,
  openEditor: (editor) => ui.set({ editor }),
  runAfterLeave,
  submitBotAction,
  toast,
  useApiRead,
  useCachedApiRead,
});

const { CaseView, tabCases } = createCasesTab({
  ActionButton,
  FieldTextarea,
  IconButton,
  IdPicker,
  api,
  apiRead,
  canManageServer,
  clearCaseLocation,
  clearEdits: () => ui.set({ edits: "clean" }),
  closeOverlay,
  confirmAction,
  downloadPrivate,
  fetchPrivate,
  getGuildId: currentGuildId,
  getGuildName: (guildId) => state.guilds.find((g) => g.id === guildId)?.name,
  isPreview,
  isRestoringWorkspaceHistory: () => restoringWorkspaceHistory,
  openEditor: (editor) => ui.set({ editor }),
  openMemberPage: (guildId, userId) => {
    pendingMember = { guildId, userId };
    if (!navigate("members")) pendingMember = null;
  },
  pageEnrollment,
  renderTab,
  runAfterLeave,
  tabAllowed,
  takePendingCase: () => {
    const next = pendingCase;
    pendingCase = null;
    return next;
  },
  toast,
  trackDraft,
  workspaceQuery,
  writeWorkspaceLocation,
});

const { tabMembers } = createMembersTab({
  ActionButton,
  IconButton,
  apiRead,
  canManageServer,
  confirmAction,
  getEnrollmentId: () => state.config?.enrollment_id,
  getGuildId: currentGuildId,
  getTab: () => state.tab ?? "",
  isPreview,
  navigate,
  registerAuthLossCleanup: (fn) => {
    authLossCleanups.add(fn);
    return () => { authLossCleanups.delete(fn); };
  },
  submitBotAction,
  takePendingMember: (guildId) => {
    const next = pendingMember?.guildId === guildId ? pendingMember : null;
    pendingMember = null;
    return next;
  },
});

const {
  tabDashboard,
  tabAnalytics,
  clearAnalyticsCache,
  clearOwnerInfraCache,
} = createDashboardTabs({
  ActionButton,
  IconButton,
  apiRead,
  canEditSettings,
  editRule,
  getConfig: () => state.config,
  getGuildId: currentGuildId,
  getSetupSteps,
  isBotOwner,
  isPreview,
  memberDirectoryBadge,
  navigate,
  quickSetRuleMode,
  selectedGuild,
  tabAllowed,
  useCachedApiRead,
});

const { tabSettings } = createSettingsTab({
  ActionButton,
  FieldInput,
  FieldSelect,
  IconButton,
  ListCard,
  api,
  apiRead,
  canManageServer,
  confirmAction,
  currentDrafts,
  getConfig: currentConfig,
  getGuildId: currentGuildId,
  getGuilds: () => /** @type {readonly import("./api-types.d.ts").MeGuildWire[]} */ (state.guilds),
  handleEvent,
  isBotOwner,
  isPreview,
  pageEnrollment,
  reloadAfter,
  reportApiError,
  selectedGuild: () => /** @type {import("./api-types.d.ts").MeGuildWire | undefined} */ (selectedGuild()),
  toast,
  ui,
});

const { tabTemplates, tabLogChannels } = createTemplatesAndLogsTabs({
  ActionButton,
  FieldInput,
  api,
  apiRead,
  applyQueuedLogChannel,
  canEditSettings,
  canLeave,
  draftBaseline,
  getConfig: currentConfig,
  getFieldTextarea: () => FieldTextarea,
  getGuildId: currentGuildId,
  getTab: () => state.tab ?? "",
  getWorkbenchView,
  loadConfig,
  patchWorkbenchView,
  pauseLogChannelPolls,
  reconcileQueuedLogChannel,
  reloadAfter,
  renderTab,
  resumeLogChannelPolls,
  scheduleLogChannelReconcile,
  scopeSelect,
  submitBotAction,
  toast,
  ui,
});

const { tabBadwords, tabKnownSpam, tabKnownBadImages } = createSpamListTabs({
  ActionButton,
  FieldInput,
  FieldSelect,
  FieldTextarea,
  IconButton,
  RuleEditorHeader,
  RuleSummary,
  api,
  canEditSettings,
  confirmAction,
  currentDrafts,
  editRule,
  getConfig: currentConfig,
  getGuildId: currentGuildId,
  getTab: () => state.tab ?? "",
  handleEvent,
  isBotOwner,
  reloadAfter,
  saveRuleToggle,
  scopeSelect,
  toast,
  ui,
});

const { CommandEditor, tabCommands } = createCommandsTab({
  ActionButton,
  EditorSection,
  FieldInput,
  FieldSelect,
  FieldTextarea,
  IconButton,
  IdPicker,
  RuleSummary,
  api,
  canManageServer,
  closeOverlay,
  confirmAction,
  editCommand,
  flushPendingIds,
  getConfig: currentConfig,
  getGuildId: currentGuildId,
  getWorkbenchView,
  handleEvent,
  isBotOwner,
  isPreview,
  itemKey,
  markDirty,
  patchWorkbenchView,
  reloadAfter,
  ruleNamesHint,
  runAfterLeave,
  scopeSelect,
  toast,
  trackDraft,
  useServerNames,
});

function PolicyLinks() {
  return h(
    "nav",
    { className: "legal-links", "aria-label": "Policies" },
    h("a", { href: "/privacy" }, "Privacy Policy"),
    h("a", { href: "/terms" }, "Terms of Service"),
  );
}

// Keep the workspace snapshot stable while only field values or baselines change.
/** @type {WorkspaceSnapshot | undefined} */
let workspaceSnapshot;
/**
 * @param {AppUiSnapshot} snapshot
 * @returns {WorkspaceSnapshot}
 */
function selectWorkspace(snapshot) {
  const prev = /** @type {Record<string, unknown> | undefined} */ (/** @type {unknown} */ (workspaceSnapshot));
  const snapRecord = /** @type {Record<string, unknown>} */ (/** @type {unknown} */ (snapshot));
  const stateRecord = /** @type {Record<string, unknown>} */ (/** @type {unknown} */ (state));
  if (!prev || WORKSPACE_FIELDS.some(key => prev[key] !== snapRecord[key]) ||
    WORKSPACE_STATE_FIELDS.some(key => prev[key] !== stateRecord[key])) {
    workspaceSnapshot = /** @type {WorkspaceSnapshot} */ (Object.fromEntries([
      ...WORKSPACE_FIELDS.map(key => [key, snapRecord[key]]),
      ...WORKSPACE_STATE_FIELDS.map(key => [key, stateRecord[key]]),
    ]));
  }
  return /** @type {WorkspaceSnapshot} */ (workspaceSnapshot);
}

function workspaceRoleBadge() {
  return workspaceRoleBadgeFor({
    preview: isPreview(),
    botOwner: isBotOwner(),
    access: guildAccess(),
    systemAdmin: isSystemAdmin(),
  });
}

/**
 * @param {{
 *   display: WorkspaceSnapshot,
 *   ribbonRef: React.RefObject<HTMLDivElement | null>,
 * }} props
 */
function TelemetryRibbon({ display, ribbonRef }) {
  const cfg = display.config;
  const rules = (cfg?.rules ?? []).filter((r) => r.rule_id !== "known_spam");
  const rulesOn = rules.filter((r) => quickRuleState(r) === "on").length;
  const rulesDry = rules.filter((r) => quickRuleState(r) === "dry").length;
  const commands = cfg?.commands ?? [];
  const commandsOn = commands.filter((c) => c.effective?.enabled).length;
  const chans = (cfg?.log_channels ?? []).filter((l) => l.effective && String(l.effective) !== "0").length;
  const prefix = cfg?.settings?.prefix;
  return h(
    "div",
    { ref: ribbonRef, className: "sf-ribbon", role: "region", "aria-label": "Workspace telemetry" },
    h(
      "span",
      { className: "sf-ribbon-brand" },
      h("span", { className: `sf-dot ${display.activity === "busy" ? "sf-dot-warn" : "sf-dot-good"}`, "aria-hidden": "true" }),
      "jModGuard",
    ),
    cfg && prefix != null && tabAllowed("settings") && h(
      ActionButton,
      { component: UnstyledButton, className: "sf-ribbon-link", onClick: () => navigate("settings") },
      h("span", { className: "sf-ribbon-k" }, "Prefix"),
      h("strong", { className: "mono" }, prefix),
    ),
    cfg && tabAllowed("rules") && h(
      ActionButton,
      { component: UnstyledButton, className: "sf-ribbon-link", onClick: () => navigate("rules") },
      h("span", { className: "sf-ribbon-k" }, "Shields"),
      h("strong", { className: "mono" }, `${rulesOn}/${rules.length}`),
      rulesDry > 0 && h("span", { className: "sf-ribbon-warn" }, `${rulesDry} dry`),
    ),
    cfg && tabAllowed("commands") && h(
      ActionButton,
      { component: UnstyledButton, className: "sf-ribbon-link", onClick: () => navigate("commands") },
      h("span", { className: "sf-ribbon-k" }, "Commands"),
      h("strong", { className: "mono" }, `${commandsOn}/${commands.length}`),
    ),
    cfg && tabAllowed("logchannels") && h(
      ActionButton,
      { component: UnstyledButton, className: "sf-ribbon-link", onClick: () => navigate("logchannels") },
      h("span", { className: "sf-ribbon-k" }, "Logs"),
      h("strong", { className: "mono" }, String(chans)),
    ),
    isBotOwner() && h(
      ActionButton,
      { component: UnstyledButton, className: "sf-ribbon-link", onClick: () => navigate("resources") },
      h(Icon, { name: NAV_ICONS.resources.icon, intent: NAV_ICONS.resources.intent }),
      "Resources",
    ),
    isBotOwner() && h(
      ActionButton,
      { component: UnstyledButton, className: "sf-ribbon-link", onClick: () => navigate("usage") },
      h(Icon, { name: NAV_ICONS.usage.icon, intent: NAV_ICONS.usage.intent }),
      "DB Usage",
    ),
    h("span", { id: "workspace-status", className: "sf-ribbon-right" }, workspaceStatus(display)),
  );
}

function App() {
  const appearance = useAppearance();
  const editorOpen = useStore(ui, snapshot => Boolean(snapshot.editor));
  const confirmOpen = useStore(confirmUi, snapshot => Boolean(snapshot.dialog));
  return h(WebuiTheme, { scheme: appearance.scheme, notificationsLive: !editorOpen && !confirmOpen }, h(Workspace, { appearance }));
}

/**
 * @param {AppUiSnapshot["view"]} view
 * @param {boolean} preview
 * @param {boolean} showSubBar
 */
function useWorkspaceNavOffsets(view, preview, showSubBar) {
  const main = useRef(/** @type {HTMLDivElement | null} */ (null));
  const banner = useRef(/** @type {HTMLDivElement | null} */ (null));
  const ribbon = useRef(/** @type {HTMLDivElement | null} */ (null));
  const header = useRef(/** @type {HTMLElement | null} */ (null));
  const subBar = useRef(/** @type {HTMLElement | null} */ (null));
  useLayoutEffect(() => {
    const workspace = main.current;
    if (!workspace) return undefined;
    const viewport = workspace.ownerDocument.documentElement;
    const rows = [banner.current, ribbon.current, header.current, subBar.current];
    const measure = () => {
      const height = viewport.clientHeight || window.innerHeight;
      // Reserve room to scroll and interact with content even when the bars wrap.
      const limit = height - Math.min(height / 4, 96);
      let bottom = rows[0]?.getBoundingClientRect().height ?? 0;
      /**
       * @param {HTMLElement | null | undefined} row
       * @param {boolean} [eligible]
       */
      const pin = (row, eligible = true) => {
        if (!row) return false;
        const next = bottom + row.getBoundingClientRect().height;
        const fits = eligible && next <= limit;
        row.toggleAttribute("data-nav-scrolls", !fits);
        if (fits) bottom = next;
        return fits;
      };
      workspace.style.setProperty("--sf-preview-bottom", `${bottom}px`);
      pin(rows[1]);
      workspace.style.setProperty("--sf-ribbon-bottom", `${bottom}px`);
      const headerPinned = pin(rows[2]);
      workspace.style.setProperty("--sf-hub-bottom", `${bottom}px`);
      pin(rows[3], headerPinned);
      viewport.style.setProperty("--sf-nav-bottom", `${bottom}px`);
    };
    measure();
    const observer = window.ResizeObserver && new window.ResizeObserver(measure);
    for (const row of rows) {
      if (row) observer?.observe(row, { box: "border-box" });
    }
    window.addEventListener("resize", measure);
    return () => {
      observer?.disconnect();
      window.removeEventListener("resize", measure);
      viewport.style.removeProperty("--sf-nav-bottom");
    };
  }, [view, preview, showSubBar]);
  return { main, banner, ribbon, header, subBar };
}

const RAIL_EXPANDED_STORAGE_KEY = "jmodguard.railExpanded";

/** @typedef {"collapsed" | "pinned" | "temporary"} RailMode */
/** @returns {RailMode} */
function readRailMode() {
  try {
    return window.localStorage.getItem(RAIL_EXPANDED_STORAGE_KEY) === "true" ? "pinned" : "collapsed";
  } catch (_) {
    return "collapsed";
  }
}

/** @param {boolean} expanded */
function writeRailExpanded(expanded) {
  try {
    window.localStorage.setItem(RAIL_EXPANDED_STORAGE_KEY, expanded ? "true" : "false");
  } catch (_) {
    /* Session still works when browser storage is blocked. */
  }
}

/** @param {{ appearance: ReturnType<typeof useAppearance> }} props */
function Workspace({ appearance }) {
  const display = useStore(ui, selectWorkspace);
  const confirmOpen = useStore(confirmUi, snapshot => Boolean(snapshot.dialog));
  const [railMode, setRailMode] = useState(readRailMode);
  const railExpanded = railMode !== "collapsed";
  const railPinned = railMode === "pinned";
  /** @param {RailMode} mode */
  const chooseRailMode = (mode) => {
    setRailMode(mode);
    writeRailExpanded(mode === "pinned");
  };

  // Wait for a committed page change, including history traversal and guarded navigation.
  useLayoutEffect(() => {
    setRailMode(mode => mode === "temporary" ? "collapsed" : mode);
  }, [display.tab]);

  useEffect(() => {
    /** @param {StorageEvent} event */
    const onStorage = (event) => {
      if (event.key === RAIL_EXPANDED_STORAGE_KEY) {
        setRailMode(event.newValue === "true" ? "pinned" : "collapsed");
      } else if (event.key === null) {
        setRailMode("collapsed");
      }
    };
    window.addEventListener("storage", onStorage);
    return () => window.removeEventListener("storage", onStorage);
  }, []);

  useLayoutEffect(() => {
    /** @param {BeforeUnloadEvent} event */
    const beforeUnload = (event) => {
      if ((ui.getSnapshot().edits === "dirty") || (ui.getSnapshot().activity === "busy")) {
        event.preventDefault();
        event.returnValue = "";
      }
    };
    // Focus the skip link's target without adding a fragment-only history entry.
    const skipLink = document.querySelector(".skip-link");
    /** @param {Event} rawEvent */
    const skipToContent = (rawEvent) => {
      const event = /** @type {MouseEvent} */ (rawEvent);
      const content = document.getElementById("content");
      if (event.button || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
      event.preventDefault();
      content?.focus({ preventScroll: true });
      content?.scrollIntoView();
    };
    window.addEventListener("beforeunload", beforeUnload);
    window.addEventListener("popstate", restoreWorkspaceHistory);
    skipLink?.addEventListener("click", skipToContent);
    return () => {
      window.removeEventListener("beforeunload", beforeUnload);
      window.removeEventListener("popstate", restoreWorkspaceHistory);
      skipLink?.removeEventListener("click", skipToContent);
    };
  }, []);
  /** @type {Map<string, string>} */
  const tabLabels = new Map(workspaceNavigation.flatMap(([, items]) => items.map(([tab, label]) => [tab, label])));
  const allowedTabs = new Set(
    workspaceNavigation.flatMap(([, items]) => items
      .filter(([tab]) => tabAllowed(tab) && !(enrollmentUnavailable() && isGuildTab(tab)))
      .map(([tab]) => tab)),
  );
  const hubs = WORKSPACE_HUBS
    .map((hub) => {
      /** @type {[string, string][]} */
      const items = hub.tabs.filter((tab) => allowedTabs.has(tab)).map((tab) => [tab, tabLabels.get(tab) ?? tab]);
      return { ...hub, items };
    })
    .filter((hub) => hub.items.length > 0);
  const currentHubId = hubForTab(display.tab ?? "");
  const activeHubId = hubs.some((hub) => hub.id === currentHubId)
    ? currentHubId
    : hubs[0]?.id ?? "command";
  const activeHub = hubs.find((hub) => hub.id === activeHubId);
  const fleetHub = hubs.find((hub) => hub.id === "fleet");
  const roleBadge = workspaceRoleBadge();
  const showSubBar = (activeHub?.items.length ?? 0) > 1;
  const preview = isPreview();
  const navigationRefs = useWorkspaceNavOffsets(display.view, preview, showSubBar);
  const editorProps = /** @type {{ dialogLabel?: string } | null | undefined} */ (display.editor?.props);
  return h(
    BusyContext.Provider,
    { value: (display.activity === "busy") },
    preview &&
      h(
        Box,
        { ref: navigationRefs.banner, component: "div", id: "preview-banner", className: "preview-banner alert alert-warning", role: "status" },
        "Preview — changes disabled",
      ),
    display.view === "main-view"
      ? h(
          "div",
          { ref: navigationRefs.main, id: "main-view" },
          h(TelemetryRibbon, { display, ribbonRef: navigationRefs.ribbon }),
          h(
            "div",
            { className: `sf-body${railExpanded ? " sf-body-rail-expanded" : ""}` },
            h(
              "aside",
              {
                id: "server-rail",
                className: `sidebar sf-rail${railExpanded ? " sf-rail-expanded" : ""}`,
                "aria-label": "Servers and fleet",
                "data-rail-expanded": railExpanded ? "true" : "false",
              },
              h(
                "div",
                { className: "sf-rail-head" },
                h(
                  "div",
                  { className: "brand", title: "jModGuard" },
                  railExpanded
                    ? h("span", { className: "sf-brand-name" }, "jModGuard")
                    : h("span", { className: "brand-mark", "aria-hidden": true }, "jG"),
                ),
                railExpanded && h(
                  UnstyledButton,
                  {
                    type: "button",
                    className: "sf-rail-toggle",
                    "aria-label": "Keep open",
                    "aria-pressed": railPinned,
                    title: railPinned ? "Unpin to collapse when you change pages" : "Keep open across pages and reloads",
                    onClick: () => chooseRailMode(railPinned ? "temporary" : "pinned"),
                  },
                  h(Icon, { name: "pin" }),
                ),
                h(
                  UnstyledButton,
                  {
                    type: "button",
                    className: "sf-rail-toggle",
                    "data-rail-toggle": "true",
                    "aria-expanded": railExpanded ? "true" : "false",
                    "aria-controls": "server-rail",
                    "aria-label": railExpanded ? "Collapse server rail" : "Expand server rail",
                    title: railExpanded ? "Collapse server rail" : "Expand server rail",
                    onClick: () => chooseRailMode(railExpanded ? "collapsed" : "pinned"),
                  },
                  h(Icon, { name: railExpanded ? "chevron-left" : "chevron-right" }),
                ),
              ),
              h("span", { className: "sf-rail-div", "aria-hidden": true }),
              display.guilds.length > 0 && h(
                "div",
                { className: "sf-rail-guilds", role: "group", "aria-label": "Switch server" },
                ...display.guilds.map((guild) => {
                  const selected = guild.id === display.guildId && activeHubId !== "fleet";
                  const pending = guild.enrollment_status === "pending";
                  const statusText = pending ? "Pending" : guild.enrollment_status === "set_up" ? "Set up" : null;
                  return h(
                    ActionButton,
                    {
                      component: UnstyledButton,
                      key: guild.id,
                      className: `sf-srv-btn${selected ? " sf-srv-active" : ""}`,
                      "aria-label": statusText ? `${guild.name} — ${statusText}` : guild.name,
                      "aria-current": selected ? "true" : undefined,
                      title: pending ? `${guild.name} (Pending)` : guild.name,
                      onClick: () => selectServerFromRail(guild.id),
                    },
                    h(
                      "span",
                      { className: "sf-srv-icon" },
                      h(ServerIcon, { guild, size: 32 }),
                      statusText && h("span", {
                        className: `sf-srv-dot${pending ? " sf-srv-dot-pending" : ""}`,
                        "aria-hidden": true,
                      }),
                    ),
                    railExpanded && h(
                      "span",
                      { className: "sf-srv-meta" },
                      h("span", { className: "sf-srv-name", title: guild.name }, guild.name),
                      pending && h("span", { className: "sf-srv-status" }, statusText),
                    ),
                  );
                }),
              ),
              fleetHub && h(
                "div",
                { className: "sf-rail-bottom" },
                h(
                  ActionButton,
                  {
                    component: UnstyledButton,
                    className: `sf-srv-btn${activeHubId === "fleet" ? " sf-srv-active" : ""}`,
                    "data-rail-fleet": "true",
                    "aria-label": railExpanded ? undefined : "Fleet and server access",
                    "aria-current": activeHubId === "fleet" ? "true" : undefined,
                    title: "Fleet and server access",
                    onClick: () => {
                      const firstFleet = fleetHub.items[0]?.[0];
                      if (firstFleet) navigate(firstFleet);
                    },
                  },
                  h(
                    "span",
                    { className: "sf-srv-icon" },
                    h(Icon, { name: NAV_ICONS.administration.icon, intent: NAV_ICONS.administration.intent, className: "nav-icon" }),
                  ),
                  railExpanded && h(
                    "span",
                    { className: "sf-srv-meta" },
                    h("span", { className: "sf-srv-name" }, "Fleet & Access"),
                  ),
                ),
              ),
            ),
            h(
              "div",
              { className: "workspace" },
              h(
                "header",
                { ref: navigationRefs.header, className: "workspace-header sf-hub-bar" },
                h(
                  "div",
                  { className: "sf-hub-left" },
                  h(
                    "div",
                    { className: "workspace-title" },
                    h("strong", { id: "workspace-name" }, activeHubId === "fleet" ? "Fleet & Access" : (selectedGuild()?.name || "Your servers")),
                    roleBadge && h(Badge, { component: "span", className: "badge badge-info" }, roleBadge),
                  ),
                  display.guilds.length > 0 && h(
                    ServerPicker,
                    { guilds: display.guilds, selectedId: display.guildId, onSelect: switchGuild },
                  ),
                  display.me?.role_discovery_incomplete && h("p", { className: "muted", role: "status" },
                    "Some server access checks could not finish. ",
                    h(ActionButton, { size: "xs", onClick: async () => {
                      if (await canLeave()) await init();
                    } }, "Retry server discovery"),
                  ),
                ),
                hubs.length > 0 && h(
                  "nav",
                  { id: "hub-nav", className: "sf-hub-pills", "aria-label": "Workspace hubs" },
                  ...hubs.map((hub) => {
                    const active = activeHubId === hub.id;
                    const firstTab = hub.items[0]?.[0];
                    const singleTab = hub.items.length === 1 ? firstTab : undefined;
                    return h(
                      ActionButton,
                      {
                        component: UnstyledButton,
                        key: hub.id,
                        "data-hub": hub.id,
                        "data-tab": singleTab,
                        className: `sf-hub-pill${active ? " sf-hub-pill-active" : ""}`,
                        "aria-current": active ? "page" : undefined,
                        onClick: () => { if (firstTab) navigate(firstTab); },
                      },
                      h(Icon, { name: hub.icon, intent: hub.intent, className: "nav-icon" }),
                      hub.label,
                    );
                  }),
                ),
                h(
                  "div",
                  { className: "sf-utility" },
                  h(OwnerTools),
                  h(
                    "div",
                    { className: "sidebar-footer" },
                    h(Appearance, appearance),
                    h(
                      "div",
                      { className: "sidebar-user" },
                      h(
                        "span",
                        { id: "user-chip" },
                        `${display.me?.user.username} (${display.me?.user.global_name || ""})`.trim(),
                      ),
                      h(
                        ActionButton,
                        { id: "logout-btn", variant: "subtle", size: "sm", onClick: logout },
                        h(Icon, { name: NAV_ICONS["sign-out"].icon, intent: NAV_ICONS["sign-out"].intent, className: "nav-icon" }),
                        "Sign out",
                      ),
                    ),
                  ),
                ),
              ),
              showSubBar && activeHub && h(
                "nav",
                { ref: navigationRefs.subBar, className: "sf-sub-bar", "aria-label": "Workspace navigation" },
                h(
                  "ul",
                  { id: "tabs", className: "menu sf-sub-tabs" },
                  ...activeHub.items.map(([tab, label]) => {
                    const navIcon = NAV_ICONS[/** @type {keyof typeof NAV_ICONS} */ (tab)];
                    return h(
                      "li",
                      { key: tab },
                      h(
                        ActionButton,
                        {
                          component: UnstyledButton,
                          "data-tab": tab,
                          className: display.tab === tab ? "active menu-active" : "",
                          "aria-current": display.tab === tab ? "page" : undefined,
                          onClick: () => navigate(tab),
                        },
                        h(Icon, { name: navIcon.icon, intent: navIcon.intent, className: "nav-icon" }),
                        label,
                      ),
                    );
                  }),
                ),
              ),
              h(
                "main",
                { id: "content", tabIndex: -1, onChange: trackDraft },
                h(Content, { key: display.contentRevision }),
              ),
              h(
                "footer",
                { className: "workspace-footer" },
                "jModGuard ",
                h(PolicyLinks),
                h("span", null, "Built for better communities."),
              ),
            ),
          ),
        )
      : h(
          "div",
          { id: display.view, className: "welcome-view" },
          h(Appearance, appearance),
          h(
            SentinelCard,
            { className: "login-card" },
            h(
              "div",
              { className: "sf-card-body" },
              h("span", { className: "brand-mark", "aria-hidden": true }, "jG"),
              h(
                "p",
                { className: "eyebrow" },
                display.view === "login-view" ? "JMODGUARD / SENTINEL FLEET WORKBENCH" : "CONNECTING TO WORKSPACE",
              ),
              display.view === "login-view"
                ? h(
                    React.Fragment,
                    null,
                    h("h1", null, "Discord moderation,", h("br"), "commanded cleanly."),
                    h(
                      "p",
                      null,
                      "Real-time automod posture, server telemetry, and live bot configuration in one workspace.",
                    ),
                    h(
                      "div",
                      { className: "sf-login-pillars" },
                      h("div", { className: "sf-login-pillar" }, h("strong", null, "Command Center"), h("span", null, "Live shield toggles and guild posture at a glance.")),
                      h("div", { className: "sf-login-pillar" }, h("strong", null, "Data & Analytics"), h("span", null, "Enforcement trends, UTC heatmaps, and fleet telemetry.")),
                      h("div", { className: "sf-login-pillar" }, h("strong", null, "Configuration"), h("span", null, "Automod rules, slash commands, templates, and log routing.")),
                    ),
                    h(
                      Button,
                      { component: "a",
                        id: "login-link", variant: "filled", href: authUrl("/login"),
                        onClick: rememberWorkspaceLocation,
                      },
                      "Continue with Discord",
                      h(Icon, { name: "external-link" }),
                    ),
                    h("small", null, "Sign in with Discord to access servers you manage."),
                    h("footer", null, h(PolicyLinks)),
                  )
                : h(
                    React.Fragment,
                    null,
                    h("h1", null, "Getting things ready."),
                    h("p", { id: "startup-status", role: "status" }, display.startupStatus),
                    display.previewAvailability === "unavailable" &&
                      h(
                        Button,
                        { component: "a",
                          id: "preview-return-link",
                          variant: "filled",
                          href: "/",
                          onClick: returnFromPreview,
                        },
                        "Return to owner dashboard",
                      ),
                  ),
            ),
          ),
        ),
    display.view === "main-view" &&
      h(
        Modal.Root,
        {
          opened: !!display.editor,
          onClose: dismissOverlay,
          closeOnEscape: !confirmOpen,
          closeOnClickOutside: !confirmOpen,
          centered: true,
          radius: "md",
          size: modalSizeFor(display.editor),
          yOffset: "var(--dialog-gutter)",
          xOffset: "var(--dialog-gutter)",
          transitionProps: { duration: 0 },
        },
        h(Modal.Overlay, { color: "var(--overlay)", backgroundOpacity: 1 }),
        h(Modal.Content, {
          "aria-label": editorProps?.dialogLabel || "Configuration editor",
        }, h(FocusTrap.InitialFocus, { className: "sr-only" }), display.editor, h(ModalToastStatus)),
      ),
    h(ConfirmDialog),
  );
}
/** @param {React.ReactElement | null} editor */
function modalSizeFor(editor) {
  if (editor?.type === CaseView) return "60rem";
  if (editor?.type === BanDialog) return "34rem";
  return "56rem";
}
function ModalToastStatus() {
  const { message, seq } = useStore(ui, snapshot => snapshot.modalToast);
  return h("div", {
    className: "sr-only",
    role: "status",
    "aria-live": "polite",
    "aria-atomic": true,
    "data-modal-toast-status": "true",
  }, message ? h("span", { key: seq }, message) : null);
}
// Searches, filters, and controls with their own save or draft handling opt out.
/** @param {React.FormEvent<HTMLElement>} event */
function trackDraft(event) {
  if (
    event.target instanceof Element &&
    event.target.matches("input, textarea, select") &&
    !event.target.hasAttribute("data-search") &&
    !event.target.closest("[data-no-draft]") &&
    !["events", "members", "bans", "deletions", "owner-deletions"].includes(state.tab ?? "")
  )
    markDirty();
}

function getSetupSteps() {
  const guild = selectedGuild();
  const cfg = state.config;
  if (!guild || !cfg || state.configRead.activity === "loading" || state.configRead.error || isPreview()) return [];

  /** @type {import("./workspace-model.js").SetupStep[]} */
  const steps = [];
  const status = guild.enrollment_status;
  if (canManageServer() && status && status !== "set_up" && Object.hasOwn(MANAGED_SERVER_STATUS, status)) {
    steps.push({
      tab: "server-enrollment",
      label: `${MANAGED_SERVER_STATUS[status]} · Your servers`,
      help: "Check approval and enrollment for this server.",
    });
  }
  if (canEditSettings()) {
    const progress = setupProgress(cfg);
    if (!progress.rules) steps.push({ tab: "rules", label: "Enable an automod rule", help: "Review rules and test them in dry-run." });
    if (!progress.commands) steps.push({ tab: "commands", label: "Enable a command", help: "Choose commands and moderator permissions." });
    const pending = cfg.log_channels?.find(row => row.pending_action)?.pending_action;
    if (pending) {
      steps.push({
        tab: "logchannels",
        label: botActionPhase(pending) === "active" ? "Review pending log channel change" : "Review log channel result",
        help: "Check whether the bot applied the change.",
      });
    } else if (!progress.logchannels) {
      steps.push({ tab: "logchannels", label: "Route a log channel", help: "Connect event reports to Discord channels." });
    }
  }
  return steps.filter(({ tab }) => tabAllowed(tab));
}

function SetupGuidance() {
  const steps = getSetupSteps();
  if (!steps.length) return null;
  return h(
    "section",
    { className: "alert alert-warning setup-guidance", "aria-label": "Server setup" },
    h("strong", null, "Server setup"),
    ...steps.map(({ tab, label }) => tab === state.tab
      ? h("span", { key: tab }, label)
      : h(ActionButton, { key: tab, size: "sm", variant: "default", onClick: () => navigate(tab) }, label)),
  );
}

function Content() {
  /** @type {Record<string, React.ComponentType>} */
  const components = {
    analytics: tabAnalytics,
    rules: tabRules,
    badwords: tabBadwords,
    "known-spam": tabKnownSpam,
    "known-bad-images": tabKnownBadImages,
    commands: tabCommands,
    templates: tabTemplates,
    logchannels: tabLogChannels,
    events: tabEvents,
    members: tabMembers,
    bans: tabBans,
    actions: tabActions,
    cases: tabCases,
    settings: tabSettings,
  };
  // Owner sections cover every server the bot serves; they need no selected
  // guild or loaded configuration.
  /** @type {Record<string, React.ComponentType>} */
  const ownerSections = {
    "server-admins": TabServerAdmins,
    usage: TabDatabaseUsage, "platform-analytics": TabPlatformAnalytics,
    resources: TabBotResources, "owner-deletions": TabOwnerDeletions,
  };
  const tab = workspaceTab(state.tab);
  if (tab === "servers") return h(TabOwnerServers);
  if (tab === "server-enrollment") return h(TabServerEnrollment);
  if (tab === "server-approvals") return h(TabServerApprovals);
  if (tab === "system-log-channels") return h(TabSystemLogChannels);
  if (tab === "system-admins") return h(TabSystemAdmins);
  if (tab && Object.hasOwn(ownerSections, tab)) {
    const OwnerSection = ownerSections[tab];
    if (OwnerSection) return h(OwnerSection);
  }
  if (tab === "deletions") return h(TabDeletions, { key: state.guildId });
  if (!tab)
    return emptyPanel(
      state.me?.role_discovery_incomplete ? "Server discovery incomplete" : "You don't have access to any servers using jModGuard",
      state.me?.role_discovery_incomplete
        ? "Some server access checks could not finish. Retry to check your servers again."
        : state.me?.role_scope_missing
          ? "Sign out and sign in again so jModGuard can check your server roles."
          : "",
    );
  if (!state.config)
    return emptyPanel(
      (state.configRead.activity === "loading") ? "Loading your workspace…" : "Configuration unavailable",
      state.configRead.error || "Fetching saved settings for this server.",
      state.configRead.activity !== "loading" &&
        h(
          ActionButton,
          {
            variant: "filled",
            onClick: enrollmentUnavailable() && canRequestServerEnrollment()
              ? () => navigate("server-enrollment")
              : loadWorkspaceConfig,
          },
          enrollmentUnavailable() && canRequestServerEnrollment() ? "Your servers" : "Retry",
        ),
      { role: "status" },
    );
  // The dashboard presents these same steps in its Getting started card.
  if (tab === "dashboard") return h(tabDashboard);
  const TabComponent = components[tab];
  return TabComponent ? h(React.Fragment, null, h(SetupGuidance), h(TabComponent)) : null;
}
function renderTab() {
  const pending = ui.getSnapshot().pendingDrafts;
  const matching = pending && pending.guildId === state.guildId && pending.tab === state.tab &&
    (!state.config || pending.enrollmentId === state.config.enrollment_id);
  const drafts = matching ? pending.drafts : {};
  ui.set({
    contentRevision: ui.getSnapshot().contentRevision + 1,
    drafts,
    edits: Object.keys(drafts).length > 0 ? "dirty" : "clean",
    pendingDrafts: matching && !state.config ? pending : null,
  });
}

/** @param {boolean} value */
function setBusy(value) {
  ui.set({ activity: value ? "busy" : "idle" });
}
/** @param {AppUiSnapshot["view"]} id */
function showView(id) {
  ui.set({ view: id });
}
/** @param {string} text */
function setStartupStatus(text) {
  ui.set({ startupStatus: text });
}
function showPreviewUnavailable() {
  ui.set({ view: "startup-view", previewAvailability: "unavailable", startupStatus: "This preview is no longer signed in. Return to the owner dashboard and launch a new preview." });
}
/** @type {Record<"success" | "error" | "info", string>} */
const TOAST_COLORS = { success: "var(--good)", error: "var(--bad)", info: "var(--accent)" };
let modalToastSeq = 0;
/**
 * @param {string} message
 * @param {"info" | "success" | "error"} [kind]
 */
function toast(message, kind = "info") {
  const modalOpen = Boolean(ui.getSnapshot().editor);
  const text = String(message);
  const seq = ++modalToastSeq;
  notifications.clean();
  if (modalOpen) ui.set({ modalToast: { message: text, seq } });
  else if (ui.getSnapshot().modalToast.message) ui.set({ modalToast: { message: "", seq } });
  notifications.show(/** @type {import("@mantine/notifications").NotificationData & { "data-toast-kind"?: string }} */ ({
    message,
    color: TOAST_COLORS[kind] || TOAST_COLORS.info,
    autoClose: kind === "error" ? 5000 : 2600,
    withBorder: true,
    withCloseButton: !modalOpen,
    role: "group",
    "data-toast-kind": kind,
    closeButtonProps: { "aria-label": "Dismiss notification" },
    onClose: () => {
      if (ui.getSnapshot().modalToast.seq === seq) ui.set({ modalToast: { message: "", seq } });
    },
  }));
}
function closeOverlay() {
  ui.set({ editor: null, edits: "clean", modalToast: { message: "", seq: ++modalToastSeq } });
}

function dismissOverlay() {
  if (restoringWorkspaceHistory) return;
  runAfterLeave(() => {
    if (ui.getSnapshot().editor?.type === CaseView) clearCaseLocation(true);
    closeOverlay();
  });
}
/** @param {CommandConfigRowWire | null} record */
function editCommand(record) {
  ui.set({ editor: h(CommandEditor, { record }) });
}
let profileRequest = 0;
async function init() {
  const request = ++profileRequest;
  const isCurrent = () => request === profileRequest;
  try {
    const profile = await waitForApiMe(isCurrent);
    if (!isCurrent() || !profile) return;
    state.me = profile;
    readSessionEnding = false;
    const previousGuild = state.guildId;
    const previousAccess = guildAccess();
    const enrollmentSelection = state.tab === "server-enrollment" && selectedGuild()?.enrolled === false
      ? state.guildId : null;
    state.guilds = [
      ...profile.guilds.map((guild) => {
        const status = profile.enrollment_statuses?.[guild.id];
        return status ? { ...guild, enrollment_status: status } : guild;
      }),
      ...(profile.enrollment_guilds || []),
    ];
    restoreWorkspace(enrollmentSelection);
    const guildContextChanged = state.guildId !== previousGuild || guildAccess() !== previousAccess;
    // An owner tab skips the refresh, so defer a fresh read to the next guild tab.
    if (guildContextChanged || !tabNeedsGuildConfig()) resetGuildConfig();
    if (guildContextChanged) ui.set({ editor: null });
    showView("main-view");
    await loadWorkspaceConfig();
  } catch (error) {
    if (!isCurrent()) return;
    if (!handleAuthLoss(error)) {
      const msg = error instanceof Error ? error.message : String(error);
      showView("startup-view");
      setStartupStatus("Failed to load: " + msg);
      toast("Failed to load: " + msg, "error");
    }
  }
}
async function logout() {
  if (ui.getSnapshot().activity === "busy") return;
  if (ui.getSnapshot().edits === "dirty" && !(await confirmLeave())) return;
  stopPrivateWatchers();
  clearOwnerInfraCache();
  clearAnalyticsCache();
  clearWorkbenchViewState();
  state.guildId = null;
  ui.set({ edits: "clean" });
  if (isPreview()) {
    try {
      await api("/api/preview", "DELETE");
    } catch (_) {}
    clearPreviewToken();
    window.location.href = "/";
    return;
  }
  clearPreviewToken();
  try {
    const response = await fetch(authUrl("/logout"), { method: "POST", credentials: "include" });
    const data = /** @type {LogoutResponseWire} */ (await response.json());
    window.location.href = data.return_to || "/";
  } catch (_) {
    window.location.href = "/";
  }
}

/** @type {AppState} */
const state = {
  me: null,
  guilds: [],
  guildId: null,
  config: null,
  tab: "dashboard",
  configRead: { activity: "idle", error: null },
};

// Request generation fences publication; retained configuration is independent
// of read activity and the most recent read error.
let configRequest = 0;
function resetGuildConfig() {
  ++configRequest;
  state.config = null;
  state.configRead = { activity: "idle", error: null };
}

/**
 * @param {number} request
 * @param {string | null} guildId
 */
function ownsConfigRead(request, guildId) {
  return request === configRequest && guildId === state.guildId;
}

/**
 * @typedef {{
 *   job: BotActionRecord,
 *   requested: string | null,
 *   previous: { effective: string | null, guild_override: string | null },
 * }} PendingLogChannelEntry
 */
/**
 * @typedef {{
 *   timer: ReturnType<typeof setTimeout> | null,
 *   dueAt: number,
 *   retryUntil: number,
 *   attempt: number,
 *   flight: { kind: "idle" } | { kind: "running", promise: Promise<void> },
 *   generation: number,
 *   admission: number,
 * }} LogChannelPollState
 */
/** @type {Map<string, PendingLogChannelEntry>} */
const pendingLogChannelActions = new Map();
/** @type {Map<string, LogChannelPollState>} */
const logChannelPolls = new Map();
/** @type {Set<() => void>} */
const authLossCleanups = new Set();

/**
 * @param {string | null} [guildId]
 * @param {string | null} [enrollmentId]
 * @returns {WorkbenchViewState}
 */
function defaultWorkbenchView(guildId = null, enrollmentId = null) {
  return {
    guildId,
    enrollmentId,
    rules: { query: "", modeFilter: "all", selectedId: null },
    commands: { query: "", category: "all", selectedName: null },
    logs: { event: "all" },
  };
}

let workbenchView = defaultWorkbenchView();

function clearWorkbenchViewState() {
  workbenchView = defaultWorkbenchView();
}

/**
 * @param {string | null} guildId
 * @param {string | null} enrollmentId
 * @returns {WorkbenchViewState}
 */
function getWorkbenchView(guildId, enrollmentId) {
  if (workbenchView.guildId !== guildId || workbenchView.enrollmentId !== enrollmentId) {
    workbenchView = defaultWorkbenchView(guildId, enrollmentId);
  }
  return workbenchView;
}

/**
 * @template {"rules" | "commands" | "logs"} K
 * @param {string | null} guildId
 * @param {string | null} enrollmentId
 * @param {K} section
 * @param {Partial<WorkbenchViewState[K]>} patch
 * @returns {WorkbenchViewState[K]}
 */
function patchWorkbenchView(guildId, enrollmentId, section, patch) {
  const current = getWorkbenchView(guildId, enrollmentId);
  workbenchView = { ...current, [section]: { ...current[section], ...patch } };
  return workbenchView[section];
}

/** @type {{ guildId: string, caseId: string } | null} */
let pendingCase = null;
/** @type {{ guildId: string, userId: string } | null} */
let pendingMember = null;

function workspaceKey() {
  return `jmodguard.workspace:${apiBase()}:${state.me?.user.id ?? ""}`;
}

// OAuth still returns to the allowed origin. Only workspace query fields are restored.
const savedWorkspaceLocation = "jmodguard.list-before-login";
/** @type {number | null} */
let workspaceHistoryIndex = null;
let restoringWorkspaceHistory = false;
let pendingHistoryLeave = false;

/** @param {URLSearchParams} query */
function readWorkspaceLink(query) {
  const { list, guild, caseId } = readListLocation(query);
  if (list && WORKSPACE_LISTS.has(list)) return { tab: list, guild, caseId };
  const tab = query.get("tab");
  return { tab: tab && tabAccess.has(tab) ? tab : null, guild, caseId: null };
}

function rememberWorkspaceLocation() {
  const query = new URLSearchParams(location.search);
  if (!readWorkspaceLink(query).tab) return;
  try {
    window.sessionStorage.setItem(savedWorkspaceLocation, location.search);
  } catch (_) {}
}

function workspaceQueryAfterLogin() {
  const query = new URLSearchParams(location.search);
  try {
    const rawRemembered = window.sessionStorage.getItem(savedWorkspaceLocation);
    const remembered = new URLSearchParams(rawRemembered ?? "");
    window.sessionStorage.removeItem(savedWorkspaceLocation);
    if (readWorkspaceLink(query).tab) return query;
    const { tab, guild } = readWorkspaceLink(remembered);
    if (!tab || (isGuildTab(tab) && guild && !state.guilds.some((entry) => entry.id === guild))) return query;
    const config = WORKSPACE_LISTS.get(tab);
    const keys = config ? listLinkKeys(config) : ["tab", "guild"];
    for (const key of keys) {
      const rememberedValue = remembered.get(key);
      if (rememberedValue !== null) query.set(key, rememberedValue);
    }
  } catch (_) {}
  return query;
}

/**
 * @param {URLSearchParams} query
 * @param {{ guildId?: string | null, tab?: string | null }} [saved]
 * @param {string | null} [enrollmentSelection]
 */
function selectWorkspaceLink(query, saved = {}, enrollmentSelection = null) {
  const { tab, guild, caseId } = readWorkspaceLink(query);
  const available = state.guilds.filter((entry) => entry.enrolled !== false);
  const guildTab = isGuildTab(tab);
  const linkedGuilds = guildTab ? available : state.guilds;
  const linkedGuild = tab ? linkedGuilds.find((entry) => entry.id === guild) : undefined;
  const retainedEnrollment = state.guilds.find((entry) => entry.id === enrollmentSelection);
  const savedGuilds = saved.tab === "server-enrollment" ? state.guilds : available;
  state.guildId = linkedGuild?.id || retainedEnrollment?.id ||
    savedGuilds.find((entry) => entry.id === saved.guildId)?.id || available[0]?.id || null;
  state.tab = workspaceTab(tab ? (guildTab && guild && !linkedGuild ? null : tab)
    : retainedEnrollment ? "server-enrollment" : (saved.tab ?? null));
  pendingCase = linkedGuild && guild && state.tab === "cases" && caseId ? { guildId: guild, caseId } : null;
}

/**
 * @param {URLSearchParams | null} [destination]
 * @param {URLSearchParams} [query]
 */
function workspaceQuery(destination = null, query = new URLSearchParams(location.search)) {
  const { list, guild, caseId } = readListLocation(query);
  const existingList = list ? WORKSPACE_LISTS.get(list) : undefined;
  if (existingList && (list !== state.tab || guild !== state.guildId)) {
    for (const key of listLinkKeys(existingList)) query.delete(key);
  }
  query.delete("tab");
  query.delete("list");
  query.delete("guild");
  query.delete("case");
  if (state.tab) {
    const config = WORKSPACE_LISTS.get(state.tab);
    query.set(config ? "list" : "tab", state.tab);
    if (state.guildId) query.set("guild", state.guildId);
    if (config && list === state.tab && guild === state.guildId && caseId) query.set("case", caseId);
    if (destination && destination.get("list") === state.tab && destination.get("guild") === state.guildId) {
      for (const [key, value] of destination) query.set(key, value);
    }
    // Preserve each entry’s page size even after another server changes the preference.
    if (config && state.guildId) query.set("page_size", String(listPageSize(config, query.get("page_size"))));
  }
  return query;
}

/**
 * @param {URLSearchParams} query
 * @param {boolean} [push]
 */
function writeWorkspaceLocation(query, push = false) {
  const index = history.state?.workspaceIndex;
  const previousIndex = Number.isSafeInteger(index) && index >= 0 ? index : 0;
  const url = workspaceHref(query);
  const currentUrl = location.pathname + location.search + location.hash;
  // Query order alone is not a navigation.
  const previousQuery = new URLSearchParams(location.search);
  previousQuery.sort();
  const nextQuery = new URLSearchParams(query);
  nextQuery.sort();
  const changesRoute = nextQuery.toString() !== previousQuery.toString();
  if (push && changesRoute) {
    workspaceHistoryIndex = previousIndex + 1;
    history.pushState({ workspaceIndex: workspaceHistoryIndex }, "", url);
  } else {
    workspaceHistoryIndex = previousIndex;
    if (index !== previousIndex || currentUrl !== url) {
      history.replaceState({ ...history.state, workspaceIndex: workspaceHistoryIndex }, "", url);
    }
  }
}

/** @param {boolean} [push] */
function clearCaseLocation(push = false) {
  const query = new URLSearchParams(location.search);
  if (!readListLocation(query).caseId) return;
  query.delete("case");
  writeWorkspaceLocation(query, push);
}

/** @param {string | null} [enrollmentSelection] */
function restoreWorkspace(enrollmentSelection = null) {
  /** @type {{ guildId?: string | null, tab?: string | null }} */
  let saved = {};
  try {
    const raw = window.localStorage.getItem(workspaceKey());
    saved = (raw ? JSON.parse(raw) : null) || {};
  } catch (_) {
    /* Storage may be unavailable. */
  }
  const query = workspaceQueryAfterLogin();
  selectWorkspaceLink(query, saved, enrollmentSelection);
  writeWorkspaceLocation(workspaceQuery(null, query));
}

/** @param {PopStateEvent} event */
function restoreWorkspaceHistory(event) {
  const index = event.state?.workspaceIndex;
  if (index === workspaceHistoryIndex) {
    if (!pendingHistoryLeave) restoringWorkspaceHistory = false;
    return;
  }
  if (ui.getSnapshot().view !== "main-view" || workspaceHistoryIndex === null || !Number.isSafeInteger(index) || index < 0) return;
  if (pendingHistoryLeave) return;
  const apply = () => {
    flushSync(() => {
      const previousGuild = state.guildId, previousTab = state.tab;
      const query = new URLSearchParams(location.search);
      selectWorkspaceLink(query);
      writeWorkspaceLocation(workspaceQuery(null, query));
      void showWorkspacePage(previousGuild, previousTab);
    });
  };
  /**
   * @param {number} expectedIndex
   * @param {unknown} fromIndex
   */
  const reject = (expectedIndex, fromIndex) => {
    if (typeof fromIndex !== "number" || !Number.isSafeInteger(fromIndex) || fromIndex === expectedIndex) {
      restoringWorkspaceHistory = false;
      return;
    }
    // popstate is delivered after traversal. Undo only the rejected traversal,
    // leaving the current entry, drafts, and the forward stack intact.
    restoringWorkspaceHistory = true;
    history.go(expectedIndex - fromIndex);
  };
  if (ui.getSnapshot().activity === "busy") {
    reject(workspaceHistoryIndex, index);
    return;
  }
  if (ui.getSnapshot().edits !== "dirty") {
    apply();
    return;
  }
  const expectedIndex = workspaceHistoryIndex;
  restoringWorkspaceHistory = true;
  pendingHistoryLeave = true;
  confirmLeave().then((accepted) => {
    pendingHistoryLeave = false;
    const liveIndex = history.state?.workspaceIndex;
    if (!accepted) {
      reject(expectedIndex, liveIndex);
      return;
    }
    restoringWorkspaceHistory = false;
    if (liveIndex === expectedIndex) return;
    apply();
  });
}

function persistWorkspace() {
  try {
    window.localStorage.setItem(workspaceKey(), JSON.stringify({ guildId: state.guildId, tab: state.tab }));
  } catch (_) {
    /* Session still works without storage. */
  }
}

function canLeave() {
  if (ui.getSnapshot().activity === "busy") return Promise.resolve(false);
  if (ui.getSnapshot().edits !== "dirty") return Promise.resolve(true);
  return confirmLeave();
}

function markDirty() {
  ui.set({ edits: "dirty" });
}

function currentDrafts() {
  return ui.getSnapshot().drafts;
}

/**
 * @param {readonly string[] | undefined} savedFields
 * @param {string | null | undefined} group
 */
function captureDrafts(savedFields, group) {
  return Object.fromEntries(Object.entries(currentDrafts()).filter(([key, draft]) =>
    savedFields ? !savedFields.includes(key) : !group || draft.group !== group));
}

/**
 * @param {string | null} guildId
 * @param {string | null} tab
 * @param {Record<string, DraftEntry>} drafts
 * @param {string | null | undefined} enrollmentId
 */
function retainDrafts(guildId, tab, drafts, enrollmentId) {
  if (guildId !== state.guildId || tab !== state.tab) return;
  if (state.config && enrollmentId !== state.config.enrollment_id) return;
  ui.set({ drafts, edits: Object.keys(drafts).length > 0 ? "dirty" : "clean",
    pendingDrafts: state.config ? null : { guildId, tab, drafts, enrollmentId } });
}

/**
 * @template [E=unknown]
 * @param {(event: E) => unknown} handler
 * @param {E} [event]
 * @param {readonly string[]} [savedFields]
 * @param {string | null} [group]
 */
async function handleEvent(handler, event, savedFields, group) {
  if ((ui.getSnapshot().activity === "busy")) return;
  const guildId = state.guildId, tab = state.tab, enrollmentId = state.config?.enrollment_id ?? ui.getSnapshot().pendingDrafts?.enrollmentId;
  const revision = ui.getSnapshot().contentRevision;
  const discardSeq = leaveDiscardSeq;
  const drafts = captureDrafts(savedFields, group);
  try {
    const result = handler(/** @type {E} */ (event));
    if (result && typeof result === "object" && "then" in result && typeof result.then === "function") {
      setBusy(true);
      await result;
      if (revision !== ui.getSnapshot().contentRevision && discardSeq === leaveDiscardSeq) {
        retainDrafts(guildId, tab, drafts, enrollmentId);
      }
    }
  } catch (e) {
    reportApiError(e);
  } finally {
    if ((ui.getSnapshot().activity === "busy")) setBusy(false);
  }
}

/**
 * @param {string | null} previousGuild
 * @param {string | null} [previousTab]
 */
async function showWorkspacePage(previousGuild, previousTab = null) {
  if (state.guildId !== previousGuild) resetGuildConfig();
  ui.set({
    view: "main-view", pendingDrafts: null, drafts: {}, draftBaselines: {},
    copySource: null, editor: null, edits: "clean",
  });
  persistWorkspace();
  if (tabNeedsGuildConfig() && !state.config && state.configRead.activity !== "loading") {
    await loadWorkspaceConfig();
  } else if (state.tab !== previousTab || isGuildTab(state.tab)) {
    renderTab();
  }
}

/**
 * @param {string} tab
 * @param {URLSearchParams | null} [destination]
 */
function navigate(tab, destination = null) {
  if (restoringWorkspaceHistory) return false;
  return runAfterLeave(() => {
    state.tab = workspaceTab(tab);
    const query = workspaceQuery(destination);
    if (state.tab !== "cases" || destination) {
      const { caseId } = readListLocation(query);
      pendingCase = caseId && state.guildId ? { guildId: state.guildId, caseId } : null;
    }
    writeWorkspaceLocation(query, true);
    void showWorkspacePage(state.guildId);
  });
}

function isBotOwner() {
  return state.me?.is_bot_owner === true && !isPreview();
}

function isSystemAdmin() {
  return state.me?.is_system_admin === true && !isPreview();
}

// Web UI access in the selected server: "manage" (owner or Manage Server),
// or a level a server admin mapped to one of the user's Discord roles. The API
// enforces every level; hiding controls here is only presentation.
/** @returns {MeGuildAccess} */
function guildAccess() {
  const access = selectedGuild()?.access;
  return typeof access === "string" && Object.hasOwn(GUILD_ACCESS_RANK, access) ? access : "none";
}

function canEditSettings() {
  return !isPreview() && GUILD_ACCESS_RANK[guildAccess()] >= GUILD_ACCESS_RANK.settings;
}

function canManageServer() {
  return guildAccess() === "manage";
}

function canBanMembers() {
  return !isPreview() && guildAccess() !== "none" && selectedGuild()?.can_ban_members === true;
}

/** @param {Pick<WorkspaceSnapshot, "activity" | "edits">} uiState */
function workspaceStatus(uiState) {
  return workspaceStatusFor(uiState, {
    preview: isPreview(),
    access: guildAccess(),
    canEditSettings: canEditSettings(),
    canBanMembers: canBanMembers(),
  });
}

// Moderators of the selected server: a Discord moderation permission or a
// moderator-level role. The API and the bot check again for every request.
function canHandleDeletions() {
  return selectedGuild()?.can_handle_deletions === true;
}

function enrollmentUnavailable() {
  return Boolean(state.configRead.errorCode) &&
    ["guild_enrollment_inactive", "guild_enrollment_changed", "server_admin_access_denied"]
      .includes(state.configRead.errorCode ?? "");
}

/** @param {string | null | undefined} tab */
function tabAllowed(tab) {
  if (!tab) return false;
  const access = tabAccess.get(tab);
  if (!access) return false;
  if (isGuildTab(tab) && selectedGuild()?.enrolled === false) return false;
  if (access === "owner") return isBotOwner();
  if (access === "bot-servers") return isBotOwner() || isSystemAdmin();
  if (access === "enrollment") return canRequestServerEnrollment();
  if (access === "deletions") return canHandleDeletions();
  if (access === "approver") return isSystemAdmin();
  if (access === "system-logs") return isBotOwner() || isSystemAdmin();
  return GUILD_ACCESS_RANK[guildAccess()] >= GUILD_ACCESS_RANK[/** @type {MeGuildAccess} */ (access)];
}

/**
 * @param {string | null | undefined} tab
 * @returns {string | null}
 */
function workspaceTab(tab) {
  if (tab && tabAllowed(tab)) return tab;
  if (tabAllowed("dashboard")) return "dashboard";
  if (tabAllowed("deletions")) return "deletions";
  if (isSystemAdmin() && !state.me?.can_enroll_server) return "server-approvals";
  if (!isBotOwner() && canRequestServerEnrollment()) return "server-enrollment";
  return null;
}

// Deletions loads its own membership token; a moderator may have no dashboard access.
function tabNeedsGuildConfig() {
  const access = state.tab ? tabAccess.get(state.tab) : undefined;
  return Boolean(access) && Object.hasOwn(GUILD_ACCESS_RANK, /** @type {string} */ (access));
}

async function loadWorkspaceConfig() {
  // Deletions reads its own membership token; show the selected server's requests.
  if (state.tab === "deletions") {
    renderTab();
    return;
  }
  // Navigation may show an owner panel while the selected guild's read is pending.
  if (tabNeedsGuildConfig() && await loadConfig() && tabNeedsGuildConfig()) renderTab();
}

/** @type {{ kind: "absent" } | { kind: "captured", token: string }} */
let previewCapability = { kind: "absent" };

function capturedPreviewToken() {
  return previewCapability.kind === "captured" ? previewCapability.token : null;
}

function capturePreviewToken() {
  const fragment = new URLSearchParams(location.hash.replace(/^#/, ""));
  const token = fragment.get("preview");
  if (!token) return;
  // Keep an in-memory source of truth before touching browser storage. A
  // blocked sessionStorage must never silently restore the owner's write access.
  previewCapability = { kind: "captured", token };
  try {
    window.sessionStorage.setItem("jmodguard_preview", token);
  } catch (_) {
    /* The in-memory fallback remains active for this tab. */
  }
  // The tab-bound fragment remains the reload-safe source if storage later
  // disappears. Fragments are not sent in HTTP requests or Referer headers.
}

function currentPreviewToken() {
  try {
    return window.sessionStorage.getItem("jmodguard_preview") || capturedPreviewToken();
  } catch (_) {
    return capturedPreviewToken();
  }
}

function clearPreviewToken() {
  previewCapability = { kind: "absent" };
  try {
    window.sessionStorage.removeItem("jmodguard_preview");
  } catch (_) {}
  const fragment = new URLSearchParams(location.hash.replace(/^#/, ""));
  if (fragment.has("preview")) {
    fragment.delete("preview");
    const hash = fragment.toString();
    try {
      history.replaceState({}, "", location.pathname + location.search + (hash ? `#${hash}` : ""));
    } catch (_) {
      /* The following explicit navigation still drops the fragment. */
    }
  }
}

function leaveExpiredPreview() {
  clearPreviewToken();
  if (typeof window !== "undefined" && window.location) {
    if (typeof window.location.replace === "function") window.location.replace("/");
    else window.location.href = "/";
  }
}

function isPreview() {
  return !!(state.me && state.me.preview);
}

function stopPrivateWatchers() {
  readSessionEnding = true;
  if (typeof clearAnalyticsCache === "function") clearAnalyticsCache();
  clearReadCache();
  for (const dispose of authLossCleanups) dispose();
  for (const key of pendingLogChannelActions.keys()) clearPendingLogChannelEntry(key);
}

/** @param {unknown} error */
function handleAuthLoss(error) {
  if (!isUnauthenticated(error)) return false;
  stopPrivateWatchers();
  if (typeof clearOwnerInfraCache === "function") clearOwnerInfraCache();
  if (typeof clearAnalyticsCache === "function") clearAnalyticsCache();
  clearWorkbenchViewState();
  if (currentPreviewToken()) {
    showPreviewUnavailable();
    return true;
  }
  if (ui.getSnapshot().view !== "login-view") {
    if (state.tab && WORKSPACE_LISTS.has(state.tab) && state.guildId) flushPendingListSearch(state.tab, state.guildId);
    state.me = null;
    state.guilds = [];
    state.guildId = null;
    showView("login-view");
  }
  return true;
}

/** @param {unknown} error */
function reportApiError(error) {
  if (!handleAuthLoss(error)) {
    const err = /** @type {AppApiError | null} */ (error && typeof error === "object" ? error : null);
    toast(err?.message || String(error), err?.code === "save_pending" ? "info" : "error");
  }
}

/** @param {number} ms */
function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function returnFromPreview() {
  clearPreviewToken();
}

/**
 * @param {string} path
 * @param {string} [method]
 */
function pageEnrollment(path, method = "GET") {
  return pageEnrollmentFor(path, method, state.guildId, state.config?.enrollment_id);
}

/**
 * @param {string} path
 * @param {string} method
 * @returns {RequestInit & { headers: Record<string, string> }}
 */
function credentialedOpts(path, method) {
  // credentials: include so cross-origin CDN SPA (JMODGUARD_API_BASE) sends the session cookie.
  /** @type {RequestInit & { headers: Record<string, string> }} */
  const opts = { method, headers: {}, credentials: "include", cache: "no-store" };
  const enrollment = pageEnrollment(path, method);
  if (enrollment) opts.headers["x-jmodguard-enrollment"] = enrollment;
  const preview = currentPreviewToken();
  if (preview) opts.headers["x-jmodguard-preview"] = preview;
  return opts;
}

/**
 * @param {unknown} data
 * @param {number} status
 * @param {number} [retryAfterMs]
 * @returns {never}
 */
function throwApiFailure(data, status, retryAfterMs) {
  const payload = /** @type {{ error?: unknown, message?: unknown, code?: string | null } | null} */ (
    data && typeof data === "object" ? data : null
  );
  const msg = payload && (payload.error || payload.message) ? String(payload.error || payload.message) : `HTTP ${status}`;
  const error = /** @type {AppApiError} */ (apiError(msg, status, retryAfterMs));
  error.code = payload ? payload.code : undefined;
  if (error.code === "preview_expired") leaveExpiredPreview();
  else handleAuthLoss(error);
  throw error;
}

/**
 * @template [T=unknown]
 * @param {string} path
 * @param {string} [method]
 * @param {unknown} [body]
 * @param {AbortSignal} [signal]
 * @param {() => Promise<unknown>} [reconcileRecovered]
 * @returns {Promise<T>}
 */
async function api(path, method = "GET", body = null, signal, reconcileRecovered) {
  const save = ["POST", "PUT"].includes(method) &&
    /^\/api\/guilds\/\d+\/(settings|rules|badwords|known-spam|known-bad-images|commands|templates|copy|logfilters|case-delete-roles|access-roles)(?:\/|$)/.test(path) &&
    (method !== "POST" || body !== null);
  if (save) return /** @type {Promise<T>} */ (submitSave(path, method, body, signal, reconcileRecovered));
  return apiRequest(path, method, body, signal);
}

/**
 * @param {string} path
 * @param {string} method
 * @param {unknown} body
 * @param {AbortSignal} [signal]
 * @param {() => Promise<unknown>} [reconcileRecovered]
 * @returns {Promise<unknown>}
 */
async function submitSave(path, method, body, signal, reconcileRecovered) {
  // A remount reads the current role revision while retaining an unresolved
  // role draft. Match that intent by its roles, then look up the captured revision.
  const roleSave = method === "PUT" && /^\/api\/guilds\/\d+\/(case-delete-roles|access-roles)$/.test(path);
  const bodyRecord = /** @type {Record<string, unknown>} */ (body && typeof body === "object" ? body : {});
  const canonical = canonicalSaveBody(roleSave ? { roles: bodyRecord.roles } : body);
  const key = `${workspaceKey()}:save:${method}:${path}:${JSON.stringify(canonical)}`;
  const enrollment = pageEnrollment(path, method);
  /** @type {string | null} */
  let raw;
  /** @type {{ id?: unknown, enrollment?: unknown, revision?: unknown } | null} */
  let saved;
  /** @type {"submit" | "lookup"} */
  let saveMode;
  try {
    raw = window.sessionStorage.getItem(key);
    saveMode = raw !== null ? "lookup" : "submit";
  } catch (_) {
    throw new Error("Browser session storage must be available and valid to safely save changes.");
  }
  // Only a new save needs the initial read. An unresolved save already owns
  // its original revision and must remain lookup-only while that read is pending.
  if (roleSave && saveMode === "submit" && !bodyRecord.revision) {
    throw new Error("Roles have not loaded yet. Wait for them to load before saving.");
  }
  try {
    saved = raw ? JSON.parse(raw) : {
      id: (crypto.randomUUID() + crypto.randomUUID()).replaceAll("-", ""),
      enrollment,
      ...(roleSave ? { revision: bodyRecord.revision } : {}),
    };
    setSessionItemWithReadCacheFallback(window.sessionStorage, key, JSON.stringify(saved));
  } catch (_) {
    throw new Error("Browser session storage must be available and valid to safely save changes.");
  }
  if (!saved || typeof saved.id !== "string" || !/^[0-9a-f]{64}$/.test(saved.id) || saved.enrollment !== enrollment ||
    (roleSave && typeof saved.revision !== "string")) {
    if (
      await confirmAction(
        "This saved request belongs to an earlier page membership. Check its outcome before clearing it. Clear the saved request without submitting another save?",
        { title: "Clear saved request", confirmLabel: "Clear request", destructive: true },
      )
    ) {
      window.sessionStorage.removeItem(key);
    }
    throw new Error("Saved request was not submitted. Reload and review this server before saving again.");
  }
  try {
    const capturedBody = roleSave ? { ...bodyRecord, revision: saved.revision } : body;
    let result = await apiRequest(path, method, capturedBody, signal, {
      "x-jmodguard-save": saved.id,
      "x-jmodguard-save-lookup": saveMode === "lookup" ? "1" : "0",
    });
    // Specialized editors also consume fields outside config_patch. Keep the
    // identity until their current-state read succeeds, so a failed read retries
    // the acknowledgement without submitting another mutation.
    if (saveMode === "lookup" && reconcileRecovered) result = await reconcileRecovered();
    try { window.sessionStorage.removeItem(key); } catch (_) { /* A retained ID only queries its result. */ }
    // The page may already include this commit, or a newer edit. Reconcile
    // current configuration instead of applying a historical patch again.
    return saveMode === "lookup"
      ? { ...(result && typeof result === "object" ? /** @type {Record<string, unknown>} */ (result) : {}), config_patch: null }
      : result;
  } catch (error) {
    // A lookup-only attempt never submits a new save, whether or not the server answered it.
    if (saveMode === "lookup" && error && typeof error === "object") {
      /** @type {AppApiError} */ (error).saveLookup = true;
    }
    if (saveFailureState(error) === "expired") {
      try { window.sessionStorage.removeItem(key); } catch (_) { /* Keep lookup-only behavior if storage fails. */ }
    }
    if (
      saveFailureState(error) === "unknown" &&
      (await confirmAction(
        "The earlier save may already have completed, but its result is unavailable. Have you checked the current configuration and want to clear this saved request? This will not submit another save.",
        { title: "Clear saved request", confirmLabel: "Clear request", destructive: true },
      ))
    ) {
      window.sessionStorage.removeItem(key);
      throw new Error("Saved request cleared. Review the current configuration before saving again.");
    }
    throw error;
  }
}

/**
 * @template [T=unknown]
 * @param {string} path
 * @param {string} [method]
 * @param {unknown} [body]
 * @param {AbortSignal} [signal]
 * @param {Record<string, string>} [headers]
 * @returns {Promise<T>}
 */
async function apiRequest(path, method = "GET", body = null, signal, headers = {}) {
  const opts = credentialedOpts(path, method);
  Object.assign(opts.headers, headers);
  const controller = signal ? null : new AbortController();
  const timeout = controller ? setTimeout(() => controller.abort(), 30000) : null;
  opts.signal = signal || controller?.signal;
  try {
    if (body !== null) {
      opts.headers["content-type"] = "application/json";
      opts.body = JSON.stringify(body);
    }
    const res = await fetch(apiUrl(path), opts);
    const text = await res.text();
    /** @type {unknown} */
    let data = null;
    try {
      data = text ? JSON.parse(text) : null;
    } catch (_) {
      data = text;
    }
    const code = data && typeof data === "object" && "code" in data ? data.code : undefined;
    if (!res.ok || code === "save_pending") throwApiFailure(data, res.status, parseRetryAfterMs(res.headers.get("retry-after"), Number.MAX_SAFE_INTEGER / 1000));
    return /** @type {T} */ (data);
  } catch (e) {
    const errName = e && typeof e === "object" && "name" in e ? e.name : undefined;
    if (errName === "AbortError" || errName === "TimeoutError") {
      throw apiError(
        signal ? "Failed to fetch" : "Request timed out. Refresh to verify saved state before trying again.",
      );
    }
    throw e;
  } finally {
    if (timeout !== null) clearTimeout(timeout);
  }
}

/**
 * @template [T=unknown]
 * @param {string} path
 * @param {AbortSignal} [signal]
 * @returns {Promise<T>}
 */
function apiRead(path, signal) {
  return api(path, "POST", null, signal);
}

/** @param {string} path */
async function fetchPrivate(path) {
  const opts = credentialedOpts(path, "GET");
  const res = await fetch(apiUrl(path), opts);
  if (!res.ok) {
    /** @type {unknown} */
    let data = null;
    try {
      data = JSON.parse(await res.text());
    } catch (_) {}
    throwApiFailure(data, res.status);
  }
  return res.blob();
}

/**
 * @param {string} path
 * @param {string} [filename]
 */
async function downloadPrivate(path, filename) {
  const blob = await fetchPrivate(path);
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = url;
  link.download = filename || "evidence";
  link.rel = "noopener";
  document.body.appendChild(link);
  link.click();
  link.remove();
  URL.revokeObjectURL(url);
}

/**
 * @param {string} path
 * @param {string} method
 * @param {Record<string, unknown>} body
 * @returns {Promise<BotActionRecord>}
 */
async function submitBotAction(path, method, body) {
  const canonicalBody = Object.fromEntries(
    Object.keys(body)
      .sort()
      .map((key) => [key, body[key]]),
  );
  const key = `${workspaceKey()}:action:${method}:${path}:${JSON.stringify(canonicalBody)}`;
  const enrollmentId = state.config?.enrollment_id;
  const guildId = path.split("/")[3];
  if (!enrollmentId || guildId !== state.guildId)
    throw new Error("Reload this server before requesting an action.");
  /** @type {{ request_id?: unknown, enrollment_id?: unknown } | null} */
  let saved;
  try {
    const raw = window.sessionStorage.getItem(key);
    saved = raw
      ? JSON.parse(raw)
      : {
          request_id: `${Math.floor(Date.now() / 1000)}_${crypto.randomUUID()}`,
          enrollment_id: enrollmentId,
        };
    setSessionItemWithReadCacheFallback(window.sessionStorage, key, JSON.stringify(saved));
  } catch (_) {
    throw new Error("Browser session storage must be available and valid to safely submit bot actions.");
  }
  if (!saved || typeof saved.request_id !== "string" || saved.enrollment_id !== enrollmentId) {
    if (
      await confirmAction(
        "This saved request belongs to an earlier bot membership. Check Discord for its outcome. Clear the saved request without submitting another action?",
        { title: "Clear saved request", confirmLabel: "Clear request", destructive: true },
      )
    ) {
      window.sessionStorage.removeItem(key);
    }
    throw new Error(
      "Saved request was not submitted. Review the current server before making a new request.",
    );
  }
  const requestId = saved.request_id;
  /** @type {BotActionRecord} */
  let job;
  try {
    job = /** @type {BotActionRecord} */ (await api(path, method, { ...body, request_id: requestId }));
  } catch (error) {
    const err = /** @type {AppApiError | null} */ (error && typeof error === "object" ? error : null);
    if (
      ((err?.status === 410 && err.code === "action_request_expired") ||
        (err?.status === 400 && err.code === "action_request_invalid") ||
        (err?.status === 409 && err.code === "action_enrollment_changed")) &&
      (await confirmAction(
        "The earlier action may already have run, and its result may no longer be listed. Have you checked Bot actions and Discord, and want to clear this saved request? This will not submit another action.",
        { title: "Clear saved request", confirmLabel: "Clear request", destructive: true },
      ))
    ) {
      window.sessionStorage.removeItem(key);
      throw new Error(
        "Saved request cleared. Review the current state, then submit again only if another action is needed.",
      );
    }
    throw error;
  }
  if (
    !job ||
    typeof job.id !== "string" ||
    job.guild_id !== guildId ||
    job.actor_id !== state.me?.user.id ||
    job.enrollment_id !== enrollmentId ||
    botActionPhase(job) === "invalid"
  ) {
    throw new Error(
      "Action acknowledgment was invalid. Check Bot actions; retrying here will reuse the same request ID.",
    );
  }
  try {
    window.sessionStorage.removeItem(key);
  } catch (_) {
    /* Retaining the same ID is safe. */
  }
  const completed = job.state === "succeeded";
  const waiting = botActionPhase(job) === "active";
  toast(
    completed
      ? "Bot action completed. See Bot actions for details."
      : waiting
        ? "Action queued. Check Bot actions for the result."
        : `Action ${job.state}: ${job.outcome || "Check Bot actions for details."}`,
    completed ? "success" : waiting ? "info" : "error",
  );
  return job;
}

/** @param {string} event */
function logChannelRow(event) {
  return state.config?.log_channels?.find((row) => row.event === event);
}

/** @param {BotActionRecord} job */
function logChannelActionEvent(job) {
  return "event" in job.action && typeof job.action.event === "string" ? job.action.event : "";
}

/** @param {BotActionRecord} job */
function logChannelActionChannelId(job) {
  return "channel_id" in job.action && typeof job.action.channel_id === "string" ? job.action.channel_id : null;
}

/** @param {BotActionRecord} job */
function logChannelActionKey(job) {
  return `${job.guild_id}:${job.enrollment_id}:${logChannelActionEvent(job)}`;
}

/** @param {string} key */
function clearPendingLogChannelEntry(key) {
  const entry = pendingLogChannelActions.get(key);
  pendingLogChannelActions.delete(key);
  if (!entry) return;
  const groupKey = logChannelPollKey(entry.job);
  if (![...pendingLogChannelActions.values()].some(item => logChannelPollKey(item.job) === groupKey)) {
    const existingPoll = logChannelPolls.get(groupKey);
    if (existingPoll?.timer != null) clearTimeout(existingPoll.timer);
    logChannelPolls.delete(groupKey);
  }
}

/**
 * @param {WorkspaceConfig | null} config
 * @param {string | null} guildId
 */
function overlayPendingLogChannels(config, guildId) {
  if (!config?.enrollment_id) return [];
  /** @type {Array<{ key: string, entry: PendingLogChannelEntry }>} */
  const overlaid = [];
  for (const [key, entry] of pendingLogChannelActions) {
    const job = entry.job;
    if (job.guild_id !== guildId || job.enrollment_id !== config.enrollment_id) continue;
    const eventName = logChannelActionEvent(job);
    const row = config.log_channels?.find((candidate) => candidate.event === eventName);
    if (!row) continue;
    row.effective = entry.requested;
    row.guild_override = entry.requested;
    row.pending_action = { id: job.id, state: job.state, previous: entry.previous };
    overlaid.push({ key, entry });
  }
  return overlaid;
}

function renderLogChannelsPreservingDrafts() {
  if (state.tab !== "logchannels") return;
  ui.set({ pendingDrafts: {
    guildId: state.guildId, tab: state.tab, drafts: currentDrafts(), enrollmentId: state.config?.enrollment_id,
  } });
  renderTab();
}

/** @param {BotActionRecord} job */
function applyQueuedLogChannel(job) {
  if (
    !actionIsLogChannel(job) ||
    job.guild_id !== state.guildId ||
    job.enrollment_id !== state.config?.enrollment_id
  )
    return false;
  const row = logChannelRow(logChannelActionEvent(job));
  if (!row) return false;
  const active = botActionPhase(job) === "active";
  const terminal = ["succeeded", "terminal"].includes(botActionPhase(job));
  if (!active && !terminal) return false;
  const key = logChannelActionKey(job);
  const existing = pendingLogChannelActions.get(key);
  if (
    existing &&
    existing.job.id !== job.id &&
    terminal &&
    botActionPhase(existing.job) === "active"
  ) {
    // A retained request key can replay an older terminal receipt after a
    // newer request has become this row's active owner. Keep watching newer.
    return true;
  }
  const previous = existing?.previous ||
    row.pending_action?.previous || {
      effective: row.effective ?? null,
      guild_override: row.guild_override ?? null,
    };
  const requested = logChannelActionChannelId(job);
  row.effective = requested;
  row.guild_override = requested;
  if (job.state === "succeeded") {
    clearPendingLogChannelEntry(key);
    row.pending_action = null;
  } else {
    /** @type {PendingLogChannelEntry} */
    const entry = {
      job,
      requested,
      previous,
    };
    pendingLogChannelActions.set(key, entry);
    const poll = logChannelPolls.get(logChannelPollKey(job));
    if (poll && existing?.job.id !== job.id) {
      poll.attempt = 0;
      ++poll.admission;
      poll.dueAt = Math.max(poll.dueAt, Date.now() + (actionReconcileDelays[0] ?? 0));
    }
    row.pending_action = { id: job.id, state: job.state, previous };
  }
  // A snapshot started before this acknowledged request must not replace its
  // queued representation after the button has already returned success.
  ++configRequest;
  state.configRead.activity = "idle";
  state.configRead.error = null;
  return true;
}

/** @param {BotActionRecord} job */
function logChannelPollKey(job) {
  return `${job.guild_id}:${job.enrollment_id}`;
}

/** @param {BotActionRecord} job */
function logChannelPollVisible(job) {
  return document.visibilityState === "visible" && state.tab === "logchannels" &&
    state.guildId === job.guild_id && state.config?.enrollment_id === job.enrollment_id;
}

/** @param {boolean} [invalidate] */
function pauseLogChannelPolls(invalidate = false) {
  for (const poll of logChannelPolls.values()) {
    if (poll.timer !== null) clearTimeout(poll.timer);
    poll.timer = null;
    if (invalidate) ++poll.generation;
  }
}

function resumeLogChannelPolls() {
  for (const { job } of pendingLogChannelActions.values()) scheduleLogChannelReconcile(job);
}

/** @param {BotActionRecord} job */
function scheduleLogChannelReconcile(job) {
  const key = logChannelPollKey(job);
  let poll = logChannelPolls.get(key);
  if (!poll) {
    poll = { timer: null, dueAt: Date.now() + (actionReconcileDelays[0] ?? 0), retryUntil: 0, attempt: 0, flight: { kind: "idle" }, generation: 0, admission: 0 };
    logChannelPolls.set(key, poll);
  }
  if (poll.timer !== null || poll.flight.kind === "running" || !logChannelPollVisible(job) ||
    poll.attempt >= actionReconcileDelays.length) return;
  poll.timer = setTimeout(() => {
    poll.timer = null;
    if (!logChannelPollVisible(job)) return;
    if (Date.now() < poll.dueAt) {
      scheduleLogChannelReconcile(job);
      return;
    }
    const current = [...pendingLogChannelActions.values()].find(item => logChannelPollKey(item.job) === key);
    if (current) void reconcileQueuedLogChannel(current.job);
  }, Math.min(Math.max(0, poll.dueAt - Date.now()), 2147483647));
}

/**
 * @param {BotActionRecord} original
 * @returns {Promise<void>}
 */
async function reconcileQueuedLogChannel(original) {
  const entry = pendingLogChannelActions.get(logChannelActionKey(original));
  if (!entry || entry.job.id !== original.id || original.guild_id !== state.guildId ||
    original.enrollment_id !== state.config?.enrollment_id || document.visibilityState !== "visible") return;
  const key = logChannelPollKey(original);
  scheduleLogChannelReconcile(original);
  const poll = logChannelPolls.get(key);
  if (!poll) return;
  if (poll.flight.kind === "running") return poll.flight.promise;
  if (Date.now() < poll.retryUntil || ((poll.attempt > 0 || poll.admission > 0) && Date.now() < poll.dueAt)) return;
  if (poll.timer !== null) clearTimeout(poll.timer);
  poll.timer = null;
  const generation = poll.generation;
  const admission = poll.admission;
  const current = () => logChannelPolls.get(key) === poll && poll.generation === generation;
  poll.flight = { kind: "running", promise: (async () => {
    let retryUntil = 0;
    try {
      const entries = [...pendingLogChannelActions.values()].filter(item => logChannelPollKey(item.job) === key);
      /** @type {readonly BotActionRecord[]} */
      const jobs = entries.some(item => botActionPhase(item.job) === "active")
        ? /** @type {readonly BotActionRecord[]} */ (await apiRead(`/api/guilds/${original.guild_id}/actions`))
        : [];
      for (const item of entries) {
        if (!current() || document.visibilityState !== "visible") break;
        try {
          await reconcileLogChannelEntry(item.job, jobs, current);
        } catch (error) {
          if (isUnauthenticated(error)) throw error;
          // One unavailable mapping must not strand other terminal receipts.
          const retryMs = apiErrorRetryAfterMs(error);
          retryUntil = Math.max(retryUntil, Date.now() + retryMs);
        }
      }
    } catch (error) {
      if (isUnauthenticated(error)) return;
      const retryMs = apiErrorRetryAfterMs(error);
      retryUntil = Math.max(retryUntil, Date.now() + retryMs);
    } finally {
      poll.flight = { kind: "idle" };
      if (logChannelPolls.get(key) === poll) {
        if (poll.admission === admission) ++poll.attempt;
        poll.retryUntil = retryUntil;
        poll.dueAt = Math.max(Date.now() + (actionReconcileDelays[poll.attempt] || 0), retryUntil);
        if (poll.attempt >= actionReconcileDelays.length && current())
          toast("Could not confirm the log-channel result. See Bot actions for details.", "info");
        else scheduleLogChannelReconcile(original);
      }
    }
  })() };
  return poll.flight.promise;
}

/**
 * @param {BotActionRecord} original
 * @param {readonly BotActionRecord[]} jobs
 * @param {() => boolean} current
 */
async function reconcileLogChannelEntry(original, jobs, current) {
  const key = logChannelActionKey(original);
  const eventName = logChannelActionEvent(original);
  let entry = pendingLogChannelActions.get(key);
  let row = logChannelRow(eventName);
  if (
    !current() ||
    !entry ||
    entry.job.id !== original.id ||
    !row?.pending_action ||
    row.pending_action.id !== original.id ||
    original.guild_id !== state.guildId ||
    original.enrollment_id !== state.config?.enrollment_id
  )
    return;
  const originalTerminal = ["succeeded", "terminal"].includes(botActionPhase(original));
  /** @type {BotActionRecord | undefined} */
  let job = original;
  if (!originalTerminal) {
    job = jobs.find((candidate) => candidate.id === original.id);
    entry = pendingLogChannelActions.get(key);
    row = logChannelRow(eventName);
    if (
      !current() ||
      !entry ||
      entry.job.id !== original.id ||
      !row?.pending_action ||
      row.pending_action.id !== original.id ||
      original.guild_id !== state.guildId ||
      original.enrollment_id !== state.config?.enrollment_id
    )
      return;
  }
  if (!job || botActionPhase(job) === "active") {
    if (job) {
      entry.job = job;
      row.pending_action.state = job.state;
    }
    return;
  }
  // A newer request for this event owns the row now; never let an older
  // terminal receipt overwrite or roll it back.
  if (row.pending_action?.id !== original.id) return;
  entry.job = job;
  row.pending_action.state = job.state;
  if (job.state === "succeeded") {
    clearPendingLogChannelEntry(key);
    row.pending_action = null;
    renderLogChannelsPreservingDrafts();
    toast("Log channel saved", "success");
    return;
  }

  /** @type {LogChannelDetailResponseWire} */
  let authoritative;
  try {
    authoritative = /** @type {LogChannelDetailResponseWire} */ (
      await apiRead(
        `/api/guilds/${original.guild_id}/logchannels/${encodeURIComponent(eventName)}`,
      )
    );
  } catch (error) {
    if (isUnauthenticated(error)) return;
    if (current()) renderLogChannelsPreservingDrafts();
    throw error;
  }
  entry = pendingLogChannelActions.get(key);
  row = logChannelRow(eventName);
  if (
    !current() ||
    !entry ||
    entry.job.id !== original.id ||
    !row?.pending_action ||
    original.guild_id !== state.guildId ||
    original.enrollment_id !== state.config?.enrollment_id
  )
    return;
  if (row.pending_action?.id !== original.id) return;
  row.effective = authoritative.effective;
  row.guild_override = authoritative.guild_override;
  clearPendingLogChannelEntry(key);
  row.pending_action = null;
  renderLogChannelsPreservingDrafts();
  toast(`Log-channel action ${job.state}: ${job.outcome || "the saved mapping was not changed"}`, "error");
}

/**
 * @param {() => boolean} isCurrent
 * @returns {Promise<MeResponseWire | undefined>}
 */
async function waitForApiMe(isCurrent) {
  /** @type {{ kind: "unused" } | { kind: "running", startedAt: number }} */
  let warmup = { kind: "unused" };
  /** @type {{ kind: "unused" } | { kind: "running", startedAt: number }} */
  let reachability = { kind: "unused" };
  let delay = 500;
  let startupDisplay = "unshown";
  while (isCurrent()) {
    const attemptStarted = Date.now();
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), ORIGIN_REACHABILITY_BUDGET_MS);
    try {
      const me = /** @type {MeResponseWire} */ (await apiRead("/api/me", controller.signal));
      return me;
    } catch (e) {
      if (!isCurrent()) return undefined;
      if (!isOriginStarting(e)) throw e;
      const err = /** @type {AppApiError | null} */ (e && typeof e === "object" ? e : null);
      const now = Date.now();
      if (isApiWarmup(e)) {
        reachability = { kind: "unused" };
        if (warmup.kind === "unused") warmup = { kind: "running", startedAt: attemptStarted };
        if (now - warmup.startedAt >= API_WARMUP_BUDGET_MS) {
          throw apiError(originGaveUpMessage(e), err?.status || 0, 0);
        }
      } else {
        if (reachability.kind === "unused") reachability = { kind: "running", startedAt: attemptStarted };
        if (now - reachability.startedAt >= ORIGIN_REACHABILITY_BUDGET_MS) {
          throw apiError(originGaveUpMessage(e), err?.status || 0, 0);
        }
      }
      if (startupDisplay === "unshown") {
        startupDisplay = "shown";
        showView("startup-view");
        setStartupStatus("Waiting for the API to finish starting…");
      }
      await sleep(Math.max(err?.retryAfterMs || 0, delay));
      delay = Math.min(Math.floor(delay * 1.5), 2000);
    } finally {
      clearTimeout(timer);
    }
  }
  return undefined;
}

/** @returns {Promise<boolean | undefined>} */
async function loadConfig() {
  const guildId = state.guildId;
  const request = ++configRequest;
  if (guildAccess() === "none") {
    renderTab();
    return;
  }
  state.configRead.activity = "loading";
  state.configRead.error = null;
  state.configRead.errorCode = null;
  if (!state.config) renderTab();
  try {
    const config = /** @type {WorkspaceConfig} */ (await apiRead(`/api/guilds/${guildId}/config`));
    if (!ownsConfigRead(request, guildId)) return;
    if (state.config && state.config.enrollment_id !== config.enrollment_id) {
      ui.set({ pendingDrafts: null, drafts: {}, draftBaselines: {}, copySource: null, edits: "clean" });
      for (const [key, entry] of pendingLogChannelActions) {
        if (entry.job.guild_id === guildId && entry.job.enrollment_id !== config.enrollment_id) {
          clearPendingLogChannelEntry(key);
        }
      }
      toast("Bot membership changed. Configuration reloaded; review it before making changes.", "info");
    }
    state.config = config;
    for (const { entry } of overlayPendingLogChannels(config, guildId)) scheduleLogChannelReconcile(entry.job);
    return true;
  } catch (e) {
    if (!ownsConfigRead(request, guildId)) return;
    if (isUnauthenticated(e)) return;
    state.config = null;
    ui.set({ editor: null });
    const err = /** @type {AppApiError | null} */ (e && typeof e === "object" ? e : null);
    state.configRead.error = err?.message || String(e);
    state.configRead.errorCode = err?.code;
    if (tabNeedsGuildConfig()) toast("Could not refresh configuration: " + state.configRead.error, "error");
  } finally {
    if (request === configRequest) {
      state.configRead.activity = "idle";
      if (state.configRead.error && tabNeedsGuildConfig()) renderTab();
    }
  }
}

function selectedGuild() {
  return state.guilds.find((g) => g.id === state.guildId);
}

/** @param {unknown} res */
function applyConfigPatch(res) {
  const patch = res && typeof res === "object" && "config_patch" in res ? res.config_patch : null;
  const config = state.config;
  if (!patch || typeof patch !== "object" || !config) return false;
  const typedPatch = /** @type {import("./config-patch.js").ConfigPatch} */ (patch);
  const mutableConfig = /** @type {import("./config-patch.js").MutableGuildConfig} */ (/** @type {unknown} */ (config));
  const spamList = typedPatch.kind === "known_spam" || typedPatch.kind === "known_bad_images";
  if (spamList && !applySpamListPatch(mutableConfig, typedPatch, state.guildId ?? "")) return false;
  // Any snapshot requested before this acknowledged commit is now stale.
  ++configRequest;
  state.configRead.activity = "idle";
  state.configRead.error = null;
  if (spamList) return true;
  return applyConfigMutationPatch(mutableConfig, typedPatch);
}

/**
 * @template T
 * @param {() => Promise<T>} work
 * @param {(res: T) => void} [onSuccess]
 * @param {string} [capturedGuild]
 */
async function reloadAfter(work, onSuccess, capturedGuild) {
  const request = configRequest;
  const enrollment = state.config?.enrollment_id;
  const user = state.me?.user.id;
  const res = await work();
  const scoped = capturedGuild !== undefined;
  if (scoped && (state.guildId !== capturedGuild || state.me?.user.id !== user)) return;
  const canPatch = !scoped || (request === configRequest &&
    state.configRead.activity !== "loading" && state.config?.enrollment_id === enrollment);
  if (!(canPatch && applyConfigPatch(res)) && !(await loadConfig())) return;
  if (onSuccess) onSuccess(res);
  renderTab();
}

/** @param {BotActionRecord} job */
function actionCanCancel(job) {
  return actionCanCancelFor(job, {
    isPreview: isPreview(),
    canEditSettings: canEditSettings(),
    canManageServer: canManageServer(),
    canBanMembers: canBanMembers(),
  });
}

/**
 * @param {React.Ref<HTMLSelectElement>} ref
 * @param {string} [guildLabel]
 * @param {string} [globalLabel]
 * @param {boolean} [allowGlobal]
 * @param {string} [draftKey]
 * @param {(event: React.ChangeEvent<HTMLSelectElement>) => void} [onChange]
 */
function scopeSelect(
  ref,
  guildLabel = "This server only",
  globalLabel = "Global (all servers)",
  allowGlobal = true,
  draftKey,
  onChange,
) {
  return h(
    FieldSelect,
    { ref, draftKey, defaultValue: "guild", onChange: /** @type {DraftControlProps["onChange"]} */ (onChange) },
    h("option", { value: "guild" }, guildLabel),
    allowGlobal && isBotOwner() && h("option", { value: "global" }, globalLabel),
  );
}
/** @type {WeakMap<object, number>} */
const itemKeys = new WeakMap();
let nextItemKey = 0;
/**
 * @param {object} item
 * @returns {number}
 */
function itemKey(item) {
  let id = itemKeys.get(item);
  if (id === undefined) {
    id = ++nextItemKey;
    itemKeys.set(item, id);
  }
  return id;
}
let readSessionEnding = false;
const {
  readCacheKey,
  rememberRead,
  cachedRead,
  storeRead,
  discardRead,
  clearReadCache,
} = createReadCache({
  getStorage: () => window.sessionStorage,
  getApiBase: () => apiBase(),
  getUserId: () => state.me?.user?.id,
  isPreview,
  isSessionEnding: () => readSessionEnding,
  stringify: (value) => JSON.stringify(value),
  parse: (text) => JSON.parse(text),
});

/**
 * @template [T=unknown]
 * @typedef {{
 *   identity?: string,
 *   loading?: boolean,
 *   data?: T | null,
 *   error?: Error | null,
 *   refreshError?: Error | null,
 *   accessFailed?: boolean,
 *   revalidating?: boolean,
 *   updatedAt?: number | null,
 *   canceled?: boolean,
 *   progress?: ListProgressValue | null,
 * }} CachedReadState
 */

/**
 * @template [T=unknown]
 * @param {string | null} path
 * @param {string} shape
 * @param {{
 *   listSize?: ListPageSize,
 *   holdBackgroundResult?: boolean,
 *   cache?: boolean,
 * }} [options]
 * @returns {{
 *   loading: boolean,
 *   data: T | null,
 *   error: Error | null,
 *   refreshError?: Error | null,
 *   accessFailed?: boolean,
 *   revalidating?: boolean,
 *   updatedAt?: number | null,
 *   canceled?: boolean,
 *   progress: ListProgressValue | null,
 *   cancel: () => void,
 *   refresh: () => void,
 * }}
 */
function useCachedApiRead(path, shape, { listSize, holdBackgroundResult = false, cache = true } = {}) {
  const safePath = path ?? "";
  const enrollment = pageEnrollment(safePath, "POST");
  const readKey = readCacheKey(safePath, listSize, enrollment);
  // A view can require fresh rows while still using scheduled revalidation.
  const cacheKey = cache ? readKey : null;
  const identity = readKey ?? JSON.stringify([safePath, listSize, enrollment]);
  const poll = Boolean(readKey) || isPreview();
  const [result, setResult] = useState(/** @type {CachedReadState<T> | null} */ (null));
  const controls = useRef(/** @type {{ cancel: () => void, refresh: () => void } | null} */ (null));
  const holdResult = useRef(holdBackgroundResult);
  useLayoutEffect(() => { holdResult.current = holdBackgroundResult; }, [holdBackgroundResult]);

  // Read a matching snapshot before the first output. The effect owns all
  // further publication and storage changes for this identity.
  const initialCopy = result?.identity !== identity && cacheKey ? cachedRead(cacheKey, shape) : null;
  /** @type {CachedReadState<T>} */
  const shown = result?.identity === identity
    ? result
    : initialCopy
      ? { data: /** @type {T} */ (initialCopy.data), updatedAt: initialCopy.at }
      : { loading: true };

  useEffect(() => {
    if (!path || readSessionEnding) return undefined;
    const currentPath = path;
    const [endpoint = "", query = ""] = currentPath.split("?", 2);
    /** @type {{ at: number, data: Record<string, unknown> } | null} */
    let snapshot = cacheKey ? cachedRead(cacheKey, shape) : null;
    if (snapshot && cacheKey) rememberRead(cacheKey, snapshot);
    /** @type {{ cancel: () => void } | null} */
    let active = null;
    /** @type {ReturnType<typeof setTimeout> | null} */
    let timer = null;
    let nextAt = Date.now();
    let disposed = false;
    /** @param {Partial<CachedReadState<T>>} [fields] */
    const show = (fields = {}) => setResult({
      identity,
      data: /** @type {T | undefined} */ (snapshot?.data),
      updatedAt: snapshot?.at,
      ...fields,
    });
    const clearTimer = () => {
      if (timer !== null) clearTimeout(timer);
      timer = null;
    };
    const cancelActive = () => {
      const request = active;
      active = null;
      request?.cancel();
    };
    const schedule = () => {
      clearTimer();
      if (disposed || !poll || active || document.visibilityState !== "visible" || !Number.isFinite(nextAt)) return;
      const delay = nextAt - Date.now();
      if (delay <= 0) void start(true);
      else timer = setTimeout(schedule, delay);
    };
    /** @param {boolean} background */
    async function start(background) {
      if (disposed || (background && active)) return;
      clearTimer();
      cancelActive();
      const controller = new AbortController();
      const { signal } = controller;
      const timeout = listSize === undefined ? setTimeout(() => controller.abort(), 30000) : null;
      const request = { cancel() {
        if (timeout !== null) clearTimeout(timeout);
        controller.abort();
      } };
      active = request;
      const copy = cacheKey || (!cache && background) ? snapshot : null;
      show({
        data: /** @type {T | undefined} */ (copy?.data),
        updatedAt: copy?.at,
        loading: !copy,
        revalidating: Boolean(copy),
        progress: listSize !== undefined ? listLoadProgress(listSize) : null,
      });
      /**
       * @param {string} url
       * @param {AbortSignal} [requestSignal]
       */
      const read = async (url, requestSignal) => {
        const data = await apiRequest(url, "POST", null, requestSignal,
          enrollment ? { "x-jmodguard-enrollment": enrollment } : {});
        if (!validDisplayRead(data, shape)) throw new Error("The API returned an invalid display response.");
        return /** @type {Record<string, unknown>} */ (data);
      };
      const holdsBackgroundResult = () => background && snapshot !== null && holdResult.current;
      try {
        const data = listSize === undefined
          ? await read(currentPath, signal)
          : await readListPage({
              read, path: endpoint, query, collection: shape, size: listSize, signal,
              beforeChunk: background ? () => waitForReadVisibility(signal) : undefined,
              // The first scoped read still detects access loss. The editor only
              // prevents dispatching subsequent chunks that cannot be published.
              shouldContinue: background ? () => !holdsBackgroundResult() : undefined,
              onProgress: (progress) => {
                if (active === request) setResult((current) => ({ ...current, progress }));
              },
            });
        if (active !== request) return;
        signal.throwIfAborted();
        // A normal data refresh must not remove an inline reason editor. The
        // access-failure path below still clears the restricted snapshot.
        if (data !== null && !holdsBackgroundResult()) {
          const at = Date.now();
          snapshot = { at, data };
          if (cacheKey) storeRead(cacheKey, data, at);
        }
        show();
      } catch (error) {
        if (active !== request) return;
        const failure = /** @type {AppApiError} */ (
          signal.aborted
            ? apiError("Request timed out. Refresh to verify saved state before trying again.")
            : error instanceof Error
              ? error
              : new Error(String(error))
        );
        const accessFailed = readAccessFailed(failure, enrollment);
        const { status, code } = failure;
        const canKeep = Boolean(cacheKey) && !accessFailed &&
          (!status || status === 408 || status === 429 || status >= 500 || code === "list_deadline");
        if (cacheKey && accessFailed) clearReadCache();
        if (snapshot && canKeep) {
          show({ refreshError: failure });
        } else {
          if (cacheKey && !accessFailed) discardRead(cacheKey);
          snapshot = null;
          show({ error: failure, accessFailed });
        }
      } finally {
        if (timeout !== null) clearTimeout(timeout);
        if (active === request) {
          active = null;
          nextAt = Date.now() + READ_REFRESH_MS;
          schedule();
        }
      }
    }

    const dispose = () => {
      disposed = true;
      clearTimer();
      cancelActive();
      document.removeEventListener("visibilitychange", schedule);
      authLossCleanups.delete(stop);
      controls.current = null;
    };
    const stop = () => {
      dispose();
      snapshot = null;
      show({ loading: true });
    };
    controls.current = {
      cancel: () => {
        cancelActive();
        clearTimer();
        nextAt = Infinity;
        setResult({ identity, canceled: true });
      },
      refresh: () => { void start(false); },
    };
    authLossCleanups.add(stop);
    if (poll) document.addEventListener("visibilitychange", schedule);
    if (snapshot) schedule();
    else void start(false);
    return dispose;
  }, [path, shape, listSize, enrollment, cache, cacheKey, identity, poll]);

  return {
    loading: Boolean(shown.loading),
    data: shown.data ?? null,
    error: shown.error ?? null,
    refreshError: shown.refreshError,
    accessFailed: shown.accessFailed,
    revalidating: shown.revalidating,
    updatedAt: shown.updatedAt ?? null,
    canceled: shown.canceled,
    progress: shown.progress ?? null,
    cancel: () => controls.current?.cancel(),
    refresh: () => controls.current?.refresh(),
  };
}

/**
 * @template [T=unknown]
 * @typedef {{
 *   kind: "loading" | "loaded" | "failed" | "canceled",
 *   path?: string,
 *   data?: T | null,
 *   error?: Error | null,
 *   progress?: ListProgressValue | null,
 * }} ApiReadState
 */

/**
 * @template [T=unknown]
 * @param {string | null} path
 * @param {{
 *   retainData?: boolean,
 *   listSize?: ListPageSize,
 *   collection?: string,
 * }} [options]
 * @returns {{
 *   loading: boolean,
 *   data: T | null,
 *   error: Error | null,
 *   progress: ListProgressValue | null,
 *   canceled: boolean,
 *   cancel: () => void,
 *   refresh: () => void,
 * }}
 */
function useApiRead(path, { retainData = false, listSize, collection } = {}) {
  const [revision, setRevision] = useState(0);
  const [result, setResult] = useState(/** @type {ApiReadState<T>} */ ({ kind: "loading" }));
  const cancel = useRef(/** @type {(() => void) | null} */ (null));
  useEffect(() => {
    if (!path) return undefined;
    const controller = new AbortController();
    let publication = "current";
    const timeout = collection ? null : setTimeout(() => controller.abort(), 30000);
    setResult((current) => {
      const retained = retainData && current.path === path && current.data != null;
      // A pending retry does not make the retained snapshot fresh again.
      return {
        kind: "loading", path, data: retained ? current.data : null, error: retained ? current.error : null,
        progress: listSize !== undefined ? listLoadProgress(listSize) : null,
      };
    });
    const [endpoint = "", query = ""] = path.split("?", 2);
    const read = collection
      ? /** @type {Promise<T>} */ (
          readListPage({
            read: (url, signal) => /** @type {Promise<Record<string, unknown>>} */ (apiRead(url, signal)),
            path: endpoint,
            query,
            collection,
            size: listSize ?? "",
            signal: controller.signal,
            onProgress: (progress) => {
              if (publication === "current") setResult((current) => ({ ...current, progress }));
            },
          })
        )
      : /** @type {Promise<T>} */ (apiRead(path, controller.signal));
    cancel.current = () => {
      publication = "disposed";
      controller.abort();
      setResult({ kind: "canceled", path });
    };
    read
      .then((data) => {
        if (publication === "current") setResult({ kind: "loaded", path, data });
      })
      .catch((error) => {
        if (publication === "current")
          setResult((current) => ({
            ...current,
            kind: "failed",
            progress: null,
            error: controller.signal.aborted
              ? apiError("Request timed out. Refresh to verify saved state before trying again.")
              : error instanceof Error
                ? error
                : new Error(String(error)),
          }));
      })
      .finally(() => { if (timeout !== null) clearTimeout(timeout); });
    return () => {
      publication = "disposed";
      if (timeout !== null) clearTimeout(timeout);
      controller.abort();
    };
  }, [path, revision, retainData, collection, listSize]);
  return {
    loading: Boolean(path) && result.kind === "loading",
    data: retainData ? (result.path === path ? result.data ?? null : null) : result.kind === "loaded" ? result.data ?? null : null,
    error: retainData ? (result.path === path ? result.error ?? null : null) : result.kind === "failed" ? result.error ?? null : null,
    progress: result.progress ?? null,
    canceled: result.kind === "canceled",
    cancel: () => cancel.current?.(),
    refresh: () => setRevision((value) => value + 1),
  };
}


capturePreviewToken();
root.render(h(App));
init();
