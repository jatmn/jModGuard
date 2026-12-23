/**
 * Settings tab (tabSettings) and Web UI access-role editor (AccessRolesCard).
 */
import React, { useEffect, useRef, useState } from "react";
import { apiErrorStatus, isUnauthenticated } from "./api-client.js";
import { ACCESS_LEVELS, advanceRoleRevision } from "./enrollment-model.js";
import { ruleNamesHint } from "./id-picker-ui.js";
import { readAccessFailed } from "./read-cache.js";
import { useStore } from "./state.js";
import { DraftCard, DraftGroup, GoodToKnow, field, pageHeader } from "./ui-primitives.js";

const h = React.createElement;

/**
 * @typedef {import("./api-types.d.ts").AccessLevel} AccessLevel
 * @typedef {import("./api-types.d.ts").AccessRoleWire} AccessRoleWire
 * @typedef {import("./api-types.d.ts").AccessRolesResponseWire} AccessRolesResponseWire
 * @typedef {import("./api-types.d.ts").AccessRolesSaveResponseWire} AccessRolesSaveResponseWire
 * @typedef {import("./api-types.d.ts").CaseDeleteRolesResponseWire} CaseDeleteRolesResponseWire
 * @typedef {import("./api-types.d.ts").CaseDeleteRolesRevisionResponseWire} CaseDeleteRolesRevisionResponseWire
 * @typedef {import("./api-types.d.ts").CopyConfigResponseWire} CopyConfigResponseWire
 * @typedef {import("./api-types.d.ts").GuildConfigResponseWire} GuildConfigResponseWire
 * @typedef {import("./api-types.d.ts").MeGuildWire} MeGuildWire
 * @typedef {import("./api-types.d.ts").UpdateSettingsResponseWire} UpdateSettingsResponseWire
 * @typedef {import("./enrollment-model.js").RoleRevisions} RoleRevisions
 * @typedef {import("./id-picker-ui.js").PendingIdFlushFn} PendingIdFlushFn
 * @typedef {import("./id-picker-ui.js").ServerNamesState} ServerNamesState
 * @typedef {ReturnType<typeof import("./id-picker-ui.js").createIdPicker>} PickerUi
 */

/**
 * @typedef {{
 *   readonly role_id: string,
 *   readonly level: AccessLevel,
 *   readonly key: string,
 * }} AccessRoleDraftRow
 */

/**
 * @typedef {{
 *   readonly roles: AccessRoleDraftRow[],
 *   readonly ttl_secs: number,
 * }} AccessRoleSettingsState
 */

/**
 * @typedef {{
 *   readonly value: unknown,
 *   readonly group?: string | null,
 * }} DraftEntry
 */

/**
 * @typedef {{
 *   readonly guildId: string,
 *   readonly id: string,
 * }} CopySourceState
 */

/**
 * @typedef {{
 *   copySource: CopySourceState | null,
 *   drafts: Record<string, DraftEntry>,
 *   edits: "clean" | "dirty",
 * }} SettingsUiSnapshot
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
 *   type?: "button" | "submit" | "reset",
 *   variant?: string,
 *   size?: string,
 *   disabled?: boolean,
 *   savedFields?: readonly string[],
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 *   children?: React.ReactNode,
 * }} SettingsActionButtonProps
 */

/**
 * @typedef {{
 *   action: keyof typeof import("./icons.js").ACTION_ICONS,
 *   label: string,
 *   type?: "button" | "submit" | "reset",
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 * }} SettingsIconButtonProps
 */

/**
 * @typedef {{
 *   ref?: React.Ref<HTMLInputElement>,
 *   className?: string,
 *   draftKey?: string,
 *   type?: string,
 *   defaultValue?: string,
 *   value?: string,
 *   placeholder?: string,
 *   onChange?: (event: React.ChangeEvent<HTMLInputElement>) => void,
 * }} SettingsFieldInputProps
 */

