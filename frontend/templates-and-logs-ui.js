/**
 * Event templates tab (tabTemplates, TemplateCard, TemplatePreview,
 * TemplateVariableChips) and Log channels tab (tabLogChannels, LogChannelCard).
 */
import React, { useContext, useEffect, useMemo, useRef, useState } from "react";
import { flushSync } from "react-dom";
import { Badge, Button, Table, UnstyledButton } from "../tools/webui/mantine.js";
import { ruleNamesHint } from "./id-picker-ui.js";
import { previewMarkdown } from "./markdown-preview.js";
import { useStore } from "./state.js";
import { templateEmbedPreview } from "./template-preview.js";
import {
  TEMPLATE_RENDERING_NOTES,
  TEMPLATE_VARIABLES,
  TEMPLATE_VARIABLE_GROUPS,
  templateEventVariables,
} from "./template-variables.js";
import {
  BusyContext,
  DraftCard,
  ListCard,
  SentinelCard,
  eventHeading,
  eventLabel,
  field,
  pageHeader,
} from "./ui-primitives.js";

const h = React.createElement;

/**
 * @typedef {import("./api-types.d.ts").BotActionRecord} BotActionRecord
 * @typedef {import("./api-types.d.ts").GuildConfigResponseWire} GuildConfigResponseWire
 * @typedef {import("./api-types.d.ts").LogChannelConfigRowWire} LogChannelConfigRowWire
 * @typedef {import("./api-types.d.ts").LogFilterResponseWire} LogFilterResponseWire
 * @typedef {import("./api-types.d.ts").LogFilterWire} LogFilterWire
 * @typedef {import("./api-types.d.ts").TemplateConfigRowWire} TemplateConfigRowWire
 * @typedef {import("./id-picker-ui.js").PendingIdFlushFn} PendingIdFlushFn
 * @typedef {import("./id-picker-ui.js").RememberUserFn} RememberUserFn
 * @typedef {import("./id-picker-ui.js").ServerNamesState} ServerNamesState
 */

/**
 * @typedef {Omit<LogChannelConfigRowWire, "effective" | "guild_override" | "ignore"> & {
 *   effective: string | null,
 *   guild_override: string | null,
 *   ignore: LogFilterWire,
 *   pending_action?: { readonly id: string, readonly state: string } | null,
 * }} LogChannelRow
 */

/**
 * @typedef {Omit<GuildConfigResponseWire, "log_channels"> & {
 *   readonly log_channels: readonly LogChannelRow[],
 * }} TemplatesLogsGuildConfig
 */

/**
 * @typedef {{
 *   readonly value: unknown,
 *   readonly group?: string | null,
 * }} DraftEntry
 */

/**
 * @typedef {{
 *   drafts: Record<string, DraftEntry>,
 *   draftBaselines: Record<string, unknown>,
 *   edits: "clean" | "dirty",
 * }} TemplatesUiSnapshot
 */

/**
 * @typedef {{
 *   logs: { event: string },
 * }} WorkbenchViewState
 */

/**
 * @typedef {{
 *   component?: React.ElementType,
 *   type?: "button" | "submit" | "reset",
 *   variant?: string,
 *   size?: string,
 *   className?: string,
 *   "aria-pressed"?: "true" | "false",
 *   savedFields?: readonly string[],
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 *   children?: React.ReactNode,
 * }} TemplatesActionButtonProps
 */

/**
 * @typedef {{
 *   kind: "channel" | "user",
 *   label: string,
 *   idLabel?: string,
 *   ids: string[],
 *   names: ServerNamesState,
 *   rememberUser?: RememberUserFn,
 *   onChange: () => void,
 *   pending: Set<PendingIdFlushFn>,
 *   single?: boolean,
 *   draft: boolean,
 *   postable?: boolean,
 *   textKey: string,
 * }} LogsIdPickerProps
 */

/**
 * @typedef {{
 *   ref?: React.Ref<HTMLTextAreaElement>,
 *   draftKey?: string,
 *   className?: string,
 *   rows?: number,
 *   spellCheck?: boolean,
 *   defaultValue?: string,
 *   placeholder?: string,
 * }} TemplatesFieldTextareaProps
 */

