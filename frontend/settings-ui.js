/**
 * Settings tab (tabSettings) and Web UI access-role editor (AccessRolesCard).
 */
import React, { useEffect, useRef, useState } from "react";
import { isUnauthenticated } from "./api-client.js";
import { ACCESS_LEVELS, advanceRoleRevision } from "./enrollment-model.js";
import { readAccessFailed } from "./read-cache.js";
import { parseSnowflake, splitIds } from "./snowflake.js";
import { useStore } from "./state.js";
import { DraftCard, GoodToKnow, field, pageHeader } from "./ui-primitives.js";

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
 *   style?: React.CSSProperties,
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
 *   FieldInput: React.ComponentType<SettingsFieldInputProps>,
 *   FieldSelect: React.ComponentType<SettingsFieldSelectProps>,
 *   IconButton: React.ComponentType<SettingsIconButtonProps>,
 *   ListCard: React.ComponentType<SettingsListCardProps>,
 *   api: (path: string, method?: string, body?: unknown, signal?: AbortSignal, reconcileRecovered?: () => Promise<unknown>) => Promise<unknown>,
 *   apiRead: (path: string, signal?: AbortSignal) => Promise<unknown>,
 *   canManageServer: () => boolean,
 *   confirmAction: (message: string, options?: ConfirmActionOptions) => Promise<boolean>,
 *   currentDrafts: () => Record<string, DraftEntry>,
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
 * }} SettingsDeps
 */

/** @type {readonly ("all" | "rules" | "badwords" | "commands" | "templates" | "settings")[]} */
const COPY_SECTIONS = ["all", "rules", "badwords", "commands", "templates", "settings"];

/**
 * @param {readonly AccessRoleWire[]} roles
 * @returns {AccessRoleDraftRow[]}
 */
function accessRoleRows(roles) {
  return roles.map((role) => ({ ...role, key: crypto.randomUUID() }));
}

/**
 * Bind Settings tab and AccessRolesCard to workspace runtime helpers.
 *
 * @param {SettingsDeps} deps
 */