/**
 * @typedef {{
 *   ref?: React.Ref<HTMLSelectElement>,
 *   size?: string,
 *   draftKey?: string,
 *   defaultValue?: string,
 *   value?: string,
 *   onChange?: (event: React.ChangeEvent<HTMLSelectElement>) => void,
 *   children?: React.ReactNode,
 * }} SettingsFieldSelectProps
 */

/**
 * @typedef {{
 *   title: string,
 *   className?: string,
 *   children?: React.ReactNode,
 * }} SettingsListCardProps
 */

/**
 * @typedef {{
 *   ActionButton: React.ComponentType<SettingsActionButtonProps>,
 *   AdministratorSection: typeof import("./rules-ui.js").AdministratorSection,
 *   FieldInput: React.ComponentType<SettingsFieldInputProps>,
 *   FieldSelect: React.ComponentType<SettingsFieldSelectProps>,
 *   IconButton: React.ComponentType<SettingsIconButtonProps>,
 *   IdPicker: PickerUi["IdPicker"],
 *   ListCard: React.ComponentType<SettingsListCardProps>,
 *   PickerChip: PickerUi["PickerChip"],
 *   api: (path: string, method?: string, body?: unknown, signal?: AbortSignal, reconcileRecovered?: () => Promise<unknown>) => Promise<unknown>,
 *   apiRead: (path: string, signal?: AbortSignal) => Promise<unknown>,
 *   canManageServer: () => boolean,
 *   confirmAction: (message: string, options?: ConfirmActionOptions) => Promise<boolean>,
 *   confirmReset: (message: string, title: string, confirmLabel?: string) => Promise<boolean>,
 *   currentDrafts: () => Record<string, DraftEntry>,
 *   flushPendingIds: PickerUi["flushPendingIds"],
 *   getConfig: () => Omit<GuildConfigResponseWire, "log_channels">,
 *   getGuildId: () => string,
 *   getGuilds: () => readonly MeGuildWire[],
 *   handleEvent: (work: () => unknown, event?: unknown) => Promise<void>,
 *   isBotOwner: () => boolean,
 *   isPreview: () => boolean,
 *   pageEnrollment: (path: string, method?: string) => string | null | undefined,
 *   reloadAfter: <T>(work: () => Promise<T>, onSuccess?: (res: T) => void, capturedGuild?: string) => Promise<void>,
 *   reportApiError: (error: unknown) => void,
 *   selectedGuild: () => MeGuildWire | null | undefined,
 *   toast: (message: string, kind?: "info" | "success" | "error") => void,
 *   ui: import("./state.js").StateStore<SettingsUiSnapshot>,
 *   useDraftIds: PickerUi["useDraftIds"],
 *   useServerNames: PickerUi["useServerNames"],
 * }} SettingsDeps
 */

/** @type {readonly ("all" | "rules" | "badwords" | "commands" | "templates" | "settings")[]} */
const COPY_SECTIONS = ["all", "rules", "badwords", "commands", "templates", "settings"];

/**
 * @param {readonly AccessRoleWire[]} roles
 * @returns {AccessRoleDraftRow[]}
 */
function accessRoleRows(roles) {
  return roles.map((role) => ({ ...role, key: role.role_id }));
}

/**
 * Bind Settings tab and AccessRolesCard to workspace runtime helpers.
 *
 * @param {SettingsDeps} deps
 */
