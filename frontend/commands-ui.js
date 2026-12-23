/**
 * Commands workbench tab (tabCommands, CommandEnabledSwitch,
 * CommandWorkbenchInspector) and command editor modal (CommandEditor,
 * CommandBehaviorField, CommandStep).
 */
import React, { useEffect, useRef, useState } from "react";
import { apiErrorMessage } from "./api-client.js";
import { Badge, Table } from "../tools/webui/mantine.js";
import {
  COMMAND_BEHAVIORS,
  COMMAND_PERMISSIONS,
  PLAN_STEP_LABELS,
  REACT_EMOJI,
  STEP_TIMEOUT_MAX,
  commandAccessRows,
  commandDetailRows,
  commandDoesRows,
  commandFormError,
  commandSummaryText,
  deleteDaysLabel,
  logEventLabel,
  numberValue,
  permissionLabel,
  planStepFor,
} from "./command-model.js";
import { canonicalEqual } from "./rule-model.js";
import { AdministratorSection, settingChanges } from "./rules-ui.js";
import {
  DataTable,
  Field,
  FieldSwitch,
  GoodToKnow,
  Label,
  ModalDialogShell,
  SentinelCard,
  field,
  helpTooltip,
  pageHeader,
} from "./ui-primitives.js";

const h = React.createElement;

/**
 * @typedef {import("./api-types.d.ts").CommandConfigRowWire} CommandConfigRowWire
 * @typedef {import("./api-types.d.ts").CommandDefWire} CommandDefWire
 * @typedef {import("./api-types.d.ts").GuildConfigResponseWire} GuildConfigResponseWire
 * @typedef {import("./command-model.js").CommandBehaviorFieldSpec} CommandBehaviorFieldSpec
 * @typedef {import("./command-model.js").PlanStep} PlanStep
 * @typedef {import("./rule-model.js").DetailRow} DetailRow
 */

/**
 * @typedef {{
 *   name: string,
 *   aliases: string[],
 *   category: string,
 *   description: string,
 *   usage: string,
 *   enabled: boolean,
 *   permission: string,
 *   roles: string[],
 *   grant_roles: string[],
 *   channels: string[],
 *   cooldown_secs: number | "",
 *   behavior: { kind: string, params?: Record<string, unknown> & { steps?: PlanStep[] } },
 *   response: string,
 *   log_event: string,
 * }} CommandDraft
 */

/**
 * @typedef {{
 *   commands: {
 *     query: string,
 *     category: string,
 *     selectedName: string | null,
 *   },
 * }} CommandsWorkbenchViewState
 */

/**
 * @typedef {import("./id-picker-ui.js").ServerNamesState} ServerNamesDirectory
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
 *   variant?: string,
 *   color?: string,
 *   size?: string,
 *   hidden?: boolean,
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 *   children?: React.ReactNode,
 * }} CommandsActionButtonProps
 */

/**
 * @typedef {{
 *   action: keyof typeof import("./icons.js").ACTION_ICONS,
 *   label: string,
 *   className?: string,
 *   "aria-pressed"?: "true" | "false",
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 * }} CommandsIconButtonProps
 */

/**
 * @typedef {{
 *   type?: string,
 *   size?: string,
 *   className?: string,
 *   min?: number,
 *   max?: number,
 *   step?: number,
 *   maxLength?: number,
 *   readOnly?: boolean,
 *   defaultValue?: string | number,
 *   value?: string,
 *   placeholder?: string,
 *   "aria-label"?: string,
 *   "data-search"?: boolean,
 *   "data-no-draft"?: boolean,
 *   onChange?: (event: React.ChangeEvent<HTMLInputElement>) => void,
 *   onInput?: (event: React.FormEvent<HTMLInputElement>) => void,
 * }} CommandsFieldInputProps
 */

/**
 * @typedef {{
 *   size?: string,
 *   rows?: number,
 *   defaultValue?: string,
 *   placeholder?: string,
 *   onInput?: (event: React.FormEvent<HTMLTextAreaElement>) => void,
 * }} CommandsFieldTextareaProps
 */

/**
 * @typedef {{
 *   size?: string,
 *   className?: string,
 *   defaultValue?: string,
 *   value?: string,
 *   "aria-label"?: string,
 *   "data-no-draft"?: boolean,
 *   onChange?: (event: React.ChangeEvent<HTMLSelectElement>) => void,
 *   children?: React.ReactNode,
 * }} CommandsFieldSelectProps
 */

/**
 * @typedef {{
 *   title: string,
 *   hint?: string | null,
 *   children?: React.ReactNode,
 * }} EditorSectionProps
 */

/**
 * @typedef {{
 *   text: string,
 * }} RuleSummaryProps
 */

/**
 * @typedef {{
 *   kind: "role" | "channel" | "user",
 *   label: string,
 *   hint?: string,
 *   idLabel?: string,
 *   ids: string[],
 *   names: ServerNamesDirectory,
 *   rememberUser?: (id: string, name: string) => void,
 *   onChange: () => void,
 *   pending: Set<import("./id-picker-ui.js").PendingIdFlushFn>,
 *   single?: boolean,
 * }} CommandsIdPickerProps
 */