export function createSettingsTab(deps) {
  const {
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
  } = deps;

  // Role -> access mappings for this server. Only Manage Server sees this card;
  // the API refuses the read and the save for everyone else.
  /**
   * @param {{
   *   settings: AccessRoleSettingsState | null,
   *   revisions: React.MutableRefObject<RoleRevisions>,
   * }} props
   */
  function AccessRolesCard({ settings, revisions }) {
    const guildId = getGuildId();
    const [savedRows, setSavedRows] = useState(/** @type {AccessRoleDraftRow[] | null} */ (null));
    const baselineRows = savedRows ?? settings?.roles ?? null;
    const ttl = settings?.ttl_secs || 30;
    const draftKey = "settings:access-roles";
    const draftRows = useStore(
      ui,
      ({ drafts }) => /** @type {AccessRoleDraftRow[] | undefined} */ (drafts[draftKey]?.value),
    );
    const rows = baselineRows === null ? null : draftRows ?? baselineRows;
    /** @param {AccessRoleDraftRow[]} next */
    const changeRows = (next) => {
      /** @param {readonly AccessRoleDraftRow[]} items */
      const values = (items) => JSON.stringify(items.map(({ role_id, level }) => ({ role_id, level })));
      const nextDrafts = { ...currentDrafts() };
      if (baselineRows !== null && values(next) === values(baselineRows)) delete nextDrafts[draftKey];
      else nextDrafts[draftKey] = { value: next, group: "access-roles" };
      ui.set({ drafts: nextDrafts, edits: Object.keys(nextDrafts).length > 0 ? "dirty" : "clean" });
    };
    /**
     * @param {string} key
     * @param {Partial<AccessRoleDraftRow>} patch
     */
    const update = (key, patch) => {
      if (!rows) return;
      changeRows(rows.map((row) => (row.key === key ? { ...row, ...patch } : row)));
    };
    return h(
      DraftCard,
      { group: "access-roles" },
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
          ? h("p", { className: "muted", role: "status" }, "Loading roles…")
          : isPreview()
            ? rows.length
              ? h("ul", { className: "sf-list" }, ...rows.map((row) =>
                  h("li", { key: row.key, className: "sf-list-row" },
                    h("div", { className: "sf-list-main" },
                      h("span", null, `${row.role_id} — ${ACCESS_LEVELS.find(([level]) => level === row.level)?.[1] || row.level}`),
                    ),
                  ),
                ))
              : h("p", { className: "muted" }, "No roles have Web UI access.")
            : h(
              React.Fragment,
              null,
              rows.length === 0 && h("p", { className: "muted" }, "No roles have Web UI access."),
              ...rows.map((row) =>
                h(
                  "div",
                  { key: row.key, className: "row form-row access-role-row" },
                  field(
                    "Role ID",
                    h(FieldInput, {
                      type: "text",
                      value: row.role_id,
                      placeholder: "Discord role (ID or <@&id> mention)",
                      onChange: (event) => update(row.key, { role_id: event.target.value }),
                    }),
                  ),
                  field(
                    "Access",
                    h(
                      FieldSelect,
                      {
                        value: row.level,
                        onChange: (event) =>
                          update(row.key, { level: /** @type {AccessLevel} */ (event.target.value) }),
                      },
                      ACCESS_LEVELS.map(([value, label]) => h("option", { key: value, value }, label)),
                    ),
                  ),
                  h(IconButton, {
                    action: "remove",
                    label: "Remove role",
                    type: "button",
                    onClick: () => {
                      changeRows(rows.filter((item) => item.key !== row.key));
                    },
                  }),
                ),
              ),
              h(
                "div",
                { className: "sf-card-actions" },
                h(
                  ActionButton,
                  {
                    variant: "default",
                    type: "button",
                    disabled: rows.length >= 32,
                    onClick: () => changeRows([...rows, ...accessRoleRows([{ role_id: "", level: "dashboard" }])]),
                  },
                  "Add role",
                ),
                h(
                  ActionButton,
                  {
                    variant: "filled",
                    onClick: async () => {
                      const roles = rows.map((row) => {
                        const id = parseSnowflake(String(row.role_id).trim());
                        if (!id) throw new Error("Enter each role as a Discord role ID or <@&id> mention");
                        return { role_id: id, level: row.level };
                      });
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

  function tabSettings() {
    const cfg = getConfig();
    const ov = cfg.settings_override || {};
    const prefixRef = useRef(/** @type {HTMLInputElement | null} */ (null));
    const prefix = h(FieldInput, {
      ref: prefixRef,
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
      draftKey: "global:prefix",
      type: "text",
      defaultValue: cfg.global_settings.prefix,
    });

    /**
     * Clear one override field via API null (inherit parent).
     *
     * @param {"prefix" | "bot_name"} fieldName
     */
    async function inheritField(fieldName) {
      await reloadAfter(
        () => api(`/api/guilds/${getGuildId()}/settings`, "PUT", { [fieldName]: null }),
        () => toast(`Using global ${fieldName.replaceAll("_", " ")}`, "success"),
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
        input,
        hint ? h("p", { className: "muted", style: { margin: ".25rem 0 0", fontSize: ".75rem" } }, hint) : null,
        hasOv && allowInheritance
          ? h(
              ActionButton,
              {
                size: "sm",
                type: "button",
                savedFields: [draftKey],
                style: { marginTop: ".375rem" },
                onClick: () => inheritField(overrideKey),
              },
              "Use global",
            )
          : null,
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
        { key: "this-server", group: "settings" },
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
            { className: "row" },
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

    const [roleBaseline, setRoleBaseline] = useState(/** @type {string | null} */ (null));
    const [accessRoleSettings, setAccessRoleSettings] = useState(
      /** @type {AccessRoleSettingsState | null} */ (null),
    );
    const roleInputRef = useRef(/** @type {HTMLInputElement | null} */ (null));
    const roleInput = h(FieldInput, {
      ref: roleInputRef,
      draftKey: "settings:roles",
      defaultValue: roleBaseline ?? "",
      type: "text",
      placeholder: "role id, <@&id> mention, comma-separated",
    });
    const roleRevisions = useRef(/** @type {RoleRevisions} */ ({ access: "", caseRemoval: "" }));
    const caseRoleWriteGeneration = useRef(0);
    const canManageRoles = canManageServer();
    const canEditCaseRemoval = canManageRoles && !isPreview() && selectedGuild()?.can_delete_cases === true;
    useEffect(() => {
      if (!canManageRoles) return undefined;
      let active = true;
      const guildId = getGuildId();
      const casePath = `/api/guilds/${guildId}/case-delete-roles`;
      const enrollment = pageEnrollment(casePath, "POST");
      const isCurrent = () => active && getGuildId() === guildId && pageEnrollment(casePath, "POST") === enrollment;
      const initialCaseGeneration = caseRoleWriteGeneration.current;
      const load = async () => {
        const accessPath = `/api/guilds/${guildId}/access-roles`;
        const readPath = canEditCaseRemoval ? `${accessPath}?include_case_delete_roles=true` : accessPath;
        /** @type {AccessRolesResponseWire | undefined} */
        let loaded;
        try {
          loaded = /** @type {AccessRolesResponseWire} */ (await apiRead(readPath));
        } catch (error) {
          const status =
            error && typeof error === "object" && "status" in error && typeof error.status === "number"
              ? error.status
              : undefined;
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
            if (isCurrent() && initialCaseGeneration === caseRoleWriteGeneration.current) {
              roleRevisions.current.caseRemoval = caseSettings.revision || "";
              setRoleBaseline((caseSettings.roles || []).join(", "));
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
      });
      return () => {
        active = false;
      };
    }, []);
    if (canManageRoles) cards.push(
      h(AccessRolesCard, { key: "access-roles", settings: accessRoleSettings, revisions: roleRevisions }),
    );
    if (canEditCaseRemoval) cards.push(
      h(
        DraftCard,
        { key: "case-removal", group: "roles" },
        h(
          "div",
          { className: "sf-card-body" },
          h("h3", { className: "sf-card-title" }, "Case removal"),
          h(
            "p",
            { className: "muted" },
            "Server owners and Administrators can remove case records. Removal never undoes a Discord action.",
          ),
          field(
            "Delegated case-removal role IDs",
            roleInput,
            h("p", { className: "field-help" }, "Saved for later. These roles can't remove cases yet."),
          ),
          h(
            "div",
            { className: "sf-card-actions" },
            h(
              ActionButton,
              {
                variant: "default",
                onClick: async () => {
                  const revision = roleRevisions.current.caseRemoval;
                  let recovered = false;
                  const roleValue = roleInputRef.current?.value ?? "";
                  const saved = /** @type {CaseDeleteRolesRevisionResponseWire & { readonly roles?: readonly string[] }} */ (
                    await api(`/api/guilds/${getGuildId()}/case-delete-roles`, "PUT", {
                      roles: splitIds(roleValue),
                      revision,
                    }, undefined, () => {
                      recovered = true;
                      return apiRead(`/api/guilds/${getGuildId()}/case-delete-roles`);
                    })
                  );
                  caseRoleWriteGeneration.current++;
                  advanceRoleRevision(roleRevisions.current, "caseRemoval", recovered ? "" : revision, saved.revision);
                  setRoleBaseline(saved.roles ? saved.roles.join(", ") : roleValue);
                  const drafts = { ...currentDrafts() };
                  delete drafts["settings:roles"];
                  ui.set({ drafts, edits: Object.keys(drafts).length > 0 ? "dirty" : "clean" });

                  toast("Case-removal roles saved", "success");
                },
              },
              "Save case-removal roles",
            ),
          ),
        ),
      ),
    );

    if (isBotOwner()) {
      cards.push(
        h(
          DraftCard,
          { key: "global-defaults", group: "global" },
          h(
            "div",
            { className: "sf-card-body" },
            h("h3", { className: "sf-card-title" }, "Global defaults (applies to all servers)"),
            h(
              "p",
              { className: "muted", style: { marginBottom: ".5rem" } },
              "Every server uses these until it sets its own value.",
            ),
            h(
              "p",
              { className: "field-help" },
              "Rules, templates and commands have their own Global option in each editor.",
            ),
            h(
              "div",
              { className: "row form-actions" },
              field("Global prefix", globalPrefix),
              h(
                ActionButton,
                {
                  variant: "default",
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
      );
    }

    if (canManageServer() && !isPreview()) cards.push(
      h(
        DraftCard,
        { key: "copy-config", group: "copy" },
        h(
          "div",
          { className: "sf-card-body" },
          h("h3", { className: "sf-card-title" }, "Copy configuration from another server"),
          h(
            "p",
            { className: "muted", style: { marginBottom: ".5rem" } },
            "Replace part of this server's setup, or all of it, with another server you manage.",
          ),
          h("p", { className: "field-help" }, "Log channels are never copied."),
          h(
            "div",
            { className: "row" },
            srcSel,
            sectionSel,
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

    return h("div", {}, pageHeader("Settings", "Server prefix, bot nickname, access roles, and configuration copy."), ...cards);
  }

  return { tabSettings };
}