/**
 * @typedef {{
 *   ActionButton: React.ComponentType<TemplatesActionButtonProps>,
 *   AdministratorSection: React.ComponentType<{ owner: boolean, hint: string, children?: React.ReactNode }>,
 *   IdPicker: React.ComponentType<LogsIdPickerProps>,
 *   PickerChip: React.ComponentType<{ kind: "channel" | "user", id: string, names: ServerNamesState }>,
 *   api: (path: string, method?: string, body?: unknown, signal?: AbortSignal, reconcileRecovered?: () => Promise<unknown>) => Promise<unknown>,
 *   apiRead: (path: string, signal?: AbortSignal) => Promise<unknown>,
 *   applyQueuedLogChannel: (job: BotActionRecord) => boolean,
 *   canEditSettings: () => boolean,
 *   confirmReset: (message: string, title: string) => Promise<boolean>,
 *   draftBaseline: (snapshot: TemplatesUiSnapshot, key: string, fallback: string, multiline?: boolean) => string,
 *   flushPendingIds: (pending: Set<PendingIdFlushFn>) => boolean,
 *   getConfig: () => TemplatesLogsGuildConfig,
 *   getFieldTextarea: () => React.ComponentType<TemplatesFieldTextareaProps>,
 *   getGuildId: () => string,
 *   getTab: () => string,
 *   getWorkbenchView: (guildId: string, enrollmentId: string | null) => WorkbenchViewState,
 *   isBotOwner: () => boolean,
 *   loadConfig: () => Promise<boolean | undefined>,
 *   patchWorkbenchView: (guildId: string, enrollmentId: string | null, section: "logs", patch: { event: string }) => void,
 *   pauseLogChannelPolls: (invalidate?: boolean) => void,
 *   reconcileQueuedLogChannel: (job: BotActionRecord) => Promise<void>,
 *   reloadAfter: <T>(work: () => Promise<T>, onSuccess?: (res: T) => void, capturedGuild?: string) => Promise<void>,
 *   renderLogChannels: (saved?: readonly string[]) => void,
 *   renderTab: () => void,
 *   resumeLogChannelPolls: () => void,
 *   scheduleLogChannelReconcile: (job: BotActionRecord) => void,
 *   scopeSelect: (
 *     ref: React.Ref<HTMLSelectElement>,
 *     guildLabel?: string,
 *     globalLabel?: string,
 *     allowGlobal?: boolean,
 *     draftKey?: string,
 *     onChange?: (event: React.ChangeEvent<HTMLSelectElement>) => void,
 *   ) => React.ReactElement,
 *   submitBotAction: (path: string, method: string, body: Record<string, unknown>) => Promise<BotActionRecord>,
 *   toast: (message: string, kind?: "info" | "success" | "error") => void,
 *   ui: import("./state.js").StateStore<TemplatesUiSnapshot>,
 *   useDraftIds: (draftKey: string, saved: readonly string[]) => { ids: string[], onChange: () => void },
 *   useServerNames: (userIds: readonly string[]) => [ServerNamesState, RememberUserFn],
 * }} TemplatesAndLogsDeps
 */

/**
 * @param {string} text
 * @returns {React.ReactNode[]}
 */
function logPreviewText(text) {
  return /** @type {React.ReactNode[]} */ (
    previewMarkdown(text, (tag, props, ...children) =>
      h(tag, props, .../** @type {React.ReactNode[]} */ (children)),
    )
  );
}

/**
 * @param {{
 *   embed: {
 *     color: number,
 *     title: string,
 *     description: string | null,
 *     fields: readonly { name: string, value: string }[],
 *   },
 * }} props
 */
export function LogEmbedPreview({ embed }) {
  return h(
    "div",
    {
      className: "log-embed",
      style: { borderLeftColor: `#${embed.color.toString(16).padStart(6, "0")}` },
    },
    h("strong", { className: "log-embed-title" }, embed.title),
    embed.description
      ? h("div", { className: "log-embed-description discord-markdown" }, logPreviewText(embed.description))
      : null,
    ...embed.fields.map((embedField, key) =>
      h(
        "div",
        { className: "log-embed-field", key },
        h("strong", {}, embedField.name),
        h("div", { className: "discord-markdown" }, logPreviewText(embedField.value)),
      ),
    ),
  );
}

/**
 * Bind Event templates and Log channels tabs to workspace runtime helpers.
 *
 * @param {TemplatesAndLogsDeps} deps
 */