/**
 * @typedef {{
 *   ActionButton: React.ComponentType<CommandsActionButtonProps>,
 *   DetailRows: React.ComponentType<{ rows: readonly DetailRow[], names: ServerNamesDirectory }>,
 *   DetailValue: React.ComponentType<{ row: DetailRow, names: ServerNamesDirectory }>,
 *   EditorSection: React.ComponentType<EditorSectionProps>,
 *   FieldInput: React.ComponentType<CommandsFieldInputProps>,
 *   FieldSelect: React.ComponentType<CommandsFieldSelectProps>,
 *   FieldTextarea: React.ComponentType<CommandsFieldTextareaProps>,
 *   IconButton: React.ComponentType<CommandsIconButtonProps>,
 *   IdPicker: React.ComponentType<CommandsIdPickerProps>,
 *   InspectorViews: React.ComponentType<{ label: string, summary: string, pane: string, setPane: (pane: string) => void }>,
 *   RuleSummary: React.ComponentType<RuleSummaryProps>,
 *   api: (path: string, method?: string, body?: unknown) => Promise<unknown>,
 *   canManageServer: () => boolean,
 *   closeOverlay: () => void,
 *   confirmAction: (message: string, options?: ConfirmActionOptions) => Promise<boolean>,
 *   editCommand: (record: CommandConfigRowWire | null) => void,
 *   flushPendingIds: (pending: Set<import("./id-picker-ui.js").PendingIdFlushFn>) => boolean,
 *   getConfig: () => Pick<GuildConfigResponseWire, "enrollment_id" | "settings" | "commands" | "event_types"> & { readonly log_channels?: readonly { readonly event: string }[] },
 *   getGuildId: () => string,
 *   getWorkbenchView: (guildId: string, enrollmentId: string | null) => CommandsWorkbenchViewState,
 *   handleEvent: (work: () => unknown, event?: unknown) => Promise<void>,
 *   isBotOwner: () => boolean,
 *   isPreview: () => boolean,
 *   itemKey: (item: object) => number,
 *   markDirty: () => void,
 *   patchWorkbenchView: (guildId: string, enrollmentId: string | null, section: "commands", patch: Partial<CommandsWorkbenchViewState["commands"]>) => void,
 *   reloadAfter: <T>(work: () => Promise<T>, onSuccess?: (res: T) => void, capturedGuild?: string) => Promise<void>,
 *   ruleNamesHint: (names: ServerNamesDirectory) => string | null,
 *   runAfterLeave: (work: () => unknown) => void,
 *   scopeSelect: (
 *     ref: React.Ref<HTMLSelectElement>,
 *     guildLabel?: string,
 *     globalLabel?: string,
 *     allowGlobal?: boolean,
 *     draftKey?: string,
 *     onChange?: (event: React.ChangeEvent<HTMLSelectElement>) => void,
 *   ) => React.ReactElement,
 *   toast: (message: string, kind?: "info" | "success" | "error") => void,
 *   trackDraft: (event: React.FormEvent<HTMLElement>) => void,
 *   useServerNames: (userIds: readonly string[], readNames?: boolean) => [ServerNamesDirectory, (id: string, name: string) => void],
 * }} CommandsDeps
 */

/**
 * @param {string} kind
 * @returns {import("./command-model.js").CommandBehaviorSpec | undefined}
 */
function behaviorSpec(kind) {
  return Object.hasOwn(COMMAND_BEHAVIORS, kind)
    ? COMMAND_BEHAVIORS[/** @type {import("./api-types.d.ts").BuiltinCommandBehaviorKind} */ (kind)]
    : undefined;
}

/**
 * Bind Commands tab and CommandEditor modal to workspace runtime helpers.
 *
 * @param {CommandsDeps} deps
 */