export function createSettingsTab(deps) {
  const {
    ActionButton,
    AdministratorSection,
    FieldInput,
    FieldSelect,
    IconButton,
    IdPicker,
    ListCard,
    PickerChip,
    api,
    apiRead,
    canManageServer,
    confirmAction,
    confirmReset,
    currentDrafts,
    flushPendingIds,
    getConfig,
    getGuildId,
    getGuilds,
    handleEvent,
    isBotOwner,
    isPreview,
    pageEnrollment,
    reloadAfter,
    reportApiError,
    selectedGuild,
    toast,
    ui,
    useDraftIds,
    useServerNames,
  } = deps;

  // Role -> access mappings for this server. Only Manage Server sees this card;
  // the API refuses the read and the save for everyone else.
  /**
   * @param {{
   *   settings: AccessRoleSettingsState | null,
   *   revisions: React.MutableRefObject<RoleRevisions>,
   *   names: ServerNamesState,
   *   waiting: string,
   * }} props
   */
  function AccessRolesCard({ settings, revisions, names, waiting }) {
    const guildId = getGuildId();
    const pending = useRef(/** @type {Set<PendingIdFlushFn>} */ (new Set())).current;
    const [savedRows, setSavedRows] = useState(/** @type {AccessRoleDraftRow[] | null} */ (null));
    const baselineRows = savedRows ?? settings?.roles ?? null;
    const ttl = settings?.ttl_secs || 30;
    const draftKey = "settings:access-roles";
    const draftRows = useStore(
      ui,
      ({ drafts }) => /** @type {AccessRoleDraftRow[] | undefined} */ (drafts[draftKey]?.value),
    );
    const rows = baselineRows === null ? null : draftRows ?? baselineRows;
    // Save adds the IDs typed in several rows before the next render, so read the drafts each time.
    const currentRows = () => /** @type {AccessRoleDraftRow[]} */ (currentDrafts()[draftKey]?.value ?? baselineRows ?? []);
    /** @param {string} key */
    const textKey = (key) => `${draftKey}:${key}:text`;
    /** @param {Record<string, DraftEntry>} drafts */
    const hasTyped = (drafts) => Object.keys(drafts).some((key) => key.startsWith(`${draftKey}:`));
    /**
     * @param {AccessRoleDraftRow[]} next
     * @param {string} [removed] key of a removed row, whose typed text goes too
     */
    const changeRows = (next, removed) => {
      /** @param {readonly AccessRoleDraftRow[]} items */
      const values = (items) => items.map(({ role_id, level }) => `${role_id} ${level}`).sort().join();
      const nextDrafts = { ...currentDrafts() };
      if (removed) delete nextDrafts[textKey(removed)];
      // The saved rows have their own keys, so text still typed in a new row would be lost.
      if (baselineRows !== null && !hasTyped(nextDrafts) && values(next) === values(baselineRows)) delete nextDrafts[draftKey];
      else nextDrafts[draftKey] = { value: next, group: "access-roles" };
      ui.set({ drafts: nextDrafts, edits: Object.keys(nextDrafts).length > 0 ? "dirty" : "clean" });
    };
    const typing = useStore(ui, ({ drafts }) => hasTyped(drafts));
    useEffect(() => {
      if (!typing && draftRows) changeRows(currentRows());
    }, [typing]);
    const namesHint = ruleNamesHint(names);
    /**
     * @param {string} key
     * @param {Partial<AccessRoleDraftRow>} patch
     */
    const update = (key, patch) => changeRows(currentRows().map((row) => (row.key === key ? { ...row, ...patch } : row)));
    return h(
      DraftCard,
      { group: "access-roles", className: `list-card${isPreview() ? "" : " settings-wide"}` },
      h(
        "div",
        { className: "sf-card-body" },
        h("h3", { className: "sf-card-title" }, "Web UI access by role"),
        h("p", { className: "muted" }, "Members with a listed role can sign in and open this server only."),
        h(GoodToKnow, {
          items: [
            "Discord’s Ban Members permission allows ban actions at either access level.",
            "Moderator access can also handle deletion requests for this server.",
            "Settings access can also handle deletion requests and edit rules, badwords, known spam and images, templates, log channels and bot settings.",
            "Commands, copying configuration, member import controls, case notes and this list need Manage Server.",
            "Removing case records requires server ownership or both Manage Server and Administrator permissions.",
            `A removed role stops working as soon as the bot sees the change, and within ${ttl >= 120 ? `${Math.round(ttl / 60)} minutes` : `${ttl} seconds`} at most.`,
          ],
        }),
        rows === null
          ? h("p", { className: "muted", role: "status" }, waiting)
          : isPreview()
            ? rows.length
              ? h("ul", { className: "sf-list" }, ...rows.map((row) =>
                  h("li", { key: row.key, className: "sf-list-row" },
                    h("div", { className: "sf-list-main" },
                      h("ul", { className: "picker-chips" }, h(PickerChip, { kind: "role", id: row.role_id, names })),
                      h("span", null, ACCESS_LEVELS.find(([level]) => level === row.level)?.[1] || row.level),
                    ),
                  ),
                ))
              : h("p", { className: "muted" }, "No roles have Web UI access.")
            : h(
              React.Fragment,
              null,
              rows.length === 0 && h("p", { className: "muted" }, "No roles have Web UI access."),
              rows.length > 0 && namesHint && h("p", { className: "field-help" }, namesHint),
              ...rows.map((row) => {
                const ids = row.role_id ? [row.role_id] : [];
                return h(
                  "div",
                  { key: row.key, className: "row form-row access-role-row" },
                  h(IdPicker, {
                    kind: "role",
                    label: "Role",
                    ids,
                    names,
                    pending,
                    single: true,
                    draft: false,
                    textKey: textKey(row.key),
                    onChange: () => update(row.key, { role_id: ids[0] ?? "" }),
                  }),
                  field(
                    "Access",
                    h(
                      "div",
                      { className: "access-role-level" },
                      h(
                        FieldSelect,
                        {
                          size: "sm",
                          value: row.level,
                          onChange: (event) =>
                            update(row.key, { level: /** @type {AccessLevel} */ (event.target.value) }),
                        },
                        ACCESS_LEVELS.map(([value, label]) => h("option", { key: value, value }, label)),
                      ),
                      h(IconButton, {
                        action: "remove",
                        label: "Remove role",
                        type: "button",
                        onClick: () => {
                          changeRows(rows.filter((item) => item.key !== row.key), row.key);
                        },
                      }),
                    ),
                  ),
                );
              }),
              h(
                "div",
                { className: "sf-card-actions" },
                h(
                  ActionButton,
                  {
                    variant: "default",
                    type: "button",
                    disabled: rows.length >= 32,
                    onClick: () => changeRows([...rows, { role_id: "", level: "dashboard", key: crypto.randomUUID() }]),
                  },
                  "Add role",
                ),
                h(
                  ActionButton,
                  {
                    variant: "filled",
                    onClick: async () => {
                      if (!flushPendingIds(pending)) return;
                      const roles = currentRows().map(({ role_id, level }) => ({ role_id, level }));
                      if (roles.some((role) => !role.role_id)) throw new Error("Choose a role in every row, or remove the empty row.");
                      const revision = revisions.current.access;
                      let recovered = false;
                      const saved = /** @type {AccessRolesSaveResponseWire} */ (
                        await api(`/api/guilds/${guildId}/access-roles`, "PUT", {
                          roles,
                          revision,
                        }, undefined, () => {
                          recovered = true;
                          return apiRead(`/api/guilds/${guildId}/access-roles`);
                        })
                      );
                      advanceRoleRevision(revisions.current, "access", recovered ? "" : revision, saved.revision);
                      setSavedRows(accessRoleRows(saved.roles || roles));
                      const nextDrafts = { ...currentDrafts() };
                      delete nextDrafts[draftKey];
                      ui.set({ drafts: nextDrafts, edits: Object.keys(nextDrafts).length > 0 ? "dirty" : "clean" });
                      toast("Web UI access roles saved", "success");
                    },
                  },
                  "Save access roles",
                ),
              ),
            ),
      ),
    );
  }

  // Shown once the stored roles are loaded: roles picked before then would replace them.
  /**
   * @param {{
   *   saved: readonly string[],
   *   revisions: React.MutableRefObject<RoleRevisions>,
   *   names: ServerNamesState,
   *   onSaved: (roles: readonly string[]) => void,
   * }} props
   */
  function CaseRemovalRoles({ saved: savedRoles, revisions, names, onSaved }) {
    const pending = useRef(/** @type {Set<PendingIdFlushFn>} */ (new Set())).current;
    const { ids, onChange } = useDraftIds("settings:roles", savedRoles);
    const namesHint = ruleNamesHint(names);
    return h(
      React.Fragment,
      null,
      namesHint && h("p", { className: "field-help" }, namesHint),
      h(IdPicker, {
        kind: "role",
        label: "Delegated case-removal roles",
        hint: "Saved for later. These roles can't remove cases yet.",
        ids,
        names,
        pending,
        draft: false,
        textKey: "settings:roles:text",
        onChange,
      }),
      h(
        "div",
        { className: "sf-card-actions" },
        h(
          ActionButton,
          {
            variant: "filled",
            onClick: async () => {
              if (!flushPendingIds(pending)) return;
              const revision = revisions.current.caseRemoval;
              let recovered = false;
              const saved = /** @type {CaseDeleteRolesRevisionResponseWire & { readonly roles?: readonly string[] }} */ (
                await api(`/api/guilds/${getGuildId()}/case-delete-roles`, "PUT", {
                  roles: ids,
                  revision,
                }, undefined, () => {
                  recovered = true;
                  return apiRead(`/api/guilds/${getGuildId()}/case-delete-roles`);
                })
              );
              advanceRoleRevision(revisions.current, "caseRemoval", recovered ? "" : revision, saved.revision);
              onSaved(saved.roles ?? ids);
              const drafts = { ...currentDrafts() };
              delete drafts["settings:roles"];
              ui.set({ drafts, edits: Object.keys(drafts).length > 0 ? "dirty" : "clean" });

              toast("Case-removal roles saved", "success");
            },
          },
          "Save case-removal roles",
        ),
      ),
    );
  }

  function tabSettings() {
    const cfg = getConfig();
    const ov = cfg.settings_override || {};
    const prefixRef = useRef(/** @type {HTMLInputElement | null} */ (null));
    const prefix = h(FieldInput, {
      ref: prefixRef,
      className: "prefix-input",
      draftKey: "settings:prefix",
      type: "text",
      defaultValue: cfg.settings.prefix,
    });
    const botNameRef = useRef(/** @type {HTMLInputElement | null} */ (null));
    const botName = h(FieldInput, {
      ref: botNameRef,
      draftKey: "settings:bot_name",
      type: "text",
      defaultValue: cfg.settings.bot_name,
    });

    const srcSelRef = useRef(/** @type {HTMLSelectElement | null} */ (null));
    const srcSel = h(
      FieldSelect,
      {
        ref: srcSelRef,
        draftKey: "copy:source",
        defaultValue: "",
        onChange: (event) =>
          handleEvent(
            async () => {
              ui.set({ copySource: null });
              const guildId = srcSelRef.current?.value ?? "";
              if (!guildId) return;
              const source = /** @type {GuildConfigResponseWire} */ (await apiRead(`/api/guilds/${guildId}/config`));
              if (srcSelRef.current?.value === guildId && source.enrollment_id) {
                ui.set({ copySource: { guildId, id: source.enrollment_id } });
              }
            },
            event,
          ),
      },
      h("option", { value: "" }, "Select a source server"),
      ...getGuilds()
        .filter((g) => g.id !== getGuildId() && g.access === "manage")
        .map((g) => h("option", { key: g.id, value: g.id }, g.name)),
    );
    const sectionSelRef = useRef(/** @type {HTMLSelectElement | null} */ (null));
    const sectionSel = h(
      FieldSelect,
      { ref: sectionSelRef, draftKey: "copy:section", defaultValue: "all" },
      COPY_SECTIONS.map((s) =>
        h("option", { key: s, value: s }, s === "all" ? "everything" : s),
      ),
    );
    const globalPrefixRef = useRef(/** @type {HTMLInputElement | null} */ (null));
    const globalPrefix = h(FieldInput, {
      ref: globalPrefixRef,
      className: "prefix-input",
      draftKey: "global:prefix",
      type: "text",
      defaultValue: cfg.global_settings.prefix,
    });

    /** @param {string} name */
    const confirmInherit = (name) =>
      confirmReset(`Use the global ${name}? This discards this server's own ${name}.`, `Use global ${name}`, "Use global");

    /**
     * Clear one override field via API null (inherit parent).
     *
     * @param {"prefix" | "bot_name"} fieldName
     */
    async function inheritField(fieldName) {
      const name = fieldName.replaceAll("_", " ");
      if (!(await confirmInherit(name))) return;
      await reloadAfter(
        () => api(`/api/guilds/${getGuildId()}/settings`, "PUT", { [fieldName]: null }),
        () => toast(`Using global ${name}`, "success"),
      );
    }

    /**
     * @param {string} labelText
     * @param {React.ReactElement} input
     * @param {string} draftKey
     * @param {"prefix" | "bot_name"} overrideKey
     * @param {string | null} hint
     * @param {boolean} [allowInheritance]
     */
    function settingsField(labelText, input, draftKey, overrideKey, hint, allowInheritance = true) {
      const hasOv = ov[overrideKey] != null;
      return field(
        labelText,
        hasOv && allowInheritance
          ? h(
              "div",
              { className: "row" },
              input,
              h(
                ActionButton,
                {
                  size: "sm",
                  type: "button",
                  savedFields: [draftKey],
                  onClick: () => inheritField(overrideKey),
                },
                "Use global",
              ),
            )
          : input,
        hint ? h("p", { className: "field-help" }, hint) : null,
      );
    }

    /** @type {React.ReactNode[]} */
    const cards = [];
    if (isPreview()) cards.push(
      h(ListCard, { key: "this-server", title: "This server" },
        h("p", null, `Prefix: ${cfg.settings.prefix}`),
        h("p", null, `Bot nickname: ${cfg.settings.bot_name || "Default"}`),
      ),
    );
    else cards.push(
      h(
        DraftCard,
        { key: "this-server", group: "settings", className: "list-card" },
        h(
          "div",
          { className: "sf-card-body" },
          h("h3", { className: "sf-card-title" }, "This server"),
          cfg.nickname_reconcile?.state === "terminal"
            ? h(
                "p",
                { className: "error" },
                `Discord nickname needs operator action: ${cfg.nickname_reconcile.last_error || cfg.nickname_reconcile.last_error_code || "permanent Discord rejection"}`,
              )
            : cfg.nickname_reconcile?.state === "dormant"
              ? h(
                  "p",
                  { className: "muted" },
                  "Discord nickname updates are paused. Once the bot is in this server, select Re-sync Discord nickname.",
                )
              : null,
          h(
            "div",
            { className: "row form-row" },
            settingsField(
              "Prefix",
              prefix,
              "settings:prefix",
              "prefix",
              ov.prefix != null ? "Server override — clear field + Save, or Use global" : null,
            ),
            settingsField(
              "Bot nickname",
              botName,
              "settings:bot_name",
              "bot_name",
              "Empty clears the Discord nickname. Nicknames are configured per server.",
              false,
            ),
          ),
          h(
            "div",
            { className: "sf-card-actions" },
            h(
              ActionButton,
              {
                variant: "filled",
                onClick: async () => {
                  // Tri-state body: omit unchanged, null clears override, value sets.
                  // Only send fields the operator actually changed — always sending
                  // bot_name re-applied a stale input when global nick changed elsewhere.
                  // bot_name empty is special (AGENTS): persist "" to clear Discord nick — not inherit.
                  /** @type {{ prefix?: string | null, bot_name?: string }} */
                  const body = {};
                  const rawPrefix = String(prefixRef.current?.value ?? "").trim();
                  if (rawPrefix === "") {
                    if (ov.prefix != null) body.prefix = null;
                    else {
                      toast("Prefix cannot be empty (Use global to inherit)", "error");
                      return;
                    }
                  } else if (rawPrefix !== cfg.settings.prefix) {
                    body.prefix = rawPrefix;
                  }
                  const botNameValue = botNameRef.current?.value ?? "";
                  if (botNameValue !== cfg.settings.bot_name) {
                    body.bot_name = botNameValue;
                  }
                  if (body.prefix === undefined && body.bot_name === undefined) {
                    toast("No settings changes", "success");
                    return;
                  }
                  if (body.prefix === null && !(await confirmInherit("prefix"))) return;
                  await reloadAfter(
                    () =>
                      /** @type {Promise<UpdateSettingsResponseWire>} */ (
                        api(`/api/guilds/${getGuildId()}/settings`, "PUT", body)
                      ),
                    (res) =>
                      toast(
                        res.nickname_queued ? "Settings saved — Discord nickname queued" : "Settings saved",
                        "success",
                      ),
                  );
                },
              },
              "Save",
            ),
            h(
              ActionButton,
              {
                variant: "default",
                savedFields: [],
                onClick: async () => {
                  await reloadAfter(
                    () =>
                      /** @type {Promise<UpdateSettingsResponseWire>} */ (
                        api(`/api/guilds/${getGuildId()}/settings`, "PUT", { sync_nickname: true })
                      ),
                    (res) =>
                      toast(
                        res.nickname_queued
                          ? "Discord nickname reconciliation queued"
                          : "No nickname work queued",
                        "success",
                      ),
                  );
                },
              },
              "Re-sync Discord nickname",
            ),
          ),
        ),
      ),
    );

    const [caseRoles, setCaseRoles] = useState(/** @type {readonly string[] | null} */ (null));
    const [accessRoleSettings, setAccessRoleSettings] = useState(
      /** @type {AccessRoleSettingsState | null} */ (null),
    );
    const [rolesRead, setRolesRead] = useState(false);
    const waiting = rolesRead ? "Couldn't load the roles. Reload the page to try again." : "Loading roles…";
    const roleRevisions = useRef(/** @type {RoleRevisions} */ ({ access: "", caseRemoval: "" }));
    const canManageRoles = canManageServer();
    const canEditCaseRemoval = canManageRoles && !isPreview() && selectedGuild()?.can_delete_cases === true;
    const [names] = useServerNames([], canManageRoles);
    useEffect(() => {
      if (!canManageRoles) return undefined;
      let active = true;
      const guildId = getGuildId();
      const casePath = `/api/guilds/${guildId}/case-delete-roles`;
      const enrollment = pageEnrollment(casePath, "POST");
      const isCurrent = () => active && getGuildId() === guildId && pageEnrollment(casePath, "POST") === enrollment;
      const load = async () => {
        const accessPath = `/api/guilds/${guildId}/access-roles`;
        const readPath = canEditCaseRemoval ? `${accessPath}?include_case_delete_roles=true` : accessPath;
        /** @type {AccessRolesResponseWire | undefined} */
        let loaded;
        try {
          loaded = /** @type {AccessRolesResponseWire} */ (await apiRead(readPath));
        } catch (error) {
          const status = apiErrorStatus(error);
          if (!canEditCaseRemoval || readAccessFailed(error, enrollment) ||
            (status && status !== 408 && status !== 429 && status < 500)) throw error;
          if (isCurrent()) reportApiError(error);
        }
        if (!isCurrent()) return;
        try {
          if (canEditCaseRemoval) {
            const caseSettings = loaded?.case_delete_roles == null
              ? /** @type {CaseDeleteRolesResponseWire} */ (await apiRead(casePath))
              : { roles: loaded.case_delete_roles, revision: loaded.revision };
            if (isCurrent()) {
              roleRevisions.current.caseRemoval = caseSettings.revision || "";
              setCaseRoles(caseSettings.roles || []);
            }
          }
        } finally {
          if (isCurrent() && loaded) {
            roleRevisions.current.access = loaded.revision || "";
            setAccessRoleSettings({ roles: accessRoleRows(loaded.roles || []), ttl_secs: loaded.ttl_secs });
          }
        }
      };
      load().catch((e) => {
        if (isCurrent() && !isUnauthenticated(e)) reportApiError(e);
      }).finally(() => {
        if (active) setRolesRead(true);
      });
      return () => {
        active = false;
      };
    }, []);
    if (canEditCaseRemoval) cards.push(
      h(
        DraftCard,
        { key: "case-removal", group: "roles", className: "list-card" },
        h(
          "div",
          { className: "sf-card-body" },
          h("h3", { className: "sf-card-title" }, "Case removal"),
          h(
            "p",
            { className: "muted" },
            "Server owners and Administrators can remove case records. Removal never undoes a Discord action.",
          ),
          caseRoles === null
            ? h("p", { className: "muted", role: "status" }, waiting)
            : h(CaseRemovalRoles, { saved: caseRoles, revisions: roleRevisions, names, onSaved: setCaseRoles }),
        ),
      ),
    );

    if (canManageServer() && !isPreview()) cards.push(
      h(
        DraftCard,
        { key: "copy-config", group: "copy", className: "list-card" },
        h(
          "div",
          { className: "sf-card-body" },
          h("h3", { className: "sf-card-title" }, "Copy configuration from another server"),
          h(
            "p",
            { className: "muted" },
            "Replace part of this server's setup, or all of it, with another server you manage.",
          ),
          h("p", { className: "field-help" }, "Log channels are never copied."),
          h(
            "div",
            { className: "list-form-row" },
            field("Copy from", srcSel),
            field("What to copy", sectionSel),
          ),
          h(
            "div",
            { className: "sf-card-actions" },
            h(
              ActionButton,
              {
                variant: "filled",
                onClick: async () => {
                  const copySource = ui.getSnapshot().copySource;
                  const selectedSourceId = srcSelRef.current?.value ?? "";
                  if (!copySource || copySource.guildId !== selectedSourceId) {
                    toast("Select a source server to load its current configuration", "error");
                    return;
                  }
                  const section = sectionSelRef.current?.value ?? "all";
                  const sourceLabel = srcSelRef.current?.selectedOptions[0]?.textContent ?? selectedSourceId;
                  if (
                    !(await confirmAction(
                      `Copy ${section} from ${sourceLabel}?`,
                      { title: "Copy configuration", confirmLabel: "Copy configuration", destructive: true },
                    ))
                  )
                    return;
                  await reloadAfter(
                    () =>
                      /** @type {Promise<CopyConfigResponseWire>} */ (
                        api(`/api/guilds/${getGuildId()}/copy`, "POST", {
                          from_guild_id: String(selectedSourceId),
                          from_enrollment_id: copySource.id,
                          sections: [section],
                        })
                      ),
                    (res) => {
                      let msg = `Copied: ${(res.copied || []).join(", ") || "(nothing)"}`;
                      if (res.skipped_badwords > 0) {
                        msg += ` (${res.skipped_badwords} invalid badword(s) skipped — not enforced)`;
                      }
                      if (res.skipped_logchannels) {
                        msg += " (log channels skipped — channel IDs are server-specific; set them here)";
                      }
                      if (res.nickname_queued) msg += " (Discord nickname queued)";
                      toast(msg, res.skipped_badwords > 0 || res.skipped_logchannels ? "info" : "success");
                    },
                  );
                },
              },
              "Copy",
            ),
          ),
        ),
      ),
    );

    if (canManageRoles) cards.push(
      h(AccessRolesCard, { key: "access-roles", settings: accessRoleSettings, revisions: roleRevisions, names, waiting }),
    );

    return h(
      "div",
      {},
      pageHeader("Settings", "Server prefix, bot nickname, access roles, and configuration copy."),
      h(
        "div",
        { className: "settings-cards" },
        ...cards,
        h(
          DraftGroup.Provider,
          { value: "global" },
          h(
            AdministratorSection,
            { owner: isBotOwner(), hint: "Changes here reach every server that hasn't set its own value." },
            h("h3", { className: "sf-card-title" }, "Global defaults (applies to all servers)"),
            h("p", { className: "field-help" }, "Rules, templates and commands have their own Global option in each editor."),
            h(
              "div",
              { className: "row form-actions" },
              field("Global prefix", globalPrefix),
              h(
                ActionButton,
                {
                  variant: "filled",
                  onClick: async () => {
                    const raw = String(globalPrefixRef.current?.value ?? "").trim();
                    if (raw === "") {
                      toast("Global prefix cannot be empty", "error");
                      return;
                    }
                    await reloadAfter(
                      () => api(`/api/guilds/0/settings`, "PUT", { prefix: raw }),
                      () => toast("Global prefix saved", "success"),
                    );
                  },
                },
                "Save global prefix",
              ),
            ),
          ),
        ),
      ),
    );
  }

  return { tabSettings };
}