export function createTemplatesAndLogsTabs(deps) {
  const {
    ActionButton,
    AdministratorSection,
    IdPicker,
    PickerChip,
    api,
    apiRead,
    applyQueuedLogChannel,
    canEditSettings,
    confirmReset,
    draftBaseline,
    flushPendingIds,
    getConfig,
    getFieldTextarea,
    getGuildId,
    getTab,
    getWorkbenchView,
    isBotOwner,
    loadConfig,
    patchWorkbenchView,
    pauseLogChannelPolls,
    reconcileQueuedLogChannel,
    reloadAfter,
    renderLogChannels,
    renderTab,
    resumeLogChannelPolls,
    scheduleLogChannelReconcile,
    scopeSelect,
    submitBotAction,
    toast,
    ui,
    useDraftIds,
    useServerNames,
  } = deps;

  // Adds a variable at the editor's cursor through the same draft path as typing.
  /**
   * @param {HTMLTextAreaElement | null} textarea
   * @param {string} draftKey
   * @param {string} group
   * @param {string} defaultValue
   * @param {string} name
   */
  function insertTemplateVariable(textarea, draftKey, group, defaultValue, name) {
    if (!textarea) return;
    const snapshot = ui.getSnapshot();
    const current = textarea.value;
    const start = textarea.selectionStart ?? current.length;
    const end = textarea.selectionEnd ?? start;
    const token = `{${name}}`;
    const value = current.slice(0, start) + token + current.slice(end);
    const baseline = draftBaseline(snapshot, draftKey, defaultValue, true);
    const next = { ...snapshot.drafts };
    if (value === baseline) delete next[draftKey];
    else next[draftKey] = { value, group };
    // Render the new text first: React writing the controlled value moves the caret to the end.
    flushSync(() => ui.set({ drafts: next, edits: Object.keys(next).length > 0 ? "dirty" : "clean" }));
    textarea.focus();
    textarea.setSelectionRange(start + token.length, start + token.length);
  }

  /**
   * @param {{
   *   event: string,
   *   textRef: React.MutableRefObject<HTMLTextAreaElement | null>,
   *   draftKey: string,
   *   group: string,
   *   defaultValue: string,
   * }} props
   */
  function TemplateVariableChips({ event, textRef, draftKey, group, defaultValue }) {
    const working = useContext(BusyContext);
    return h(
      "div",
      { className: "template-variables", role: "group", "aria-label": "Insert a variable" },
      h("span", { className: "muted" }, "Insert:"),
      ...templateEventVariables(event).map((v) =>
        h(
          Button,
          {
            key: v.name,
            type: "button",
            size: "xs",
            variant: "default",
            className: `template-var-chip${v.gap ? " template-var-optional" : ""}`,
            disabled: working,
            title: v.gap ? `${v.meaning}. Not always filled in: ${v.gap}` : v.meaning,
            onClick: () => insertTemplateVariable(textRef.current, draftKey, group, defaultValue, v.name),
          },
          `{${v.name}}`,
          v.gap ? h("span", { className: "template-var-mark", "aria-hidden": "true" }, "?") : null,
        ),
      ),
    );
  }

  /** @param {{ record: TemplateConfigRowWire }} props */
  function TemplatePreview({ record: t }) {
    const template = useStore(ui, ({ drafts }) => {
      const draftValue = drafts[`template:${t.event}:text`]?.value;
      return typeof draftValue === "string" ? draftValue : t.effective;
    });
    /** @type {string[]} */
    const keys = [];
    let open = -1;
    for (let i = 0; i < template.length; i++) {
      const ch = template[i];
      if (ch === "{") {
        open = i;
      } else if (ch === "}" && open !== -1) {
        keys.push(template.slice(open + 1, i));
        open = -1;
      }
    }
    const cleanupVariables = t.cleanup_variables ?? [];
    const groupedCleanup = keys.some((key) => cleanupVariables.includes(key));
    // {emoji} stays with the preview's own emoji rule.
    /** @type {Record<string, string>} */
    const samples = Object.fromEntries(
      TEMPLATE_VARIABLES
        .filter((v) => v.name !== "emoji" && (groupedCleanup || v.group !== "cleanup"))
        .map((v) => [v.name, v.example]),
    );
    samples.action = t.event === "role_change" ? "updated" : "ban";
    samples.notice = t.event === "thread_create" ? "created" : "Prior moderation";
    if (groupedCleanup) {
      const supplied = new Set([
        "mention",
        "user_id",
        "rule",
        "rule_id",
        "guild",
        "time",
        "event",
        "emoji",
        ...cleanupVariables,
      ]);
      samples.event = t.event;
      for (const name of keys) {
        if (!supplied.has(name)) samples[name] = "unavailable for grouped cleanup";
      }
    }
    const preview = templateEmbedPreview(t, template, samples);
    return h(
      "div",
      { className: "template-preview" },
      h("strong", {}, groupedCleanup ? "Grouped cleanup preview" : "Preview"),
      groupedCleanup && h("p", { className: "muted" }, "Individual notices use the built-in layout."),
      h(LogEmbedPreview, { embed: preview }),
    );
  }

  /** @param {{ record: TemplateConfigRowWire }} props */
  function TemplateCard({ record: t }) {
    const FieldTextarea = getFieldTextarea();
    const textRef = useRef(/** @type {HTMLTextAreaElement | null} */ (null));
    const text = h(FieldTextarea, {
      ref: textRef,
      draftKey: `template:${t.event}:text`,
      className: "mono template-input",
      rows: 8,
      spellCheck: false,
      defaultValue: t.effective,
    });
    const scopeSelRef = useRef(/** @type {HTMLSelectElement | null} */ (null));
    const ownTemplate = getGuildId() !== "0" && t.guild_override != null;
    return h(
      DraftCard,
      { group: `template:${t.event}`, className: "template-card" },
      h(
        "div",
        { className: "sf-card-body" },
        eventHeading(t.event),
        h(
          "div",
          { className: "template-workspace" },
          canEditSettings() && h(
            "div",
            { className: "template-editor" },
            field("Message template", text),
            h(TemplateVariableChips, {
              event: t.event,
              textRef,
              draftKey: `template:${t.event}:text`,
              group: `template:${t.event}`,
              defaultValue: t.effective,
            }),
          ),
          h(TemplatePreview, { record: t }),
        ),
        canEditSettings() && h(
          AdministratorSection,
          {
            owner: isBotOwner(),
            hint: `A global save changes this template on every server that has no template of its own for this event.${
              ownTemplate ? " This server has its own, which stays in use until you choose Reset to global." : ""
            }`,
          },
          field("Save to", scopeSelect(scopeSelRef, "This server", "Global", true, `template:${t.event}:scope`)),
        ),
        canEditSettings() && h(
          "div",
          { className: "editor-footer" },
          h(
            "div",
            { className: "row" },
            h(
              ActionButton,
              {
                variant: "filled",
                size: "sm",
                onClick: async () => {
                  const textEl = textRef.current;
                  if (!textEl) return;
                  await reloadAfter(
                    () =>
                      api(`/api/guilds/${getGuildId()}/templates/${t.event}`, "PUT", {
                        // Without the owner's picker, a save is for this server.
                        scope: scopeSelRef.current?.value ?? "guild",
                        template: textEl.value,
                      }),
                    () => toast("Template saved", "success"),
                  );
                },
              },
              "Save",
            ),
            h(
              ActionButton,
              {
                size: "sm",
                onClick: async () => {
                  const question = `Reset ${eventLabel(t.event)} to the global template? This discards this server's own template.`;
                  if (!(await confirmReset(question, "Reset template"))) return;
                  await reloadAfter(
                    () =>
                      api(`/api/guilds/${getGuildId()}/templates/${t.event}`, "DELETE", { scope: "guild" }),
                    () => toast("Reset", "success"),
                  );
                },
              },
              "Reset to global",
            ),
          ),
        ),
      ),
    );
  }

  function tabTemplates() {
    return h(
      "div",
      {},
      pageHeader(
        "Event templates",
        "Customize the messages sent to your log channels. Edit a template, review the sample, then save it.",
      ),
      h(
        "details",
        { className: "reference-panel" },
        h("summary", {}, "Template variables"),
        h(
          "p",
          { className: "muted" },
          "Variables are swapped for real details when the bot posts. Each template lists the ones its event has; click one to add it. A variable marked ? isn't always filled in; point at it to see what shows instead.",
        ),
        ...TEMPLATE_VARIABLE_GROUPS.map(([group, label]) =>
          h(
            "div",
            { key: group, className: "template-variable-group" },
            h("h3", {}, label),
            h(
              Table,
              null,
              h(
                Table.Thead,
                {},
                h(Table.Tr, {}, h(Table.Th, {}, "Variable"), h(Table.Th, {}, "What it is"), h(Table.Th, {}, "Example")),
              ),
              h(
                Table.Tbody,
                {},
                ...TEMPLATE_VARIABLES.filter((v) => v.group === group).map((v) =>
                  h(
                    Table.Tr,
                    { key: v.name },
                    h(Table.Td, {}, h("code", {}, `{${v.name}}`)),
                    h(Table.Td, {}, v.meaning),
                    h(Table.Td, {}, h("code", {}, v.example)),
                  ),
                ),
              ),
            ),
          ),
        ),
        h(
          "details",
          { className: "template-rendering-notes" },
          h("summary", {}, "How rendering works"),
          h("ul", {}, ...TEMPLATE_RENDERING_NOTES.map((note) => h("li", { key: note }, note))),
        ),
      ),
      ...getConfig().templates.map((t) => h(TemplateCard, { key: t.event, record: t })),
    );
  }

  // The channel an event is sent to, or "" while it has none.
  /** @param {LogChannelRow} lc */
  function logDestination(lc) {
    const id = String(lc.effective ?? "0");
    return id === "0" ? "" : id;
  }

  /** @param {string} state */
  const actionWaiting = (state) => ["pending", "claimed", "running"].includes(state);

  /** @param {LogChannelRow} lc */
  function pendingText({ pending_action: action }) {
    return action ? (actionWaiting(action.state) ? "queued" : action.state) : null;
  }

  // IDs still typed in a section's boxes are added by that section's own save button.
  function usePendingIds() {
    return useRef(/** @type {Set<PendingIdFlushFn>} */ (new Set())).current;
  }

  /** @param {{ lc: LogChannelRow, names: ServerNamesState }} props */
  function LogDestination({ lc, names }) {
    const draftKey = `log:${lc.event}:channel`;
    const savedFields = [draftKey, `${draftKey}:text`];
    const current = logDestination(lc);
    const destination = useDraftIds(draftKey, current ? [current] : []);
    const pending = usePendingIds();
    /**
     * @param {"PUT" | "DELETE"} method
     * @param {{ channel_id?: string }} body
     */
    const submit = async (method, body) => {
      const job = await submitBotAction(`/api/guilds/${getGuildId()}/logchannels/${lc.event}`, method, body);
      if (!applyQueuedLogChannel(job)) return;
      renderLogChannels(savedFields);
      if (actionWaiting(job.state)) scheduleLogChannelReconcile(job);
      else if (job.state !== "succeeded") await reconcileQueuedLogChannel(job);
    };
    return h(
      "div",
      { className: "routing-fields" },
      h(IdPicker, {
        kind: "channel",
        label: "Destination channel",
        idLabel: "Destination channel ID",
        single: true,
        draft: false,
        textKey: `${draftKey}:text`,
        names,
        postable: true,
        pending,
        ...destination,
      }),
      h(
        "div",
        { className: "row routing-actions" },
        h(
          ActionButton,
          {
            variant: "filled",
            size: "sm",
            savedFields,
            onClick: async () => {
              if (!flushPendingIds(pending)) return;
              const [channelId] = destination.ids;
              if (!channelId) {
                toast("Choose a channel, or use Clear to stop these reports.", "error");
                return;
              }
              await submit("PUT", { channel_id: channelId });
            },
          },
          "Set",
        ),
        h(ActionButton, { size: "sm", savedFields, onClick: () => submit("DELETE", {}) }, "Clear"),
      ),
    );
  }

  /** @param {{ lc: LogChannelRow, names: ServerNamesState, rememberUser: RememberUserFn, focused: boolean }} props */
  function LogIgnores({ lc, names, rememberUser, focused }) {
    const guildId = getGuildId();
    const enrollmentId = getConfig().enrollment_id;
    const usersKey = `log:${lc.event}:users`;
    const channelsKey = `log:${lc.event}:channels`;
    const savedFields = [usersKey, `${usersKey}:text`, channelsKey, `${channelsKey}:text`];
    const users = useDraftIds(usersKey, lc.ignore?.users ?? []);
    const channels = useDraftIds(channelsKey, lc.ignore?.channels ?? []);
    const pending = usePendingIds();
    // Closed in the full list to keep it short, unless unsaved edits would be hidden.
    const edited = useStore(ui, ({ drafts }) => savedFields.some((key) => key in drafts));
    const [open, setOpen] = useState(focused);
    useEffect(() => {
      if (edited) setOpen(true);
    }, [edited]);
    const counts = [
      users.ids.length && `${users.ids.length} ${users.ids.length === 1 ? "member" : "members"}`,
      channels.ids.length && `${channels.ids.length} ${channels.ids.length === 1 ? "channel" : "channels"}`,
    ].filter(Boolean).join(", ");
    const save = async () => {
      if (!flushPendingIds(pending)) return;
      const saved = /** @type {LogFilterResponseWire} */ (
        await api(`/api/guilds/${guildId}/logfilters/${lc.event}`, "PUT", {
          users: users.ids,
          channels: channels.ids,
        }, undefined, async () => {
          const config = /** @type {GuildConfigResponseWire} */ (await apiRead(`/api/guilds/${guildId}/config`));
          if (config.enrollment_id !== enrollmentId) {
            throw new Error("Bot membership changed. Reload and review this server before saving again.");
          }
          const row = config.log_channels.find((entry) => entry.event === lc.event);
          if (!row?.ignore) {
            throw new Error("Could not confirm current ignore list. Reload and review this server before saving again.");
          }
          return { ignore: row.ignore };
        })
      );
      lc.ignore = saved.ignore;
      toast("Ignore list saved", "success");
      renderLogChannels(savedFields);
    };
    return h(
      "details",
      {
        className: "editor-advanced log-ignore-section",
        open,
        onToggle: (/** @type {React.SyntheticEvent<HTMLDetailsElement>} */ event) => setOpen(event.currentTarget.open),
      },
      h("summary", {}, "Event ignores ", h("span", { className: "muted" }, counts || "None")),
      open && h("p", { className: "field-help" }, "Skip reports about these members or from these channels. Leave empty to report all."),
      open && h(
        "div",
        { className: "ignore-fields" },
        h(IdPicker, {
          kind: "user",
          label: "Ignored members and bots",
          draft: false,
          textKey: `${usersKey}:text`,
          names,
          rememberUser,
          pending,
          ...users,
        }),
        h(IdPicker, {
          kind: "channel",
          label: "Ignored channels",
          idLabel: "Ignored channel ID",
          draft: false,
          textKey: `${channelsKey}:text`,
          names,
          pending,
          ...channels,
        }),
      ),
      open && h(ActionButton, { size: "sm", savedFields, onClick: save }, "Save ignores"),
    );
  }

  /** @param {{ lc: LogChannelRow, names: ServerNamesState }} props */
  function LogRouteFacts({ lc, names }) {
    const destination = logDestination(lc);
    /** @type {readonly (readonly ["channel" | "user", string, readonly string[], string])[]} */
    const facts = [
      ["channel", "Destination channel", destination ? [destination] : [], "Not set"],
      ["user", "Ignored members and bots", lc.ignore?.users ?? [], "None"],
      ["channel", "Ignored channels", lc.ignore?.channels ?? [], "None"],
    ];
    return h(
      "ul",
      { className: "sf-wb-steps" },
      ...facts.map(([kind, label, ids, empty]) =>
        h(
          "li",
          { key: label, className: "sf-wb-step" },
          h("strong", null, label),
          ids.length
            ? h("ul", { className: "picker-chips" }, ids.map((id) => h(PickerChip, { key: id, kind, id, names })))
            : h("span", { className: "muted" }, empty),
        ),
      ),
    );
  }

  /** @param {{ lc: LogChannelRow, names: ServerNamesState, rememberUser: RememberUserFn, focused: boolean }} props */
  function LogChannelCard({ lc, names, rememberUser, focused }) {
    const pending = pendingText(lc);
    return h(
      DraftCard,
      {
        group: `log:${lc.event}`,
        component: "section",
        className: "list-card log-channel-card",
        "aria-label": eventLabel(lc.event),
      },
      h(
        "div",
        { className: "sf-card-body" },
        h(
          "div",
          { className: "row title-row" },
          eventHeading(lc.event),
          pending && h(Badge, { component: "span", className: "badge badge-warning" }, pending),
        ),
        canEditSettings()
          ? h(
              React.Fragment,
              null,
              h(LogDestination, { lc, names }),
              h(LogIgnores, { lc, names, rememberUser, focused }),
            )
          : h(LogRouteFacts, { lc, names }),
      ),
    );
  }

  function tabLogChannels() {
    const guildId = getGuildId();
    const cfg = getConfig();
    const enrollmentId = cfg?.enrollment_id ?? null;
    const channels = cfg.log_channels.filter((lc) => lc.event !== "system");
    /** @param {string} saved */
    const resolveEvent = (saved) => (saved === "all" || channels.some((lc) => lc.event === saved) ? saved : "all");
    const [selectedEvent, setSelectedEventState] = useState(() =>
      resolveEvent(getWorkbenchView(guildId, enrollmentId).logs.event),
    );
    useEffect(() => {
      setSelectedEventState(resolveEvent(getWorkbenchView(guildId, enrollmentId).logs.event));
    }, [guildId, enrollmentId]);
    /** @param {string} event */
    const setSelectedEvent = (event) => {
      patchWorkbenchView(guildId, enrollmentId, "logs", { event });
      setSelectedEventState(event);
    };
    const activeEvent = resolveEvent(selectedEvent);
    // One read names every card. The list keeps its identity until the ignored members change.
    const ignoredUsers = channels.flatMap((lc) => lc.ignore?.users ?? []).join();
    const [names, rememberUser] = useServerNames(
      useMemo(() => (ignoredUsers ? ignoredUsers.split(",") : []), [ignoredUsers]),
    );
    const namesHint = canEditSettings() ? ruleNamesHint(names) : null;
    useEffect(() => {
      const visibility = () => {
        pauseLogChannelPolls(document.visibilityState !== "visible");
        resumeLogChannelPolls();
      };
      document.addEventListener("visibilitychange", visibility);
      resumeLogChannelPolls();
      return () => {
        document.removeEventListener("visibilitychange", visibility);
        pauseLogChannelPolls(
          getTab() !== "logchannels" || getGuildId() !== guildId || getConfig()?.enrollment_id !== enrollmentId,
        );
      };
    }, [guildId, enrollmentId]);
    const routedCount = channels.filter(logDestination).length;
    const visible = activeEvent === "all" ? channels : channels.filter((lc) => lc.event === activeEvent);
    return h(
      "div",
      {},
      pageHeader(
        "Log channels",
        "Pick a channel in this server for each kind of event report.",
        h(
          ActionButton,
          {
            variant: "default",
            size: "sm",
            onClick: async () => {
              if (await loadConfig()) renderTab();
            },
          },
          "Refresh configuration",
        ),
      ),
      h(
        "div",
        { className: "sf-workbench sf-workbench-logs" },
        channels.length > 0 && h(
          SentinelCard,
          { component: "nav", className: "sf-log-nav", "aria-label": "Log event streams" },
          h(
            ActionButton,
            {
              component: UnstyledButton,
              type: "button",
              className: `sf-log-nav-btn${activeEvent === "all" ? " sf-log-nav-active" : ""}`,
              "aria-pressed": activeEvent === "all" ? "true" : "false",
              onClick: () => setSelectedEvent("all"),
            },
            h("span", null, "All streams"),
            h("span", { className: "sf-log-nav-dest" }, `${routedCount}/${channels.length} set`),
          ),
          ...channels.map((lc) => {
            const destination = logDestination(lc);
            const channel = names.channels.find(({ id }) => id === destination);
            const active = activeEvent === lc.event;
            return h(
              ActionButton,
              {
                component: UnstyledButton,
                key: lc.event,
                type: "button",
                className: `sf-log-nav-btn${active ? " sf-log-nav-active" : ""}`,
                "aria-pressed": active ? "true" : "false",
                onClick: () => setSelectedEvent(lc.event),
              },
              h("span", null, eventLabel(lc.event)),
              h(
                "span",
                { className: "sf-log-nav-dest", title: destination || undefined },
                pendingText(lc) ?? (channel ? `#${channel.name}` : destination || "Not set"),
              ),
            );
          }),
        ),
        h(
          "div",
          { className: "sf-wb-list" },
          namesHint && h("p", { className: "field-help" }, namesHint),
          // Opening one event starts its card afresh, with its ignores shown.
          ...visible.map((lc) =>
            h(LogChannelCard, { key: `${activeEvent}:${lc.event}`, lc, names, rememberUser, focused: activeEvent !== "all" }),
          ),
        ),
        h(
          ListCard,
          { title: "Good to know" },
          h(
            "ul",
            { className: "list-notes" },
            ...[
              "You can also paste a channel ID, #mention or channel link.",
              "A change shows as queued until the bot handles it or it expires. It then updates by itself.",
              "Bot actions shows the full result of each change.",
            ].map((note) => h("li", { key: note }, note)),
          ),
        ),
      ),
    );
  }

  return { tabTemplates, tabLogChannels };
}