export function createCommandsTab(deps) {
  const {
    ActionButton,
    DetailRows,
    DetailValue,
    EditorSection,
    FieldInput,
    FieldSelect,
    FieldTextarea,
    IconButton,
    IdPicker,
    InspectorViews,
    RuleSummary,
    api,
    canManageServer,
    closeOverlay,
    confirmAction,
    editCommand,
    flushPendingIds,
    getConfig,
    getGuildId,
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
  } = deps;

  // This server's own row for a command. In the global workspace every row is the global one.
  /** @param {CommandConfigRowWire} record */
  const serverRow = (record) => (getGuildId() === "0" ? null : record.guild_override);

  /** @param {{ record: CommandConfigRowWire }} props */
  function SourceBadge({ record }) {
    const [text, tone = ""] = serverRow(record) && (record.builtin || record.global)
      ? ["server override"]
      : record.builtin
        ? ["shipped default", "badge-info"]
        : !record.global
          ? ["server only"]
          : [getGuildId() === "0" ? "global" : "inherited from global", "badge-info"];
    return h(Badge, { component: "span", className: `badge ${tone}` }, text);
  }

  /** @param {{ enabled: boolean }} props */
  function StateBadge({ enabled }) {
    return h(Badge, { component: "span", className: `badge ${enabled ? "badge-success" : "badge-error"}` }, enabled ? "enabled" : "disabled");
  }

  /** @param {{ record: CommandConfigRowWire, enabled: boolean, scope: "guild" | "global", label?: string }} props */
  function CommandEnabledSwitch({ record, enabled, scope, label }) {
    const [pending, setPending] = useState(/** @type {boolean | null} */ (null));
    const [error, setError] = useState("");
    return h(
      "div",
      {},
      h(FieldSwitch, {
        ...(label ? { label, className: "toggle-label" } : { "aria-label": `Enable /${record.name}` }),
        "data-no-draft": true,
        checked: pending ?? enabled,
        disabled: pending !== null,
        onChange: (/** @type {React.ChangeEvent<HTMLInputElement>} */ event) => {
          const nextEnabled = event.target.checked;
          return handleEvent(async () => {
            setPending(nextEnabled);
            setError("");
            try {
              await reloadAfter(() =>
                api(
                  `/api/guilds/${getGuildId()}/commands/${encodeURIComponent(record.name)}`,
                  "PUT",
                  { scope, enabled: nextEnabled },
                ),
              );
            } catch (err) {
              const message = apiErrorMessage(err) || String(err);
              setError(message);
            } finally {
              setPending(null);
            }
          }, event);
        },
      }),
      error && h("p", { className: "err", role: "alert" }, error),
    );
  }

  // What clearing this server's row does, or null when it has none: a built-in or global command
  // goes back to its default, and a command made here is gone.
  /** @param {CommandConfigRowWire} record */
  function clearLabel(record) {
    if (!record.builtin && (!record.global || getGuildId() === "0")) return "Delete";
    return serverRow(record) ? (record.builtin ? "Reset to default" : "Reset to global") : null;
  }

  /**
   * @param {CommandConfigRowWire} record
   * @param {"guild" | "global"} [scope]
   */
  async function clearCommand(record, scope = "guild") {
    const guildId = getGuildId();
    const reset = scope === "guild" && clearLabel(record) !== "Delete";
    const accepted = await confirmAction(
      reset
        ? `Reset ${record.name} to ${record.builtin ? "its default" : "the global command"}? This discards this server's own settings for it.`
        : scope === "global"
          ? `Delete the global command ${record.name}? Every server without its own version loses it.`
          : `Delete command ${record.name}?`,
      {
        title: reset ? "Reset command" : "Delete command",
        confirmLabel: (reset && clearLabel(record)) || "Delete command",
        destructive: true,
      },
    );
    if (!accepted || getGuildId() !== guildId) return;
    await reloadAfter(
      () => api(`/api/guilds/${guildId}/commands/${encodeURIComponent(record.name)}`, "DELETE", { scope }),
      () => {
        toast(reset ? `Command ${record.builtin ? "reset to default" : "reset to global"}` : "Deleted", "success");
        closeOverlay();
      },
      guildId,
    );
  }

  /**
   * @param {{
   *   record: CommandConfigRowWire | null,
   *   prefix: string,
   *   canManage: boolean,
   *   names: ServerNamesDirectory,
   * }} props
   */
  function CommandWorkbenchInspector({ record, prefix, canManage, names }) {
    const [pane, setPane] = useState("preview");
    if (!record) return null;
    const eff = record.effective;
    const base = record.default;
    const reset = canManage ? clearLabel(record) : null;
    /** @param {CommandDefWire} def */
    const rows = (def) => [{ label: "Enabled", text: def.enabled ? "On" : "Off" }, ...commandAccessRows(def), ...commandDetailRows(def)];
    const baseRows = base && rows(base);
    /** @param {readonly (readonly [string, boolean, (def: CommandDefWire) => React.ReactNode])[]} settings */
    const compare = (settings) => settingChanges({
      settings,
      base,
      current: eff,
      overridden: Boolean(serverRow(record)),
      ...(record.builtin ? { baseLabel: "Shipped default", matches: "Matches default" } : {}),
    });
    // The summary leaves out what is not set.
    const [access = [], details = []] = [commandAccessRows(eff), commandDetailRows(eff)]
      .map((list) => list.filter((row) => row.text || row.ids?.length));
    return h(
      SentinelCard,
      { component: "section", className: "sf-wb-inspector", "aria-labelledby": "sf-cmd-inspector-title" },
      h(
        "div",
        { className: "rule-heading" },
        h("h3", { id: "sf-cmd-inspector-title", className: "mono" }, `${prefix}${eff.name}`),
        h("div", { className: "tag-group" }, h(StateBadge, { enabled: eff.enabled }), h(SourceBadge, { record })),
      ),
      h(
        "div",
        { className: "sf-bento-head" },
        h(InspectorViews, { label: "Command inspector view", summary: "Summary", pane, setPane }),
        h(
          "div",
          { className: "row" },
          canManage && h(ActionButton, { variant: "filled", size: "sm", onClick: () => editCommand(record) }, "Full editor"),
          reset && reset !== "Delete" && h(ActionButton, { variant: "outline", color: "red", size: "sm", onClick: () => clearCommand(record) }, reset),
        ),
      ),
      pane === "preview"
        ? h(
            "div",
            { className: "editor-columns" },
            h(
              "div",
              { className: "sf-wb-list" },
              h("div", { className: "sf-sub-heading" }, "What it does"),
              h(DetailRows, { rows: commandDoesRows(eff), names }),
            ),
            h(
              "div",
              { className: "sf-wb-list" },
              h("div", { className: "sf-sub-heading" }, "Who can use it and where"),
              h(DetailRows, { rows: access, names }),
              details.length > 0 && h("div", { className: "sf-sub-heading" }, "Details"),
              details.length > 0 && h(DetailRows, { rows: details, names }),
            ),
          )
        : h(
            React.Fragment,
            null,
            h("p", { className: "muted" }, record.builtin
              ? "How this server’s command differs from the one that ships with the bot."
              : base
                ? "How this server’s command differs from the global one."
                : "This command exists only on this server, so there is no global default to compare."),
            compare([[
              "What it does",
              !canonicalEqual([base?.behavior, base?.response], [eff.behavior, eff.response]),
              (def) => h(DetailRows, { rows: commandDoesRows(def), names }),
            ]]),
            h(
              "div",
              { className: "editor-columns" },
              compare(rows(eff).map((row, index) => [
                row.label,
                !canonicalEqual(baseRows?.[index], row),
                (def) => h(DetailValue, { row: rows(def)[index] ?? row, names }),
              ])),
            ),
          ),
      !record.builtin && record.global && h(
        AdministratorSection,
        {
          owner: isBotOwner() && canManage,
          hint: `This command is global. These controls change it on every server without its own version.${
            serverRow(record) ? " This server keeps its own version." : ""
          }`,
        },
        h(CommandEnabledSwitch, { record, enabled: record.global.enabled, scope: "global", label: "Enabled on every server" }),
        h(ActionButton, { variant: "outline", color: "red", size: "sm", onClick: () => clearCommand(record, "global") }, "Delete global command"),
      ),
    );
  }

  function tabCommands() {
    const guildId = getGuildId();
    const cfg = getConfig();
    const enrollmentId = cfg?.enrollment_id ?? null;
    const cmds = cfg.commands;
    const visibleCommands = cmds.filter((command) => !command.system_admin_only);
    const systemCommands = cmds.filter((command) => command.system_admin_only);
    const prefix = cfg.settings?.prefix || "!";
    const canManage = canManageServer() && !isPreview();
    const categories = [...new Set(visibleCommands.map((c) => c.effective?.category).filter(Boolean))];
    const initial = getWorkbenchView(guildId, enrollmentId).commands;
    const [query, setQueryState] = useState(initial.query);
    const [category, setCategoryState] = useState(() =>
      initial.category === "all" || categories.includes(initial.category) ? initial.category : "all",
    );
    const [selectedName, setSelectedNameState] = useState(() => initial.selectedName ?? visibleCommands[0]?.name ?? null);
    useEffect(() => {
      const saved = getWorkbenchView(guildId, enrollmentId).commands;
      setQueryState(saved.query);
      setCategoryState(saved.category === "all" || categories.includes(saved.category) ? saved.category : "all");
      setSelectedNameState(saved.selectedName ?? visibleCommands[0]?.name ?? null);
    }, [guildId, enrollmentId]);
    /** @param {string} next */
    const setQuery = (next) => {
      patchWorkbenchView(guildId, enrollmentId, "commands", { query: next });
      setQueryState(next);
    };
    /** @param {string} next */
    const setCategory = (next) => {
      patchWorkbenchView(guildId, enrollmentId, "commands", { category: next });
      setCategoryState(next);
    };
    /** @param {string | null} next */
    const setSelectedName = (next) => {
      patchWorkbenchView(guildId, enrollmentId, "commands", { selectedName: next });
      setSelectedNameState(next);
    };
    const activeCategory = category === "all" || categories.includes(category) ? category : "all";
    const needle = query.trim().toLowerCase();
    const filtered = visibleCommands.filter((c) => {
      const d = c.effective;
      if (activeCategory !== "all" && d.category !== activeCategory) return false;
      if (!needle) return true;
      return `${d.name} ${d.description || ""} ${d.category || ""} ${(d.aliases || []).join(" ")}`.toLowerCase().includes(needle);
    });
    const selected = filtered.length === 0 ? null : (filtered.find((c) => c.name === selectedName) ?? filtered[0] ?? null);
    const [names] = useServerNames([], visibleCommands.some((c) => [c.effective, c.default].some((def) =>
      def && [...commandAccessRows(def), ...commandDoesRows(def)].some((row) => row.ids?.length))));
    return h(
      "div",
      {},
      pageHeader(
        "Commands",
        "Change command replies, who can use them, and their cooldowns. Built-ins keep their name and behavior.",
        canManage &&
          h(
            ActionButton,
            { variant: "filled", size: "sm", onClick: () => editCommand(null) },
            "+ New custom command",
          ),
      ),
      !canManage &&
        h("p", { className: "muted" }, "Editing commands needs Manage Server: allowed roles change who can use a command, and plans can grant roles and run moderation actions."),
      h(GoodToKnow, {
        items: [
          "Custom commands can run several steps: reply, DM, log, change roles, timeout, kick or ban.",
          "Enabled commands also show up in Discord as slash commands.",
        ],
      }),
      visibleCommands.length > 0 && h(
        "div",
        { className: "sf-wb-toolbar" },
        h(FieldInput, {
          type: "search",
          size: "sm",
          className: "sf-wb-search",
          placeholder: "Filter commands by name, alias, or description…",
          "aria-label": "Filter commands",
          "data-search": true,
          "data-no-draft": true,
          value: query,
          onChange: (event) => setQuery(event.target.value),
        }),
        categories.length > 1 && h(
          FieldSelect,
          {
            size: "sm",
            "aria-label": "Filter commands by category",
            "data-no-draft": true,
            value: activeCategory,
            onChange: (event) => setCategory(event.target.value),
          },
          h("option", { value: "all" }, "All categories"),
          ...categories.map((cat) => h("option", { key: cat, value: cat }, cat)),
        ),
      ),
      h(
        DataTable,
        { headings: ["Command", "Category", "Description", "Permission", "State", ""], className: "commands-table", striped: false },
        filtered.map((c) => {
          const d = c.effective;
          const isSelected = selected?.name === c.name;
          return h(
            Table.Tr,
            {
              key: c.name,
              className: isSelected ? "sf-cmd-row-selected sf-wb-clickable" : "sf-wb-clickable",
              onClick: (/** @type {React.MouseEvent<HTMLTableRowElement>} */ event) => {
                if (event.target instanceof Element && !event.target.closest("button, a, input, select, textarea")) {
                  setSelectedName(c.name);
                }
              },
            },
            h(
              Table.Td,
              {},
              h(
                "div",
                { className: "command-identity" },
                h("strong", { className: "mono" }, d.name),
                // Most commands are shipped ones, so the list marks only the others.
                (!c.builtin || serverRow(c)) && h("div", { className: "tag-group" }, h(SourceBadge, { record: c })),
              ),
            ),
            h(Table.Td, {}, d.category),
            h(Table.Td, { className: "muted command-description" }, d.description),
            h(Table.Td, {}, permissionLabel(d.permission)),
            // A switch here changes only this server, so a command without a version to change shows its state.
            h(
              Table.Td,
              {},
              canManage && (c.builtin ? guildId !== "0" : c.guild_override)
                ? h(CommandEnabledSwitch, { record: c, enabled: d.enabled, scope: "guild" })
                : h(StateBadge, { enabled: d.enabled }),
            ),
            h(
              Table.Td,
              {},
              h(
                "div",
                { className: "row" },
                h(IconButton, {
                  action: "view",
                  label: `Inspect ${d.name}`,
                  "aria-pressed": isSelected ? "true" : "false",
                  onClick: () => setSelectedName(c.name),
                }),
                canManage && h(IconButton, { action: "edit", label: "Edit", onClick: () => editCommand(c) }),
              ),
            ),
          );
        }),
      ),
      selected && h(CommandWorkbenchInspector, { key: selected.name, record: selected, prefix, canManage, names }),
      systemCommands.length > 0 && h(
        SentinelCard,
        { component: "section", "aria-labelledby": "system-admin-commands" },
        h(
          "div",
          { className: "sf-card-body" },
          h("h3", { id: "system-admin-commands", className: "sf-card-title" }, "System admin only"),
          h("p", { className: "muted" }, "Available to system admins in approved servers."),
          h(
            "ul",
            { className: "sf-list" },
            systemCommands.map(({ effective }) =>
              h(
                "li",
                { key: effective.name, className: "sf-list-row" },
                h(
                  "div",
                  { className: "sf-list-main" },
                  h(
                    "span",
                    null,
                    h("code", {}, [effective.name, ...effective.aliases].map((name) => `${prefix}${name}`).join(", ")),
                    ` — ${effective.description}`,
                  ),
                ),
              ),
            ),
          ),
        ),
      ),
    );
  }

  // The log events a command can post: every event the Log channels page routes.
  /** @returns {readonly string[]} */
  function commandLogEvents() {
    const cfg = getConfig();
    const routed = (cfg?.log_channels || []).map((lc) => lc.event).filter(Boolean);
    return routed.length ? routed : cfg?.event_types || [];
  }

  /**
   * @param {string} current
   * @param {boolean} withNone
   */
  function logEventOptions(current, withNone) {
    const events = commandLogEvents();
    return [
      withNone
        ? h("option", { key: "", value: "" }, "None")
        : current
          ? null
          : h("option", { key: "", value: "", disabled: true }, "Choose an event…"),
      current && !events.includes(current)
        ? h("option", { key: current, value: current }, `${current} (not a log event)`)
        : null,
      ...events.map((event) => h("option", { key: event, value: event }, logEventLabel(event))),
    ];
  }

  /**
   * @param {{
   *   label: string,
   *   value: unknown,
   *   onChange: (days: number) => void,
   * }} props
   */
  function DeleteDaysSelect({ label, value, onChange }) {
    return h(
      Field,
      { className: "trigger-field" },
      h(Label, { className: "sr-only" }, label),
      h(
        FieldSelect,
        {
          size: "sm",
          defaultValue: String(value || 0),
          onChange: (e) => onChange(Number(e.target.value)),
        },
        // A saved count outside Discord's 0-7 (from the old JSON box) stays visible as it is.
        [...new Set([0, 1, 2, 3, 4, 5, 6, 7, Number(value) || 0])].map((days) =>
          h("option", { key: days, value: String(days) }, deleteDaysLabel(days)),
        ),
      ),
    );
  }

  /**
   * @param {{
   *   label: string,
   *   value: unknown,
   *   unit?: string,
   *   min?: number,
   *   max?: number,
   *   onChange: (value: number | "") => void,
   *   hidden?: boolean,
   * }} props
   */
  function NumberField({ label, value, unit, min, max, onChange, hidden }) {
    return h(
      Field,
      { className: "trigger-field" },
      h(Label, { className: hidden ? "sr-only" : "escalation-label" }, label),
      h(FieldInput, {
        type: "number",
        className: "input-num",
        min,
        max,
        step: 1,
        defaultValue: typeof value === "number" && Number.isFinite(value) ? value : "",
        onInput: (e) => onChange(numberValue(e.currentTarget.value)),
      }),
      unit ? h("span", { "aria-hidden": "true" }, unit) : null,
    );
  }

  // One behavior param as its own input (#623).
  /**
   * @param {{
   *   spec: CommandBehaviorFieldSpec,
   *   params: Record<string, unknown>,
   *   onChange: () => void,
   * }} props
   */
  function CommandBehaviorField({ spec, params, onChange }) {
    /** @param {unknown} value */
    const set = (value) => {
      params[spec.key] = value;
      markDirty();
      onChange();
    };
    const help = spec.hint ? h("p", { className: "field-help" }, spec.hint) : null;
    if (spec.type === "number")
      return h(
        "div",
        { className: "field" },
        h(NumberField, { label: spec.label, value: params[spec.key], unit: spec.unit, min: spec.min, max: spec.max, onChange: set }),
        help,
      );
    if (spec.type === "days")
      return h(
        "div",
        { className: "field" },
        h("span", { className: "escalation-label" }, spec.label),
        " ",
        h(DeleteDaysSelect, { label: spec.label, value: params[spec.key], onChange: set }),
      );
    if (spec.type === "choice") {
      const current = String(params[spec.key] ?? "");
      const options = spec.options.includes(current) ? spec.options : [current, ...spec.options];
      /** @param {string} value */
      const text = (value) => (value === "" ? "Not set" : spec.options.includes(value) ? value : `${value} (${spec.unlisted})`);
      return field(
        spec.label,
        h(
          FieldSelect,
          { size: "sm", defaultValue: current, onChange: (e) => set(e.target.value) },
          options.map((value) => h("option", { key: value, value }, text(value))),
        ),
        help,
      );
    }
    return field(
      spec.label,
      h(FieldInput, {
        type: "text",
        size: "sm",
        defaultValue: String(params[spec.key] ?? ""),
        onInput: (e) => set(e.currentTarget.value),
      }),
      help,
    );
  }

  // One action plan step as a compact row (#623): "1. [Add role] [@Role]". Only the
  // chosen type's own fields show; the step object is what Save sends.
  /**
   * @param {{
   *   step: PlanStep,
   *   index: number,
   *   names: ServerNamesDirectory,
   *   pending: Set<import("./id-picker-ui.js").PendingIdFlushFn>,
   *   onChange: () => void,
   *   remove: () => void,
   * }} props
   */
  function CommandStep({ step, index, names, pending, onChange, remove }) {
    const [roleIds] = useState(() => (step.role_id ? [String(step.role_id)] : []));
    const [customEmoji, setCustomEmoji] = useState(() => !REACT_EMOJI.includes(String(step.emoji ?? "")));
    const [, bump] = useState(0);
    const n = index + 1;
    const changed = () => {
      markDirty();
      bump((value) => value + 1);
      onChange();
    };
    /** @param {string} key */
    const set = (key) => (/** @type {unknown} */ value) => {
      step[key] = value;
      changed();
    };
    const type = String(step.type ?? "");
    /** @param {string} text */
    const sr = (text) => h(Label, { className: "sr-only" }, `Step ${n} ${text}`);
    const known = Object.hasOwn(PLAN_STEP_LABELS, type);
    /** @type {React.ReactNode} */
    let inline = null;
    if (type === "log")
      inline = h(
        Field,
        { className: "trigger-field" },
        sr("log event"),
        h(
          FieldSelect,
          { size: "sm", defaultValue: step.event || "", onChange: (e) => set("event")(e.target.value) },
          logEventOptions(step.event || "", false),
        ),
      );
    else if (type === "timeout")
      inline = h(NumberField, { label: `Step ${n} minutes`, hidden: true, value: step.minutes, unit: "min", min: 1, max: STEP_TIMEOUT_MAX, onChange: set("minutes") });
    else if (type === "wait")
      inline = h(NumberField, { label: `Step ${n} seconds`, hidden: true, value: step.secs, unit: "s", min: 1, onChange: set("secs") });
    else if (type === "ban") inline = h(DeleteDaysSelect, { label: `Step ${n} messages`, value: step.delete_days, onChange: set("delete_days") });
    else if (type === "react")
      inline = h(
        React.Fragment,
        null,
        h(
          Field,
          { className: "trigger-field" },
          sr("emoji"),
          h(
            FieldSelect,
            {
              size: "sm",
              className: "emoji-select",
              defaultValue: customEmoji ? "" : String(step.emoji ?? ""),
              onChange: (e) => {
                const custom = e.target.value === "";
                setCustomEmoji(custom);
                if (!custom) set("emoji")(e.target.value);
              },
            },
            REACT_EMOJI.map((emoji) => h("option", { key: emoji, value: emoji }, emoji)),
            h("option", { value: "" }, "Other…"),
          ),
        ),
        customEmoji
          ? h(
              Field,
              { className: "trigger-field" },
              sr("other emoji"),
              h(FieldInput, {
                type: "text",
                size: "sm",
                className: "input-num",
                defaultValue: step.emoji || "",
                placeholder: "Emoji",
                onInput: (e) => set("emoji")(e.currentTarget.value.trim()),
              }),
            )
          : null,
      );
    /** @type {React.ReactNode} */
    let below = null;
    if (type === "reply" || type === "dm" || type === "log")
      below = h(
        Field,
        { className: "escalation-reason" },
        h(Label, { className: "escalation-label" }, "Message", h("span", { className: "sr-only" }, ` for step ${n}`)),
        h(FieldInput, {
          type: "text",
          size: "sm",
          defaultValue: step.template || "",
          placeholder: type === "dm" ? "e.g. You were warned: {reason}" : type === "log" ? "e.g. {actor} ran {command}" : "e.g. Hi {user}!",
          onInput: (e) => set("template")(e.currentTarget.value),
        }),
      );
    else if (type === "add_role" || type === "remove_role")
      below = h(IdPicker, {
        kind: "role",
        label: `Role for step ${n}`,
        idLabel: `Add a role by ID for step ${n}`,
        ids: roleIds,
        names,
        pending,
        single: true,
        onChange: () => {
          step.role_id = roleIds[0] || "";
          changed();
        },
      });
    return h(
      "div",
      { className: "escalation-step command-step" },
      h(
        "div",
        { className: "escalation-row" },
        h(
          Field,
          { className: "trigger-field" },
          h(Label, { className: "escalation-label" }, `${n}.`, h("span", { className: "sr-only" }, ` Step ${n} action`)),
          h(
            FieldSelect,
            {
              size: "sm",
              defaultValue: type,
              onChange: (event) => {
                const next = planStepFor(event.target.value, step);
                Object.keys(step).forEach((key) => delete step[key]);
                Object.assign(step, next);
                roleIds.splice(0, roleIds.length, ...(step.role_id ? [String(step.role_id)] : []));
                setCustomEmoji(false);
                changed();
              },
            },
            known ? null : h("option", { value: type }, type),
            Object.entries(PLAN_STEP_LABELS).map(([value, label]) => h("option", { key: value, value }, label)),
          ),
        ),
        // Keyed by type so a new type's inputs start from its own values.
        h(React.Fragment, { key: type }, inline),
        h(IconButton, { action: "remove", label: `Remove step ${n}`, className: "escalation-remove", onClick: remove }),
      ),
      below ? h(React.Fragment, { key: type }, below) : null,
    );
  }

  /** @param {{ record: CommandConfigRowWire | null }} props */
  function CommandEditor({ record: c }) {
    const isNew = c === null;
    const [data] = useState(/** @type {() => CommandDraft} */ (() => {
      /** @type {CommandDraft} */
      const draft = isNew
        ? {
            name: "",
            aliases: [],
            category: "Custom",
            description: "Custom command.",
            usage: "",
            enabled: true,
            permission: "everyone",
            roles: [],
            grant_roles: [],
            channels: [],
            cooldown_secs: 0,
            behavior: { kind: "plan", params: { steps: [{ type: "reply", template: "Hello {user}!" }] } },
            response: "",
            log_event: "",
          }
        : JSON.parse(JSON.stringify(c.effective));
      draft.roles = Array.isArray(draft.roles) ? draft.roles.map(String) : [];
      draft.grant_roles = Array.isArray(draft.grant_roles) ? draft.grant_roles.map(String) : [];
      draft.channels = Array.isArray(draft.channels) ? draft.channels.map(String) : [];
      draft.cooldown_secs = Number(draft.cooldown_secs) || 0;
      draft.behavior = draft.behavior && typeof draft.behavior === "object" ? draft.behavior : { kind: "plan", params: { steps: [] } };
      if (draft.behavior.kind === "plan" || behaviorSpec(draft.behavior.kind)?.fields) {
        const params = draft.behavior.params;
        draft.behavior.params = params && typeof params === "object" && !Array.isArray(params) ? params : {};
      }
      if (draft.behavior.kind === "plan" && draft.behavior.params && !Array.isArray(draft.behavior.params.steps)) {
        draft.behavior.params.steps = [];
      }
      return draft;
    }));
    const [aliasText] = useState(() => {
      // Precedence can hide saved aliases temporarily. Edit that saved setting,
      // keeping the rest of the draft normalized; global built-in rows are seeds.
      const saved = c?.guild_override || (!c?.builtin ? c?.global : null);
      return { value: (saved?.aliases ?? data.aliases ?? []).join(", ") };
    });
    const [, bump] = useState(0);
    const refresh = () => bump((n) => n + 1);
    const [names, rememberUser] = useServerNames([]);
    const pending = useRef(/** @type {Set<import("./id-picker-ui.js").PendingIdFlushFn>} */ (new Set())).current;
    // Built-ins take per-server overrides only (#623): their name and behavior kind stay
    // shipped, and their permission never drops below the shipped level.
    const builtin = Boolean(c?.builtin);
    const fixed = builtin && getGuildId() === "0";
    // Granted roles belong to one server: a global destination saves none, and
    // switching back to this server keeps the draft's roles.
    const [scope, setScope] = useState("guild");
    const globalTarget = getGuildId() === "0" || scope === "global";
    const clear = c && clearLabel(c);
    const kind = data.behavior.kind;
    const isPlan = kind === "plan";
    const spec = behaviorSpec(kind);
    const steps = isPlan && Array.isArray(data.behavior.params?.steps) ? data.behavior.params.steps : [];
    /**
     * @param {"name" | "description" | "usage"} key
     * @param {Partial<CommandsFieldInputProps>} [props]
     */
    const text = (key, props = {}) =>
      h(FieldInput, {
        type: "text",
        size: "sm",
        defaultValue: data[key] ?? "",
        onInput: (e) => {
          data[key] = e.currentTarget.value;
          refresh();
        },
        ...props,
      });
    const structural = () => {
      markDirty();
      refresh();
    };
    const levels = Object.keys(COMMAND_PERMISSIONS);
    const floor = builtin && c?.min_permission ? Math.max(0, levels.indexOf(c.min_permission)) : 0;
    const allowed = levels.slice(floor);
    const permissions = allowed.includes(data.permission) ? allowed : [data.permission, ...allowed];

    const doesSection = isPlan
      ? h(
          React.Fragment,
          null,
          h("p", { className: "field-help" }, "Steps run in order. Kick, ban and timeout need a target: !name @user."),
          ...steps.map((step, i) =>
            h(CommandStep, {
              key: itemKey(step),
              step,
              index: i,
              names,
              pending,
              onChange: refresh,
              remove: () => {
                steps.splice(i, 1);
                structural();
              },
            }),
          ),
          h(
            ActionButton,
            {
              size: "sm",
              onClick: () => {
                steps.push({ type: "reply", template: "" });
                structural();
              },
            },
            "+ add step",
          ),
        )
      : spec?.fields
        ? h(
            "div",
            { className: "editor-columns" },
            spec.fields.map((f) =>
              h(CommandBehaviorField, {
                key: f.key,
                spec: f,
                params: data.behavior.params ?? (data.behavior.params = {}),
                onChange: refresh,
              }),
            ),
          )
        : h("p", { className: "field-help" }, spec ? "This built-in has no settings." : "This behavior has no form fields. Its saved settings are kept.");

    return h(
      ModalDialogShell,
      {
        className: "rule-editor command-editor",
        onInput: trackDraft,
        eyebrow: builtin ? "BUILT-IN COMMAND" : isPlan ? "CUSTOM COMMAND" : "COMMAND",
        title: isNew ? "New custom command" : `Edit command: ${c.name}`,
        headerActions: h(
          "div",
          { className: "rule-toggles" },
          h(FieldSwitch, {
            className: "toggle-label",
            label: "Enabled",
            defaultChecked: data.enabled,
            onChange: (/** @type {React.ChangeEvent<HTMLInputElement>} */ e) => {
              data.enabled = e.target.checked;
              refresh();
            },
          }),
        ),
        footer: h(
          React.Fragment,
          null,
          h(
            ActionButton,
            {
              variant: "filled",
              hidden: fixed,
              onClick: async () => {
                data.name = String(data.name || "").trim().toLowerCase();
                if (!data.name) {
                  toast("Name required", "error");
                  return;
                }
                // Typed role and channel IDs land in the data before it is checked.
                if (!flushPendingIds(pending)) return;
                const problem = commandFormError(data);
                if (problem) {
                  toast(problem, "error");
                  return;
                }
                data.aliases = aliasText.value
                  .split(",")
                  .map((s) => s.trim())
                  .filter(Boolean);
                // The server omits empty allowed roles; an untouched save sends the same shape.
                const { grant_roles: grants, ...ungranted } = data;
                const saved = grants.length && !globalTarget ? data : ungranted;
                await reloadAfter(
                  () =>
                    isNew
                      ? api(`/api/guilds/${getGuildId()}/commands`, "POST", {
                          scope,
                          data: saved,
                        })
                      : api(`/api/guilds/${getGuildId()}/commands/${encodeURIComponent(c.name)}`, "PUT", {
                          scope,
                          data: saved,
                        }),
                  () => {
                    toast("Command saved", "success");
                    closeOverlay();
                  },
                );
              },
            },
            "Save",
          ),
          clear && h(ActionButton, { variant: "filled", color: "red", onClick: () => clearCommand(c) }, clear),
          h(
            ActionButton,
            {
              variant: "outline",
              onClick: () => {
                runAfterLeave(closeOverlay);
              },
            },
            "Cancel",
          ),
        ),
      },
      h(RuleSummary, {
        text: commandSummaryText(
          globalTarget ? { ...data, grant_roles: [] } : data,
          names,
          getConfig()?.settings?.prefix || "!",
        ),
      }),
      fixed ? h("p", { className: "field-help" }, "Built-ins are changed one server at a time. Pick a server to edit this one.") : null,
      h(
        EditorSection,
        {
          title: "Basics",
          hint: globalTarget || !(builtin || c?.global) ? null : `Changes apply to this server only. Reset to ${builtin ? "default" : "global"} undoes them.`,
        },
        h(
          "div",
          { className: "editor-columns" },
          field(
            "Name",
            text("name", { placeholder: "command name", readOnly: builtin }),
            h("p", { className: "field-help" }, builtin ? "Built-in names stay fixed." : "Lowercase letters, digits, - and _."),
          ),
          field(
            "Aliases",
            h(FieldInput, {
              type: "text",
              size: "sm",
              defaultValue: aliasText.value,
              placeholder: "e.g. b, yeet",
              onInput: (e) => {
                aliasText.value = e.currentTarget.value;
              },
            }),
            h("p", { className: "field-help" }, "Other names, separated by commas. Conflicting names may be inactive."),
          ),
          field("Description", text("description", { maxLength: 100 })),
          field("Usage", text("usage", { placeholder: "e.g. !name <user> [reason]" })),
        ),
      ),
      h(
        EditorSection,
        { title: "What it does" },
        doesSection,
        field(
          "Chat reply",
          h(FieldTextarea, {
            size: "sm",
            rows: 2,
            defaultValue: data.response || "",
            placeholder: isPlan ? "Optional reply after the steps" : "Leave empty for generated text or “done”.",
            onInput: (e) => {
              data.response = e.currentTarget.value;
              refresh();
            },
          }),
          h(
            "p",
            { className: "field-help" },
            "Sent after it runs. ",
            helpTooltip("Reply variables", [
              "{target} {reason}: who it acted on and why.",
              "{user} {actor} {guild} {channel}: who ran it and where.",
              "{minutes} {duration} {count} {seconds}: the amounts used.",
              "{response}: generated reply text, if any. {emoji}: its map emoji.",
            ]),
          ),
        ),
      ),
      h(
        EditorSection,
        { title: "Who can use it and where", hint: ruleNamesHint(names) || "Leave roles and channels empty to allow all." },
        h(
          "div",
          { className: "editor-columns" },
          field(
            "Permission",
            h(
              FieldSelect,
              {
                size: "sm",
                defaultValue: data.permission,
                onChange: (e) => {
                  data.permission = e.target.value;
                  refresh();
                },
              },
              permissions.map((p) => h("option", { key: p, value: p }, COMMAND_PERMISSIONS[p] || p)),
            ),
          ),
          h(
            "div",
            { className: "field" },
            h(NumberField, {
              label: "Cooldown",
              value: data.cooldown_secs,
              unit: "s",
              min: 0,
              onChange: (value) => {
                data.cooldown_secs = value;
                refresh();
              },
            }),
          ),
          globalTarget
            ? null
            : h(IdPicker, {
                kind: "role",
                label: "Also allow these roles",
                hint: "Members with one of these roles can use it without the permission above. Never for Bot owner only.",
                ids: data.grant_roles,
                names,
                rememberUser,
                onChange: refresh,
                pending,
              }),
          h(IdPicker, { kind: "role", label: "Only these roles", ids: data.roles, names, rememberUser, onChange: refresh, pending }),
          h(IdPicker, { kind: "channel", label: "Only in these channels", ids: data.channels, names, onChange: refresh, pending }),
        ),
      ),
      h(
        EditorSection,
        { title: "Logging" },
        field(
          "Log event",
          h(
            FieldSelect,
            {
              size: "sm",
              defaultValue: data.log_event || "",
              onChange: (e) => {
                data.log_event = e.target.value;
                refresh();
              },
            },
            logEventOptions(data.log_event || "", true),
          ),
          h("p", { className: "field-help" }, "Posted to that event's log channel after a successful run."),
        ),
        isBotOwner()
          ? h(
              "details",
              { className: "editor-advanced" },
              h("summary", null, "Advanced (raw)"),
              h("pre", { className: "mono raw-behavior", "aria-label": "Behavior as edited in this form (read-only)" }, JSON.stringify(data.behavior, null, 2)),
            )
          : null,
      ),
      h(
        AdministratorSection,
        {
          // Built-ins are never global, and in the global workspace every save already is.
          owner: isBotOwner() && !builtin && getGuildId() !== "0",
          hint: `A global save applies to every server without its own version of this command.${
            c?.guild_override ? " This server keeps its own version." : ""
          }`,
        },
        field("Applies to", scopeSelect(null, undefined, undefined, undefined, undefined, (e) => setScope(e.target.value))),
      ),
    );
  }

  return { CommandEditor, tabCommands };
}
