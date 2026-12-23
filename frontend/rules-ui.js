/**
 * Automod rules workbench tab (tabRules, ruleCard, RuleWorkbenchInspector),
 * shared rule editor chrome (RuleSummary, EditorSection), the list pages' rule
 * card (RuleStatusCard), and rule editor modals (RuleEditor, CustomRuleEditor,
 * OnboardingTrapEditor, BanOptions, RuleAction), plus the quick-switch save.
 */
import React, { useEffect, useRef, useState } from "react";
import { apiErrorMessage } from "./api-client.js";
import { Badge, Paper, UnstyledButton } from "../tools/webui/mantine.js";
import { joinPhrases, roleShown } from "./command-model.js";
import { ruleNamesHint } from "./id-picker-ui.js";
import {
  CHANNEL_CONTENT_FLAGS,
  CHANNEL_REPLY_DEFAULT,
  CUSTOM_RULE_ACTIONS,
  CUSTOM_RULE_KINDS,
  MEDIA_RULE_PRESET,
  ONBOARDING_TRAP_GUIDE,
  ONBOARDING_TRAP_RULE,
  RULE_ACTION_LABELS,
  RULE_TRIGGERS,
  automodLogSamples,
  buildCustomRuleSaveBody,
  canonicalEqual,
  canonicalRuleExemptions,
  conflictingChannelIds,
  isCustomRuleId,
  newCustomRuleDraft,
  newMediaRuleDraft,
  ruleOutcomeFor,
  ruleParamRows,
  ruleRunSteps,
  ruleStateText,
  ruleStepPhrase,
  ruleSummaryText,
  setSpamRuleMode,
  spamConfigured,
  spamRule,
  spamRuleBan,
} from "./rule-model.js";
import { templateEmbedPreview } from "./template-preview.js";
import { TEMPLATE_VARIABLE_GAPS } from "./template-variables.js";
import { LogEmbedPreview } from "./templates-and-logs-ui.js";
import {
  Field,
  FieldCheckbox,
  FieldSwitch,
  GoodToKnow,
  Label,
  ModalDialogShell,
  SentinelCard,
  field,
  helpTooltip,
  pageHeader,
} from "./ui-primitives.js";
import { canQuickSwitchRuleFor, quickRuleState } from "./workspace-model.js";

const h = React.createElement;

/**
 * @typedef {import("./api-types.d.ts").GuildConfigResponseWire} GuildConfigResponseWire
 * @typedef {import("./api-types.d.ts").MediaPresetChannelKind} MediaPresetChannelKind
 * @typedef {import("./api-types.d.ts").RuleConfigRowWire} RuleConfigRowWire
 * @typedef {import("./id-picker-ui.js").PendingIdFlushFn} PendingIdFlushFn
 * @typedef {import("./id-picker-ui.js").RememberUserFn} RememberUserFn
 * @typedef {import("./id-picker-ui.js").ServerNamesState} ServerNamesState
 * @typedef {import("./rule-model.js").DetailRow} DetailRow
 * @typedef {import("./rule-model.js").RuleConfig} RuleConfig
 * @typedef {import("./rule-model.js").RuleParams} RuleParams
 * @typedef {import("./rule-model.js").RuleRecord} RuleRecord
 * @typedef {import("./rule-model.js").RuleTriggerField} RuleTriggerField
 * @typedef {import("./rule-model.js").RuleTriggerSpec} RuleTriggerSpec
 */

/**
 * @typedef {{
 *   at?: number,
 *   action: string,
 *   duration_minutes?: number,
 *   delete_days?: number,
 *   purge_last_hour?: boolean,
 *   reason?: string,
 * }} MutableRuleActionStep
 */

/**
 * @typedef {{
 *   enabled: boolean,
 *   dry_run: boolean,
 *   skip_moderators?: boolean,
 *   name?: string,
 *   log_automod?: boolean,
 *   open_case?: boolean,
 *   params: RuleParams,
 *   actions: MutableRuleActionStep[],
 *   whitelist_roles: string[],
 *   whitelist_channels: string[],
 *   whitelist_users: string[],
 *   include_channels: string[],
 * }} MutableRuleDraft
 */

/**
 * @typedef {{
 *   rules: {
 *     query: string,
 *     modeFilter: "all" | "on" | "dry" | "off",
 *     selectedId: string | null,
 *   },
 * }} RulesWorkbenchViewState
 */

/**
 * @typedef {{
 *   component?: React.ElementType,
 *   type?: "button" | "submit" | "reset",
 *   variant?: string,
 *   color?: string,
 *   size?: string,
 *   className?: string,
 *   disabled?: boolean,
 *   "aria-label"?: string,
 *   "aria-pressed"?: "true" | "false",
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 *   children?: React.ReactNode,
 * }} RulesActionButtonProps
 */

/**
 * @typedef {{
 *   action: keyof typeof import("./icons.js").ACTION_ICONS,
 *   label: string,
 *   className?: string,
 *   onClick?: (event: React.MouseEvent<HTMLButtonElement>) => unknown,
 * }} RulesIconButtonProps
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
 *   required?: boolean,
 *   disabled?: boolean,
 *   defaultValue?: string | number,
 *   value?: string,
 *   placeholder?: string,
 *   "aria-label"?: string,
 *   "data-search"?: boolean,
 *   "data-no-draft"?: boolean,
 *   onChange?: (event: React.ChangeEvent<HTMLInputElement>) => void,
 *   onInput?: (event: React.FormEvent<HTMLInputElement>) => void,
 * }} RulesFieldInputProps
 */

/**
 * @typedef {{
 *   size?: string,
 *   defaultValue?: string,
 *   onChange?: (event: React.ChangeEvent<HTMLSelectElement>) => void,
 *   children?: React.ReactNode,
 * }} RulesFieldSelectProps
 */

/**
 * @typedef {{
 *   kind: "role" | "channel" | "user",
 *   label: string,
 *   hint?: string,
 *   ids: string[],
 *   names: ServerNamesState,
 *   rememberUser?: RememberUserFn,
 *   onChange?: () => void,
 *   pending?: Set<PendingIdFlushFn>,
 *   single?: boolean,
 *   channelKinds?: readonly MediaPresetChannelKind[] | null,
 *   conflicts?: readonly string[],
 *   conflictsWith?: string,
 * }} RulesIdPickerProps
 */

/**
 * @typedef {{
 *   ActionButton: React.ComponentType<RulesActionButtonProps>,
 *   FieldInput: React.ComponentType<RulesFieldInputProps>,
 *   FieldSelect: React.ComponentType<RulesFieldSelectProps>,
 *   IconButton: React.ComponentType<RulesIconButtonProps>,
 *   IdPicker: React.ComponentType<RulesIdPickerProps>,
 *   PickerChip: React.ComponentType<{ kind: "role" | "channel" | "user", id: string, names: ServerNamesState }>,
 *   api: (path: string, method?: string, body?: unknown) => Promise<unknown>,
 *   applyConfigPatch: (patch: unknown) => boolean,
 *   canEditSettings: () => boolean,
 *   canManageServer: () => boolean,
 *   closeOverlay: () => void,
 *   confirmAction: (message: string, options?: { title?: string, confirmLabel?: string, destructive?: boolean }) => Promise<boolean>,
 *   flushPendingIds: (pending: Set<PendingIdFlushFn>) => boolean,
 *   getConfig: () => Pick<GuildConfigResponseWire, "enrollment_id" | "rules"> & { readonly log_channels?: readonly { readonly event: string, readonly effective: string | null }[], readonly templates?: GuildConfigResponseWire["templates"] },
 *   getGuildId: () => string,
 *   getWorkbenchView: (guildId: string, enrollmentId: string | null) => RulesWorkbenchViewState,
 *   isBotOwner: () => boolean,
 *   isPreview: () => boolean,
 *   itemKey: (item: object) => number,
 *   loadConfig: () => Promise<boolean | undefined>,
 *   markDirty: () => void,
 *   openEditor: (editor: React.ReactElement) => void,
 *   patchWorkbenchView: (guildId: string, enrollmentId: string | null, section: "rules", patch: Partial<RulesWorkbenchViewState["rules"]>) => void,
 *   reloadAfter: <T>(work: () => Promise<T>, onSuccess?: (res: T) => void, capturedGuild?: string) => Promise<void>,
 *   renderTab: () => void,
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
 *   useServerNames: (userIds: readonly string[], readNames?: boolean) => [ServerNamesState, RememberUserFn],
 * }} RulesDeps
 */

/** @type {readonly (readonly ["off" | "dry" | "on", string])[]} */
const RULE_MODES = [
  ["off", "Off"],
  ["dry", "Dry"],
  ["on", "Live"],
];

/** @type {readonly (readonly ["all" | "on" | "dry" | "off", string])[]} */
const RULE_MODE_FILTERS = [
  ["all", "All"],
  ["on", "Live"],
  ["dry", "Dry"],
  ["off", "Off"],
];

/** @type {RuleTriggerSpec} */
const FALLBACK_TRIGGER = { phrase: () => "When this rule matches" };

/**
 * @param {string} ruleId
 * @returns {RuleTriggerSpec}
 */
function triggerForRule(ruleId) {
  return Object.hasOwn(RULE_TRIGGERS, ruleId)
    ? (RULE_TRIGGERS[/** @type {keyof typeof RULE_TRIGGERS} */ (ruleId)] ?? FALLBACK_TRIGGER)
    : FALLBACK_TRIGGER;
}

/**
 * @param {unknown} raw
 * @returns {MutableRuleDraft}
 */
function ensureRuleLists(raw) {
  const rule = /** @type {MutableRuleDraft} */ (raw);
  for (const key of /** @type {const} */ (["whitelist_roles", "whitelist_channels", "whitelist_users", "include_channels"])) {
    rule[key] = Array.isArray(rule[key]) ? rule[key].map(String) : [];
  }
  if (!rule.params || typeof rule.params !== "object") rule.params = {};
  if (!Array.isArray(rule.actions)) rule.actions = [];
  return rule;
}

/**
 * @param {MutableRuleDraft} rule
 * @param {ServerNamesState} names
 */
function customRulePhrase(rule, names) {
  const p = rule.params || {};
  if (p.kind === "word") {
    const words = Array.isArray(p.words) ? p.words : [];
    const count = words.length;
    return count ? `When a message contains ${count === 1 ? "the listed word" : `any of ${count} listed words`}` : "When a message contains a listed word (none yet)";
  }
  if (p.kind === "channel_content") {
    const parts = [
      p.links && "a link",
      p.attachments && "an attachment",
      p.gifs && !p.links && "a GIF link",
      p.stickers && "a sticker",
    ].filter(Boolean);
    return parts.length ? `When someone posts ${parts.join(" or ")}` : "Choose at least one content type";
  }
  if (p.kind === "everyone_attempt") return "When someone without permission tries to mention @everyone or @here";
  if (p.kind === "honeypot_role") {
    const role = names.roles.find((r) => r.id === String(p.role_id || ""));
    return p.role_id ? `When a member gets ${role ? `@${role.name}` : `role ${p.role_id}`}` : "When a member gets the chosen role (none yet)";
  }
  return p.pattern ? `When a message matches the pattern ${p.pattern}` : "When a message matches the pattern (none yet)";
}

// #621: every automod rule editor has the same layout: a live plain-language
// summary, then Trigger, Actions, Exceptions and Scope sections. Built-in rules
// end with the owner's Administrator section. Only Trigger differs between rules.

/** @param {{ text: string }} props */
export function RuleSummary({ text }) {
  return h("p", { className: "rule-summary", role: "status", "aria-live": "polite" }, text);
}

/**
 * @param {{
 *   title: string,
 *   status?: React.ReactNode,
 *   hint?: string | null,
 *   className?: string,
 *   children?: React.ReactNode,
 * }} props
 */
export function EditorSection({ title, status, hint, className = "", children }) {
  const heading = h("h4", { className: "editor-section-title" }, title);
  return h(
    Paper,
    { component: "section", withBorder: true, className: `editor-section ${className}`.trim(), "aria-label": title },
    status ? h("div", { className: "sf-bento-head" }, heading, status) : heading,
    hint ? h("p", { className: "field-help" }, hint) : null,
    children,
  );
}

// Settings that reach beyond this server, last on their page in a red box. Only
// the bot owner sees them; the API refuses the same changes from anyone else.
/** @param {{ owner: boolean, hint: string, children?: React.ReactNode }} props */
export function AdministratorSection({ owner, hint, children }) {
  return owner ? h(EditorSection, { title: "Administrator", hint, className: "admin-section" }, children) : null;
}

// A Changes view: each setting's baseline beside this server's value. With no baseline there is
// nothing to compare, so only the server's value shows.
/**
 * @template T
 * @param {{
 *   settings: readonly (readonly [string, boolean, (value: T) => React.ReactNode])[],
 *   base: T | null,
 *   current: T,
 *   overridden: boolean,
 *   baseLabel?: string,
 *   matches?: string,
 * }} props
 */
export function settingChanges({ settings, base, current, overridden, baseLabel = "Global default", matches = "Matches global" }) {
  return settings.map(([title, differs, view]) => {
    const changed = base != null && differs;
    const statusLabel = base == null ? "Server only" : changed ? "Override" : overridden ? matches : "Inherited";
    return h(
      EditorSection,
      {
        key: title,
        title,
        status: h(Badge, { component: "span", className: `badge ${changed ? "badge-info" : ""}` }, statusLabel),
        className: changed ? "sf-diff-changed" : "",
      },
      h(
        "div",
        { className: "sf-diff-sides" },
        base != null && h("div", null, h("span", { className: "muted" }, baseLabel), view(base)),
        h("div", null, h("span", { className: "muted" }, "This server"), view(current)),
      ),
    );
  });
}

// Enabled and Dry-run sit in the header as toggles; their labels stay the
// exact control names.
/**
 * @param {{
 *   enabled: boolean,
 *   dryRun: boolean,
 *   dryRunDisabled?: boolean,
 *   enabledDisabled?: boolean,
 *   disabled?: boolean,
 *   requireChannels?: boolean,
 *   hasChannels?: boolean,
 *   onEnabled: (on: boolean) => void,
 *   onDryRun: (on: boolean) => void,
 *   dryRunRef?: React.Ref<HTMLInputElement>,
 * }} props
 */
function RuleToggles({
  enabled,
  dryRun,
  dryRunDisabled,
  enabledDisabled,
  disabled,
  requireChannels,
  hasChannels,
  onEnabled,
  onDryRun,
  dryRunRef,
}) {
  return h(
    "div",
    { className: "rule-toggles" },
    h(FieldSwitch, {
      className: "toggle-label",
      label: "Enabled",
      ...(requireChannels ? { checked: enabled, disabled: !hasChannels } : { defaultChecked: enabled, disabled: disabled || enabledDisabled }),
      onChange: (/** @type {React.ChangeEvent<HTMLInputElement>} */ e) => onEnabled(e.target.checked),
    }),
    h(FieldSwitch, {
      ref: dryRunRef,
      className: "toggle-label",
      label: "Dry-run (log only)",
      defaultChecked: dryRun,
      disabled: disabled || dryRunDisabled,
      onChange: (/** @type {React.ChangeEvent<HTMLInputElement>} */ e) => onDryRun(e.target.checked),
    }),
  );
}

/**
 * Bind Automod rules tab, editors, and quick-switch helpers to workspace
 * runtime helpers.
 *
 * @param {RulesDeps} deps
 */
export function createRulesTab(deps) {
  const {
    ActionButton,
    FieldInput,
    FieldSelect,
    IconButton,
    IdPicker,
    PickerChip,
    api,
    applyConfigPatch,
    canEditSettings,
    canManageServer,
    closeOverlay,
    confirmAction,
    flushPendingIds,
    getConfig,
    getGuildId,
    getWorkbenchView,
    isBotOwner,
    isPreview,
    itemKey,
    loadConfig,
    markDirty,
    openEditor,
    patchWorkbenchView,
    reloadAfter,
    renderTab,
    runAfterLeave,
    scopeSelect,
    toast,
    trackDraft,
    useServerNames,
  } = deps;

  let quickRuleRequest = 0;

  /**
   * @param {RuleConfigRowWire} record
   * @param {"off" | "dry" | "on"} targetMode
   */
  function canQuickSwitchRule(record, targetMode) {
    return canQuickSwitchRuleFor(record, targetMode, {
      canEditSettings: canEditSettings(),
      isPreview: isPreview(),
      canManageServer: canManageServer(),
    });
  }

  /** @param {RuleConfigRowWire} record */
  function editRule(record) {
    if (record.rule_id === ONBOARDING_TRAP_RULE) {
      openEditor(h(OnboardingTrapEditor, { record }));
      return;
    }
    if (isCustomRuleId(record.rule_id)) {
      openEditor(h(CustomRuleEditor, { record, creating: false }));
      return;
    }
    openEditor(h(RuleEditor, { record }));
  }

  /**
   * @param {RuleConfigRowWire} record
   * @param {"off" | "dry" | "on"} targetMode
   */
  async function quickSetRuleMode(record, targetMode) {
    if (!canEditSettings() || isPreview()) return;
    if (quickRuleState(record) === targetMode) return;
    if (!canQuickSwitchRule(record, targetMode)) {
      editRule(record);
      return;
    }
    const reqGuildId = getGuildId();
    const reqEnrollmentId = getConfig()?.enrollment_id ?? null;
    const reqId = ++quickRuleRequest;
    const scope = reqGuildId === "0" ? "global" : "guild";
    const rule = ensureRuleLists(JSON.parse(JSON.stringify(record.effective)));
    if (!isCustomRuleId(record.rule_id) && spamRule(record.rule_id)) {
      if (targetMode === "off") {
        rule.enabled = false;
      } else {
        rule.enabled = true;
        /** @param {string} key */
        const fallback = (key) => (key === "window_secs" ? 10 : 2);
        setSpamRuleMode(
          rule,
          record.rule_id,
          targetMode === "on",
          (key) => Number(rule.params?.[key] ?? fallback(key)),
          spamRuleBan(rule),
        );
      }
    } else if (targetMode === "off") {
      rule.enabled = false;
    } else {
      rule.enabled = true;
      rule.dry_run = targetMode === "dry";
    }
    const payload = record.rule_id === ONBOARDING_TRAP_RULE
      ? { scope: "guild", data: rule, expected: record.effective }
      : { scope, data: rule, clear_guild_override: false };
    const saved = await api(`/api/guilds/${reqGuildId}/rules/${record.rule_id}`, "PUT", payload);
    if (reqId !== quickRuleRequest || getGuildId() !== reqGuildId || (getConfig()?.enrollment_id ?? null) !== reqEnrollmentId) return;
    if (!applyConfigPatch(saved) && !(await loadConfig())) return;
    if (reqId !== quickRuleRequest || getGuildId() !== reqGuildId || (getConfig()?.enrollment_id ?? null) !== reqEnrollmentId) return;
    /** @type {Record<"off" | "dry" | "on", string>} */
    const labels = { off: "disabled", dry: "dry-run", on: "enforcing" };
    toast(`${record.name}: ${labels[targetMode]}`, "success");
    renderTab();
  }

  /**
   * @param {{
   *   fields: readonly RuleTriggerField[],
   *   values: Record<string, string>,
   *   onValue: (key: string, value: string) => void,
   * }} props
   */
  function TriggerSentence({ fields, values, onValue }) {
    return h(
      "div",
      { className: "trigger-sentence" },
      ...fields.map((f) =>
        h(
          React.Fragment,
          { key: f.key },
          f.before ? h("span", null, f.before) : null,
          h(
            Field,
            { className: "trigger-field" },
            h(Label, { className: "sr-only" }, f.label),
            h(FieldInput, {
              type: "number",
              className: "input-num",
              min: f.min ?? (f.key === "window_secs" ? 1 : 0),
              max: f.max ?? (f.key === "window_secs" ? 600 : Number.MAX_SAFE_INTEGER),
              step: 1,
              required: true,
              defaultValue: values[f.key],
              onInput: (e) => onValue(f.key, e.currentTarget.value),
            }),
          ),
          f.after ? h("span", null, f.after) : null,
        ),
      ),
    );
  }

  // Save stops while a channel is in both lists. The notice names it as its chip does.
  /**
   * @param {MutableRuleDraft} rule
   * @param {ServerNamesState} names
   */
  function refuseChannelConflicts(rule, names) {
    const ids = conflictingChannelIds(rule);
    if (!ids.length) return false;
    const shown = ids.slice(0, 5).map((id) => {
      const channel = names.channels.find((c) => c.id === id);
      return channel ? `#${channel.name}` : `Channel ${id}`;
    });
    if (ids.length > shown.length) shown.push(`${ids.length - shown.length} more`);
    const [are, each] = ids.length > 1 ? ["are", "each"] : ["is", "it"];
    toast(
      `${joinPhrases(shown)} ${are} in both Skip channels (under Exceptions) and Only check these channels (under Scope). Remove ${each} from one list, then save.`,
      "error",
    );
    return true;
  }

  // Shared Exceptions section: who and where the rule never checks.
  /**
   * @param {{
   *   rule: MutableRuleDraft,
   *   names: ServerNamesState,
   *   rememberUser: RememberUserFn,
   *   onChange: () => void,
   *   pending: Set<PendingIdFlushFn>,
   * }} props
   */
  function RuleExceptions({ rule, names, rememberUser, onChange, pending }) {
    return h(
      EditorSection,
      { title: "Exceptions", hint: ruleNamesHint(names) || "The rule never acts on these." },
      h(FieldSwitch, {
        className: "toggle-label",
        label: "Skip moderators",
        defaultChecked: rule.skip_moderators,
        onChange: (/** @type {React.ChangeEvent<HTMLInputElement>} */ e) => {
          rule.skip_moderators = e.target.checked;
          onChange();
        },
      }),
      h(
        "div",
        { className: "editor-columns" },
        h(IdPicker, { kind: "role", label: "Skip roles", ids: rule.whitelist_roles, names, onChange, pending }),
        h(IdPicker, {
          kind: "channel",
          label: "Skip channels",
          ids: rule.whitelist_channels,
          names,
          onChange,
          pending,
          conflicts: conflictingChannelIds(rule),
          conflictsWith: "Only check these channels",
        }),
        h(IdPicker, { kind: "user", label: "Skip users", ids: rule.whitelist_users, names, rememberUser, onChange, pending }),
      ),
    );
  }

  // Shared Scope section: where the rule checks.
  /**
   * @param {{
   *   rule: MutableRuleDraft,
   *   names: ServerNamesState,
   *   onChange: () => void,
   *   pending: Set<PendingIdFlushFn>,
   *   hint?: string,
   *   channelKinds?: ServerNamesState["mediaPresetChannelKinds"],
   * }} props
   */
  function RuleScope({ rule, names, onChange, pending, hint = "Leave empty to check every channel.", channelKinds }) {
    return h(
      EditorSection,
      { title: "Scope", hint },
      h(IdPicker, {
        kind: "channel",
        label: "Only check these channels",
        ids: rule.include_channels,
        names,
        channelKinds,
        onChange,
        pending,
        conflicts: conflictingChannelIds(rule),
        conflictsWith: "Skip channels",
      }),
    );
  }

  /**
   * @param {{
   *   action: { purge_last_hour?: boolean, delete_days?: number },
   *   onChange?: () => void,
   * }} props
   */
  function BanOptions({ action, onChange }) {
    // An existing day count stays selectable until the editor closes.
    const [legacyDays] = useState(() => action.delete_days || 0);
    const selected = action.purge_last_hour ? "purge" : action.delete_days ? "legacy" : "ban";
    return h(
      "div",
      { className: "ban-options" },
      h(
        Field,
        { className: "ban-behavior" },
        h(Label, { className: "sr-only" }, "Ban behavior"),
        h(
          FieldSelect,
          {
            size: "sm",
            defaultValue: selected,
            onChange: (event) => {
              const mode = event.target.value;
              action.purge_last_hour = mode === "purge";
              action.delete_days = mode === "legacy" ? legacyDays : 0;
              onChange?.();
            },
          },
          h("option", { value: "ban" }, "Keep messages"),
          h("option", { value: "purge" }, "Delete last hour"),
          legacyDays > 0 && h("option", { value: "legacy" }, `Delete ${legacyDays} day(s)`),
        ),
      ),
      helpTooltip("About ban behavior", [
        "Keep messages: their earlier messages stay.",
        "Delete last hour: Discord removes their messages from the past hour, server-wide.",
        "Dry-run never bans or deletes.",
      ]),
    );
  }

  // One escalation step as a compact row: "Strike [1] [Ban] [Keep messages]".
  // Only the chosen action's own setting shows: minutes for a timeout, messages for a ban.
  /**
   * @param {{
   *   action: MutableRuleActionStep,
   *   index: number,
   *   remove: (() => void) | null,
   *   onChange?: () => void,
   *   strike?: boolean,
   *   clearBan?: boolean,
   *   choices?: readonly string[],
   * }} props
   */
  function RuleAction({
    action,
    index,
    remove,
    onChange,
    strike = true,
    clearBan = false,
    choices = ["log", "delete", "warn", "timeout", "kick", "ban"],
  }) {
    const [kind, setKind] = useState(action.action);
    return h(
      "div",
      { className: "escalation-step" },
      h(
        "div",
        { className: "escalation-row" },
        strike
          ? h(
              Field,
              { className: "trigger-field" },
              h(Label, { className: "escalation-label" }, "Strike", h("span", { className: "sr-only" }, " count")),
              h(FieldInput, {
                className: "input-num",
                type: "number",
                min: 1,
                defaultValue: action.at,
                onChange: (event) => {
                  action.at = Math.max(1, parseInt(event.target.value, 10) || 1);
                  onChange?.();
                },
              }),
            )
          : null,
        h(
          Field,
          { className: "trigger-field" },
          h(Label, { className: "sr-only" }, "Action"),
          h(
            FieldSelect,
            {
              size: "sm",
              defaultValue: kind,
              onChange: (event) => {
                const next = event.target.value;
                action.action = next;
                // Custom rules always defaulted a new timeout to an hour; escalation steps keep their value.
                if (clearBan && next === "timeout" && !action.duration_minutes) action.duration_minutes = 60;
                if (clearBan && next !== "ban") {
                  action.delete_days = 0;
                  action.purge_last_hour = false;
                }
                setKind(next);
                onChange?.();
              },
            },
            ...choices.map((value) =>
              h("option", { key: value, value }, !strike && value === "log" ? "Log to automod" : RULE_ACTION_LABELS[value]),
            ),
          ),
        ),
        kind === "timeout"
          ? h(
              Field,
              { className: "trigger-field" },
              h(Label, { className: "sr-only" }, "Timeout (minutes)"),
              h(FieldInput, {
                className: "input-num",
                type: "number",
                min: clearBan ? 1 : 0,
                defaultValue: action.duration_minutes ?? 0,
                onChange: (event) => {
                  action.duration_minutes = parseInt(event.target.value, 10) || 0;
                  onChange?.();
                },
              }),
              h("span", { "aria-hidden": "true" }, "min"),
            )
          : null,
        kind === "ban" ? h(BanOptions, { action, onChange }) : null,
        remove
          ? h(IconButton, { action: "remove", label: `Remove action ${index + 1}`, className: "escalation-remove", onClick: remove })
          : null,
      ),
      h(
        Field,
        { className: "escalation-reason" },
        h(Label, { className: "escalation-label" }, "Reason", h("span", { className: "sr-only" }, " template")),
        h(FieldInput, {
          size: "sm",
          type: "text",
          defaultValue: action.reason || "",
          placeholder: "Shown in logs (optional)",
          onChange: (event) => {
            action.reason = event.target.value;
          },
        }),
      ),
    );
  }

  /**
   * @param {{
   *   names: ServerNamesState,
   *   roleId: string,
   * }} props
   */
  function OnboardingTrapWarnings({ names, roleId }) {
    if (names.status === "loading") return null;
    const setup = names.onboardingTrap;
    /** @type {string[]} */
    const warnings = [];
    if (!setup || setup.bot_can_kick == null) warnings.push("Bot setup checks are unavailable. Check jModGuard’s role and permissions in Discord.");
    if (setup?.bot_can_kick === false) warnings.push("jModGuard lacks Kick Members.");
    if (setup?.roles_at_or_above_bot?.includes(roleId)) warnings.push("Move the trap role below jModGuard’s highest role.");
    if (setup?.roles_with_grants?.includes(roleId)) warnings.push("The trap role grants permissions or channel access. Remove those grants in Discord.");
    if (setup?.roles_with_member_grants?.includes(roleId)) warnings.push("A member with the trap role has an individual channel permission grant. Review their channel overrides in Discord.");
    if (setup && !names.roles.some((role) => role.id === roleId)) warnings.push("The selected trap role is missing from the bot’s server snapshot.");
    return warnings.length
      ? h("ul", { className: "field-help", role: "status" }, ...warnings.map((warning) => h("li", { key: warning }, warning)))
      : null;
  }

  /** @param {{ roleId: string }} props */
  function SavedOnboardingTrapWarnings({ roleId }) {
    const [names] = useServerNames([]);
    return h(OnboardingTrapWarnings, { names, roleId });
  }

  /**
   * @param {{
   *   record: RuleRecord,
   *   creating: boolean,
   * }} props
   */
  function CustomRuleEditor({ record: r, creating }) {
    const [rule] = useState(() => ensureRuleLists(JSON.parse(JSON.stringify(r.effective))));
    const [, bumpForm] = useState(0);
    const refresh = () => bumpForm((n) => n + 1);
    const [names, rememberUser] = useServerNames(rule.whitelist_users);
    const [honeypotRoles] = useState(() => (rule.params?.role_id ? [String(rule.params.role_id)] : []));
    const pending = useRef(/** @type {Set<PendingIdFlushFn>} */ (new Set())).current;
    const kind = rule.params?.kind || "pattern";
    const preset = rule.params?.preset === MEDIA_RULE_PRESET;
    const actions = rule.actions;
    const actionChoices = CUSTOM_RULE_ACTIONS.filter((action) => kind !== "honeypot_role" || action !== "channel_reply");
    const unusedActions = actionChoices.filter((choice) => !actions.some((action) => action.action === choice));
    const reply = rule.params.channel_reply || CHANNEL_REPLY_DEFAULT;
    /**
     * @param {"template" | "delete_after_seconds"} key
     * @param {string | number} value
     */
    const setReply = (key, value) => {
      rule.params.channel_reply = /** @type {{ template: string, delete_after_seconds: number }} */ ({
        ...reply,
        [key]: value,
      });
      refresh();
    };
    const summary = ruleSummaryText(
      customRulePhrase(rule, names),
      actions.map((action) => (action.action === "log" ? "Log to automod" : ruleStepPhrase(action))).join(", then "),
      rule.enabled,
      rule.dry_run,
    );
    return h(
      ModalDialogShell,
      {
        className: "rule-editor",
        onInput: trackDraft,
        eyebrow: "AUTOMOD RULE",
        title: creating ? (preset ? r.name : "Add custom rule") : `Edit custom rule: ${r.name || r.rule_id}`,
        headerActions: h(RuleToggles, {
          enabled: rule.enabled,
          requireChannels: preset,
          hasChannels: rule.include_channels.length > 0,
          dryRun: rule.dry_run,
          dryRunDisabled: creating,
          onEnabled: (on) => {
            rule.enabled = on;
            refresh();
          },
          onDryRun: (on) => {
            rule.dry_run = on;
            refresh();
          },
        }),
        footer: h(
          React.Fragment,
          null,
          h(
            ActionButton,
            {
              variant: "filled",
              onClick: async () => {
                if (!flushPendingIds(pending) || refuseChannelConflicts(rule, names)) return;
                const data = buildCustomRuleSaveBody(rule, creating);
                const saved = await api(`/api/guilds/${getGuildId()}/rules/${r.rule_id}`, "PUT", { scope: "guild", data });
                if (!applyConfigPatch(saved) && !(await loadConfig())) return;
                const persisted = getConfig().rules.find((record) => record.rule_id === r.rule_id)?.effective;
                const removed = preset && persisted
                  ? (data.include_channels?.length ?? 0) - (persisted.include_channels?.length ?? 0)
                  : 0;
                if (removed > 0 && persisted) {
                  const channels = removed === 1 ? "1 unavailable channel" : `${removed} unavailable channels`;
                  const disabled = data.enabled && !persisted.enabled ? " The rule is now off." : "";
                  toast(`Rule saved. Removed ${channels}.${disabled}`);
                } else {
                  toast("Rule saved", "success");
                }
                closeOverlay();
                renderTab();
              },
            },
            "Save",
          ),
          !creating
            ? h(
                ActionButton,
                {
                  variant: "filled",
                  color: "red",
                  onClick: async () => {
                    await reloadAfter(() => api(`/api/guilds/${getGuildId()}/rules/${r.rule_id}`, "DELETE", { scope: "guild" }), () => {
                      toast("Rule deleted", "success");
                      closeOverlay();
                    });
                  },
                },
                "Delete",
              )
            : null,
          h(ActionButton, { variant: "outline", onClick: () => runAfterLeave(closeOverlay) }, "Cancel"),
        ),
      },
      h(RuleSummary, { text: summary }),
      h(
        EditorSection,
        { title: "Trigger", hint: creating ? "New rules start in dry-run so you can check them first." : null },
        h(
          "div",
          { className: "editor-columns" },
          field("Name", h(FieldInput, { type: "text", defaultValue: rule.name, size: "sm", onInput: (e) => { rule.name = e.currentTarget.value; } })),
          !preset
            ? field(
                "Type",
                h(
                  FieldSelect,
                  {
                    size: "sm",
                    defaultValue: kind,
                    onChange: (e) => {
                      const next = e.target.value;
                      const prev = rule.params || {};
                      rule.params = { kind: next };
                      if (prev.channel_reply) rule.params.channel_reply = prev.channel_reply;
                      if (next === "pattern") rule.params.pattern = prev.pattern || "";
                      if (next === "word") rule.params.words = Array.isArray(prev.words) ? prev.words : [];
                      if (next === "channel_content") {
                        rule.params.links = prev.links !== false;
                        rule.params.attachments = prev.attachments === true;
                      }
                      if (next === "honeypot_role") {
                        rule.params.role_id = prev.role_id || honeypotRoles[0] || "";
                        rule.actions = actions.filter((action) => action.action !== "channel_reply");
                        if (!rule.actions.length || (rule.actions.length === 1 && rule.actions[0]?.action === "delete")) {
                          rule.actions = [{ at: 1, action: "kick", reason: rule.actions[0]?.reason || "" }];
                        }
                      }
                      markDirty();
                      refresh();
                    },
                  },
                  ...CUSTOM_RULE_KINDS.map(([value, label]) => h("option", { key: value, value }, label)),
                ),
              )
            : null,
        ),
        kind === "pattern"
          ? field(
              "Pattern",
              h(FieldInput, {
                type: "text",
                size: "sm",
                className: "mono",
                defaultValue: rule.params.pattern || "",
                onInput: (e) => {
                  rule.params.pattern = e.currentTarget.value;
                  refresh();
                },
              }),
              h("p", { className: "field-help" }, "A regular expression. Also checked with disguises removed."),
            )
          : null,
        kind === "word"
          ? field(
              "Words",
              h(FieldInput, {
                type: "text",
                size: "sm",
                defaultValue: (Array.isArray(rule.params.words) ? rule.params.words : []).join(","),
                onInput: (e) => {
                  rule.params.words = e.currentTarget.value.split(",").map((w) => w.trim()).filter(Boolean);
                  refresh();
                },
              }),
              h("p", { className: "field-help" }, "Separate words with commas."),
            )
          : null,
        kind === "channel_content"
          ? h(
              React.Fragment,
              null,
              h(
                "div",
                { className: "row checkbox-group" },
                ...CHANNEL_CONTENT_FLAGS.map(([flagKey, label]) =>
                  h(FieldCheckbox, {
                    key: flagKey,
                    className: "checkbox-label",
                    label,
                    checked: rule.params[flagKey] === true,
                    onChange: (/** @type {React.ChangeEvent<HTMLInputElement>} */ e) => {
                      rule.params[flagKey] = e.target.checked;
                      refresh();
                    },
                  }),
                ),
              ),
              h("p", { className: "field-help" }, "Links includes GIF picker links. To block just GIF picker links, turn Links off."),
              field(
                "Allowed domains",
                h(FieldInput, {
                  type: "text",
                  size: "sm",
                  defaultValue: (Array.isArray(rule.params.allowed_domains) ? rule.params.allowed_domains : []).join(", "),
                  onInput: (e) => {
                    rule.params.allowed_domains = e.currentTarget.value.split(",").map((domain) => domain.trim()).filter(Boolean);
                  },
                }),
                h("p", { className: "field-help" }, "Separate exact domains with commas. Each subdomain needs its own entry."),
              ),
            )
          : null,
        kind === "everyone_attempt"
          ? h("p", { className: "field-help" }, "Members allowed to mention everyone are never caught.")
          : null,
        kind === "honeypot_role"
          ? h(IdPicker, {
              kind: "role",
              label: "Honeypot role",
              hint: "Members who take this role get the action below.",
              ids: honeypotRoles,
              names,
              pending,
              single: true,
              onChange: () => {
                rule.params.role_id = honeypotRoles[0] || "";
                refresh();
              },
            })
          : null,
      ),
      h(
        EditorSection,
        { title: "Actions", hint: "Run in the order shown when this rule wins a match." },
        ...actions.map((action, index) =>
          h(
            React.Fragment,
            { key: itemKey(action) },
            h(RuleAction, {
              action,
              index,
              strike: false,
              clearBan: true,
              choices: actionChoices.filter((choice) => choice === action.action || unusedActions.includes(choice)),
              remove: actions.length > 1
                ? () => {
                    actions.splice(index, 1);
                    markDirty();
                    refresh();
                  }
                : null,
              onChange: refresh,
            }),
            actions.length > 1
              ? h(
                  "div",
                  { className: "row" },
                  ...[-1, 1].map((offset) => {
                    const next = index + offset;
                    const direction = offset < 0 ? "up" : "down";
                    return h(
                      ActionButton,
                      {
                        key: direction,
                        size: "sm",
                        disabled: next < 0 || next >= actions.length,
                        "aria-label": `Move action ${index + 1} ${direction}`,
                        onClick: () => {
                          const currentItem = actions[index];
                          const targetItem = actions[next];
                          if (!currentItem || !targetItem) return;
                          actions[index] = targetItem;
                          actions[next] = currentItem;
                          markDirty();
                          refresh();
                        },
                      },
                      `Move ${direction}`,
                    );
                  }),
                )
              : null,
            action.action === "channel_reply"
              ? h(
                  React.Fragment,
                  null,
                  field(
                    "Reply text",
                    h(FieldInput, {
                      type: "text",
                      size: "sm",
                      maxLength: 2000,
                      defaultValue: reply.template,
                      onInput: (e) => setReply("template", e.currentTarget.value),
                    }),
                    h("p", { className: "field-help" }, "Use {user} and {channel} for mentions. You can paste Discord custom emoji markup."),
                  ),
                  field(
                    "Delete reply after (seconds)",
                    h(FieldInput, {
                      type: "number",
                      size: "sm",
                      min: 0,
                      max: 300,
                      defaultValue: reply.delete_after_seconds ?? 10,
                      onInput: (e) => setReply("delete_after_seconds", e.currentTarget.value === "" ? 10 : e.currentTarget.valueAsNumber),
                    }),
                    h("p", { className: "field-help" }, "Use 0 to keep replies. Each member can receive one reply per channel every 30 seconds."),
                  ),
                )
              : null,
          ),
        ),
        unusedActions.length
          ? h(
              ActionButton,
              {
                variant: "outline",
                size: "sm",
                onClick: () => {
                  const nextKind = unusedActions[0];
                  if (!nextKind) return;
                  actions.push({ at: 1, action: nextKind, ...(nextKind === "timeout" ? { duration_minutes: 60 } : {}) });
                  markDirty();
                  refresh();
                },
              },
              "Add action",
            )
          : null,
        h(
          "div",
          { className: "row" },
          !actions.some((action) => action.action === "log")
            ? h(FieldCheckbox, {
                className: "checkbox-label",
                label: "Post to automod log",
                defaultChecked: rule.log_automod,
                onChange: (/** @type {React.ChangeEvent<HTMLInputElement>} */ e) => {
                  rule.log_automod = e.target.checked;
                },
              })
            : null,
          h(FieldCheckbox, {
            className: "checkbox-label",
            label: "Open a case",
            defaultChecked: rule.open_case,
            onChange: (/** @type {React.ChangeEvent<HTMLInputElement>} */ e) => {
              rule.open_case = e.target.checked;
            },
          }),
        ),
        kind === "honeypot_role"
          ? h("p", { className: "field-help" }, "For a hidden case, turn on Open a case and turn off Post to automod log.")
          : null,
      ),
      h(RuleExceptions, { rule, names, rememberUser, onChange: refresh, pending }),
      h(RuleScope, {
        rule,
        names,
        pending,
        hint: preset
          ? "Pick a channel with direct text chat. Choices appear after the bot shares the channel list."
          : "Custom rules apply to this server only. Leave empty to check every channel.",
        channelKinds: preset ? names.mediaPresetChannelKinds : undefined,
        onChange: () => {
          if (preset && !rule.include_channels.length) rule.enabled = false;
          refresh();
        },
      }),
    );
  }

  /** @param {{ record: RuleConfigRowWire }} props */
  function OnboardingTrapEditor({ record }) {
    const [expected] = useState(() => record.effective);
    const [rule] = useState(() => /** @type {MutableRuleDraft} */ (JSON.parse(JSON.stringify(record.effective))));
    const [roleIds] = useState(() => (rule.params?.role_id ? [String(rule.params.role_id)] : []));
    const [removalRoleIds] = useState(() =>
      Array.isArray(rule.params?.remove_role_ids)
        ? rule.params.remove_role_ids.filter((/** @type {unknown} */ id) => typeof id === "string")
        : [],
    );
    const [windowMinutes, setWindowMinutes] = useState(() => String(rule.params?.join_window_minutes ?? 30));
    const [cleanupMinutes, setCleanupMinutes] = useState(() => String(rule.params?.cleanup_window_minutes ?? 0));
    const [names] = useServerNames([]);
    const [, setRevision] = useState(0);
    const refresh = () => setRevision((value) => value + 1);
    const pending = useRef(/** @type {Set<PendingIdFlushFn>} */ (new Set())).current;
    const guildId = getGuildId();
    const hasRole = roleIds.length > 0 && roleIds[0] !== guildId;
    const canManageRemoval = canManageServer();
    const managedRemoval = !canManageRemoval && Array.isArray(rule.params?.remove_role_ids)
      && rule.params.remove_role_ids.length > 0;
    const liveRemoval = managedRemoval && rule.enabled && !rule.dry_run;
    const expectedParams = /** @type {RuleParams | undefined} */ (expected.params);
    const matchesSavedLiveRemoval = expected.enabled && !expected.dry_run
      && roleIds[0] === String(expectedParams?.role_id ?? "")
      && /^\d+$/.test(windowMinutes)
      && Number(windowMinutes) === (expectedParams?.join_window_minutes ?? 30);
    const lockLiveRemoval = managedRemoval && !matchesSavedLiveRemoval;
    const kickAction = rule.actions[0] ?? (rule.actions[0] = { at: 1, action: "kick", reason: "" });
    return h(
      ModalDialogShell,
      {
        className: "rule-editor",
        onInput: trackDraft,
        eyebrow: "AUTOMOD RULE",
        title: record.name,
        headerActions: h(RuleToggles, {
          key: String(hasRole),
          enabled: rule.enabled && hasRole,
          dryRun: rule.dry_run,
          disabled: !hasRole,
          enabledDisabled: lockLiveRemoval && !rule.enabled && !rule.dry_run,
          dryRunDisabled: lockLiveRemoval && rule.enabled && rule.dry_run,
          onEnabled: (on) => {
            rule.enabled = on;
            refresh();
          },
          onDryRun: (on) => {
            rule.dry_run = on;
            refresh();
          },
        }),
        footer: h(
          React.Fragment,
          null,
          h(
            ActionButton,
            {
              variant: "filled",
              onClick: async () => {
                if (!flushPendingIds(pending)) return;
                const currentGuildId = getGuildId();
                const roleId = roleIds[0] || null;
                if (roleId === currentGuildId) throw new Error("Choose a role other than @everyone");
                if (canManageRemoval && (removalRoleIds.length > 5 || removalRoleIds.some((id) => id === currentGuildId || id === roleId))) {
                  throw new Error("Choose up to five roles other than @everyone and the trap role to remove");
                }
                if (!/^\d+$/.test(windowMinutes) || Number(windowMinutes) > 1440) throw new Error("Enter a join window from 0 to 1440 minutes");
                if (!/^\d+$/.test(cleanupMinutes) || Number(cleanupMinutes) > 60) throw new Error("Enter a cleanup window from 0 to 60 minutes");
                const data = {
                  ...rule,
                  enabled: rule.enabled && roleId !== null,
                  params: {
                    ...rule.params,
                    role_id: roleId,
                    join_window_minutes: Number(windowMinutes),
                    cleanup_window_minutes: Number(cleanupMinutes),
                    ...(canManageRemoval ? { remove_role_ids: [...removalRoleIds] } : {}),
                  },
                };
                await reloadAfter(() => api(`/api/guilds/${currentGuildId}/rules/${record.rule_id}`, "PUT", { scope: "guild", data, expected }), () => {
                  toast("Rule saved", "success");
                  closeOverlay();
                });
              },
            },
            "Save",
          ),
          h(ActionButton, { variant: "outline", onClick: () => runAfterLeave(closeOverlay) }, "Cancel"),
        ),
      },
      h(
        EditorSection,
        { title: "Trigger" },
        liveRemoval
          ? h("p", {}, `Trap role: ${roleShown(roleIds[0] ?? "", names)}`)
          : h(IdPicker, {
              kind: "role",
              label: "Trap role",
              hint: "Pick the role granted by the optional Discord Onboarding answer.",
              ids: roleIds,
              names: { ...names, roles: names.roles.filter((role) => role.id !== guildId && !role.managed) },
              pending,
              single: true,
              onChange: () => {
                if (!roleIds.length || roleIds[0] === getGuildId()) rule.enabled = false;
                refresh();
              },
            }),
        rule.enabled && hasRole ? h(OnboardingTrapWarnings, { names, roleId: roleIds[0] ?? "" }) : null,
        h(
          Field,
          {},
          h(Label, {}, "Join window (minutes)"),
          h(FieldInput, {
            type: "number",
            min: 0,
            max: 1440,
            step: 1,
            required: true,
            disabled: liveRemoval,
            value: windowMinutes,
            onChange: (event) => setWindowMinutes(event.target.value),
          }),
        ),
        h("p", { className: "field-help" }, "Use 0 to check role additions at any time. Moderators, administrators and the server owner are always skipped."),
      ),
      h(
        EditorSection,
        { title: "Actions" },
        h("p", {}, "The trap opens a private kick case and posts to the Member kick and Automod logs."),
        canManageRemoval
          ? h(IdPicker, {
              kind: "role",
              label: "Roles to remove before kicking",
              hint: "Optional. Pick up to five roles below jModGuard’s highest role. Requires Manage Roles. A failed removal can still be followed by a kick.",
              ids: removalRoleIds,
              names: { ...names, roles: names.roles.filter((role) => !role.managed && role.id !== roleIds[0]) },
              pending,
            })
          : h("p", { className: "field-help" }, "You need Manage Server to change or activate role removal."),
        h(
          Field,
          {},
          h(Label, {}, "Kick reason"),
          h(FieldInput, {
            value: kickAction.reason ?? "",
            onChange: (event) => {
              kickAction.reason = event.target.value;
              refresh();
            },
          }),
        ),
        h(
          Field,
          {},
          h(Label, {}, "Recent-message cleanup (minutes)"),
          h(FieldInput, {
            type: "number",
            min: 0,
            max: 60,
            step: 1,
            required: true,
            value: cleanupMinutes,
            onChange: (event) => setCleanupMinutes(event.target.value),
          }),
        ),
        h("p", { className: "field-help" }, "After a successful kick, delete tracked messages the member sent since joining within this window. Use 0 to leave their messages in place."),
      ),
      h("p", {}, h("a", { href: ONBOARDING_TRAP_GUIDE, className: "link" }, "Onboarding bot trap setup guide")),
    );
  }

  /** @param {{ record: RuleConfigRowWire }} props */
  function RuleEditor({ record: r }) {
    const [rule] = useState(() => ensureRuleLists(JSON.parse(JSON.stringify(r.effective))));
    const [, setRevision] = useState(0);
    const refresh = () => setRevision((value) => value + 1);
    const spam = spamRule(r.rule_id);
    const knownSpam = r.rule_id === "known_spam";
    const trigger = triggerForRule(r.rule_id);
    const fields = trigger.fields || [];
    /**
     * @param {unknown} value
     * @returns {string[]}
     */
    const inviteCodes = (value) => (Array.isArray(value) ? value.filter((code) => typeof code === "string") : []);
    // Draft trigger values stay strings until Save validates them.
    const [values] = useState(() => {
      /** @type {Record<string, string>} */
      const draft = {};
      for (const f of fields) draft[f.key] = String(rule.params?.[f.key] ?? f.fallback);
      // Legacy allowlist_guilds was never read by the bot. Do not reinterpret
      // those guild IDs as invite codes on edit.
      if (r.rule_id === "invite") draft.allowlist_codes = inviteCodes(rule.params?.allowlist_codes).join(", ");
      return draft;
    });
    const [initialValues] = useState(() => ({ ...values }));
    const velocityLimitEdited = useRef(false);
    const [spamBan] = useState(() => ({ ...spamRuleBan(rule) }));
    // Inactive legacy image rows should convert to the safe dry-run mode by default.
    const [dryRun, setDryRun] = useState(() => (spam ? !spamConfigured(r.rule_id, rule) || rule.dry_run : rule.dry_run));
    const dryRunRef = useRef(/** @type {HTMLInputElement | null} */ (null));
    const [names, rememberUser] = useServerNames(rule.whitelist_users);
    const pending = useRef(/** @type {Set<PendingIdFlushFn>} */ (new Set())).current;
    const scopeSelRef = useRef(/** @type {HTMLSelectElement | null} */ (null));
    /**
     * @param {string} key
     * @param {string} value
     */
    const setValue = (key, value) => {
      if (key === "max_messages") velocityLimitEdited.current = true;
      values[key] = value;
      refresh();
    };
    /** @type {Record<string, string>} */
    const shown = { ...values };
    for (const { key } of fields) shown[key] = String(values[key] ?? "").trim() || "…";
    const outcome = ruleOutcomeFor(r.rule_id, rule, spamBan);
    const summary = ruleSummaryText(trigger.phrase(shown), outcome, rule.enabled, dryRun);

    const actions = knownSpam
      ? h(
          EditorSection,
          { title: "Actions" },
          h("p", { className: "field-help" }, "Ban and purge the previous hour (3600 seconds) on the first match. No strikes."),
        )
      : spam
        ? h(
            EditorSection,
            { title: "Actions", hint: "Deletes the matched messages, then bans. Dry-run logs instead." },
            h("div", { className: "escalation-row" }, h("span", null, "Ban"), h(BanOptions, { action: spamBan, onChange: refresh })),
          )
        : h(
            EditorSection,
            { title: "Actions", hint: "Each match is a strike. The highest step reached runs." },
            ...rule.actions.map((action, i) =>
              h(RuleAction, {
                key: itemKey(action),
                action,
                index: i,
                onChange: refresh,
                remove: () => {
                  rule.actions.splice(i, 1);
                  markDirty();
                  refresh();
                },
              }),
            ),
            h(
              ActionButton,
              {
                size: "sm",
                onClick: () => {
                  rule.actions.push({
                    at: rule.actions.length + 1,
                    action: "warn",
                    duration_minutes: 0,
                    delete_days: 0,
                    reason: "",
                  });
                  markDirty();
                  refresh();
                },
              },
              "+ add step",
            ),
          );

    return h(
      ModalDialogShell,
      {
        className: "rule-editor",
        onInput: trackDraft,
        eyebrow: "AUTOMOD RULE",
        title: `Edit rule: ${r.name}`,
        headerActions: h(RuleToggles, {
          enabled: rule.enabled,
          dryRun,
          dryRunRef,
          onEnabled: (on) => {
            rule.enabled = on;
            refresh();
          },
          onDryRun: (on) => {
            rule.dry_run = on;
            setDryRun(on);
          },
        }),
        footer: h(
          React.Fragment,
          null,
          h(
            ActionButton,
            {
              variant: "filled",
              onClick: async () => {
                let replaceVelocityLimit = false;
                try {
                  if (spam) {
                    // The header toggle is the source of truth, including scripted checks.
                    const punish = !(dryRunRef.current?.checked ?? dryRun);
                    setSpamRuleMode(rule, r.rule_id, punish, (key) => Number(values[key]), spamBan);
                    if (!spamConfigured(r.rule_id, rule))
                      throw new Error(
                        "Channels must be 2–10 and window 1–600 seconds, all whole numbers. Images 1–10. Text length 1–2000.",
                      );
                  } else if (r.rule_id !== "badword" && !knownSpam) {
                    /** @type {RuleParams} */
                    const params = {};
                    // `rule` is the draft; compare limits with what the target scope stores.
                    const persisted = /** @type {Record<string, unknown>} */ (
                      (scopeSelRef.current?.value === "global" && getGuildId() !== "0" ? r.global : r.effective)
                        ?.params ?? {}
                    );
                    const shownParams = /** @type {Record<string, unknown>} */ (r.effective?.params ?? {});
                    for (const { key, label, max } of fields) {
                      const raw = String(values[key] ?? "");
                      const value = Number(raw);
                      const validInteger = raw.trim() !== "" && Number.isSafeInteger(value) && value >= 0;
                      if (max !== undefined) {
                        // Keep an untouched limit or a restored legacy value outside the
                        // accepted range. A valid input edit can replace a legacy value
                        // even when both are displayed as the same number.
                        if (raw === initialValues[key] && (!velocityLimitEdited.current || !validInteger || value > max)) {
                          if (Object.hasOwn(shownParams, key)) params[key] = shownParams[key];
                          continue;
                        }
                        replaceVelocityLimit = true;
                      }
                      const unchanged = max === undefined && value === persisted[key];
                      if (raw.trim() === "" || Number.isNaN(value) || (!unchanged && !validInteger))
                        throw new Error(`${label} must be a non-negative whole number.`);
                      if (key === "window_secs" && (value < 1 || value > 600))
                        throw new Error("Window must be 1–600 seconds.");
                      if (max !== undefined && value > max)
                        throw new Error(`${label} must be 0–${max}.`);
                      params[key] = value;
                    }
                    if (r.rule_id === "invite") {
                      params.allowlist_codes = String(values.allowlist_codes || "")
                        .split(",")
                        .map((code) => code.trim())
                        .filter(Boolean);
                    }
                    rule.params = params;
                  }
                } catch (e) {
                  const message = apiErrorMessage(e) || String(e);
                  toast("Invalid detection settings: " + message, "error");
                  return;
                }
                if (!flushPendingIds(pending) || refuseChannelConflicts(rule, names)) return;
                // Without the owner's picker, a save is for this server.
                const scope = scopeSelRef.current?.value ?? "guild";
                const guildId = getGuildId();
                const saved = await api(`/api/guilds/${guildId}/rules/${r.rule_id}`, "PUT", {
                  scope,
                  data: rule,
                  clear_guild_override: scope === "global" && guildId !== "0",
                  ...(replaceVelocityLimit ? { replace_velocity_limit: true } : {}),
                });
                const savedLocally = applyConfigPatch(saved);
                if (!savedLocally && !(await loadConfig())) return;
                toast("Rule saved", "success");
                closeOverlay();
                renderTab();
              },
            },
            "Save",
          ),
          h(
            ActionButton,
            {
              variant: "filled",
              color: "red",
              onClick: async () => {
                await reloadAfter(
                  () => api(`/api/guilds/${getGuildId()}/rules/${r.rule_id}`, "DELETE", { scope: "guild" }),
                  () => {
                    toast("Rule reset", "success");
                    closeOverlay();
                  },
                );
              },
            },
            "Reset to global",
          ),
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
      h(RuleSummary, { text: summary }),
      h(
        EditorSection,
        { title: "Trigger", hint: trigger.hint },
        trigger.text ? h("p", null, trigger.text) : null,
        fields.length ? h(TriggerSentence, { fields, values, onValue: setValue }) : null,
        r.rule_id === "invite"
          ? field(
              "Allowed invite codes (comma-separated)",
              h(FieldInput, {
                type: "text",
                defaultValue: values.allowlist_codes,
                placeholder: "code-one, code-two",
                size: "sm",
                onInput: (e) => setValue("allowlist_codes", e.currentTarget.value),
              }),
              h("p", { className: "field-help" }, "Invites with these codes are allowed."),
            )
          : null,
      ),
      actions,
      h(RuleExceptions, { rule, names, rememberUser, onChange: refresh, pending }),
      h(RuleScope, { rule, names, onChange: refresh, pending }),
      h(
        AdministratorSection,
        {
          owner: isBotOwner(),
          hint: `A global save changes this rule on every server that has no setting of its own for it.${
            getGuildId() === "0" ? "" : " It also removes this server's own setting, so this server follows the global rule."
          }`,
        },
        field("Applies to", scopeSelect(scopeSelRef)),
      ),
    );
  }

  // A rule's steps, one row each. A step other than a ban can store ban options too: a spam rule keeps
  // its choice on the log step in dry-run. `banOptions` names those as well, for the comparison.
  /** @param {{ actions: RuleConfig["actions"], banOptions?: boolean }} props */
  function RuleSteps({ actions = [], banOptions = false }) {
    if (!actions.length) return h("p", { className: "muted" }, "No escalation actions configured.");
    return h(
      "ul",
      { className: "sf-wb-steps" },
      ...actions.map((step, idx) => {
        const ban = step.action === "ban";
        const option = ban ? "" : "if banning: ";
        return h(
          "li",
          { key: idx, className: "sf-wb-step" },
          h(
            "span",
            null,
            h("strong", null, `Strike ${step.at ?? idx + 1}`),
            ` — ${step.action}`,
            step.duration_minutes ? ` (${step.duration_minutes}m)` : "",
            (ban || banOptions) && step.purge_last_hour ? ` (${option}purge 1h)` : "",
            (ban || banOptions) && step.delete_days ? ` (${option}delete ${step.delete_days}d)` : "",
            step.reason ? `: ${step.reason}` : "",
          ),
          h(Badge, { component: "span", className: `badge ${ban ? "badge-error" : step.action === "timeout" || step.action === "warn" ? "badge-warning" : ""}` }, step.action),
        );
      }),
    );
  }

  // A setting's value: the names behind its role or channel IDs, or its text.
  /** @param {{ row: DetailRow, names: ServerNamesState }} props */
  function DetailValue({ row: { kind = "role", ids, text, empty, mono }, names }) {
    return ids?.length
      ? h("ul", { className: "picker-chips" }, ids.map((id) => h(PickerChip, { key: id, kind, id, names })))
      : h("span", { className: mono ? "mono" : "" }, text || empty);
  }

  /** @param {{ rows: readonly DetailRow[], names: ServerNamesState }} props */
  function DetailRows({ rows, names }) {
    return h(
      "ul",
      { className: "sf-wb-steps" },
      ...rows.map((row, idx) => h("li", { key: idx, className: "sf-wb-step" }, h("strong", null, row.label), h(DetailValue, { row, names }))),
    );
  }

  /** @param {{ params: RuleParams | undefined, names: ServerNamesState }} props */
  function RuleParameters({ params, names }) {
    const rows = ruleParamRows(params);
    if (!rows.length) return h("p", { className: "muted" }, "No parameters.");
    return h(DetailRows, { rows: rows.map(({ key, label, text, roleIds }) => ({ label, text, ids: roleIds, mono: key === "pattern" })), names });
  }

  // Switches an inspector between its summary and what this server changed.
  /** @param {{ label: string, summary: string, pane: string, setPane: (pane: string) => void }} props */
  function InspectorViews({ label, summary, pane, setPane }) {
    return h(
      "div",
      { className: "sf-tri", role: "group", "aria-label": label },
      ...[["preview", summary, "sf-tri-on"], ["diff", "Changes", "sf-tri-dry"]].map(([value = "", text, active]) =>
        h(
          ActionButton,
          {
            component: UnstyledButton,
            key: value,
            type: "button",
            className: pane === value ? active : "",
            "aria-pressed": pane === value ? "true" : "false",
            onClick: () => setPane(value),
          },
          text,
        ),
      ),
    );
  }

  // Who and where a rule skips, one row per kind in use, under the rule editor's labels.
  /** @param {{ rule: RuleConfig, names: ServerNamesState }} props */
  function RuleExemptions({ rule, names }) {
    const exempt = canonicalRuleExemptions(rule);
    /** @type {readonly (readonly ["role" | "channel" | "user", string, readonly string[]])[]} */
    const lists = [
      ["role", "Skip roles", exempt.whitelist_roles],
      ["channel", "Skip channels", exempt.whitelist_channels],
      ["user", "Skip users", exempt.whitelist_users],
      ["channel", "Only check these channels", exempt.include_channels],
    ];
    const used = lists.filter(([, , ids]) => ids.length > 0);
    if (!exempt.skip_moderators && !used.length) return h("p", { className: "muted" }, "No exemptions configured.");
    return h(
      "ul",
      { className: "sf-wb-steps" },
      exempt.skip_moderators && h(
        "li",
        { className: "sf-wb-step" },
        h("strong", null, "Skip moderators"),
        h(Badge, { component: "span", className: "badge" }, "on"),
      ),
      ...used.map(([kind, label, ids]) =>
        h(
          "li",
          { key: label, className: "sf-wb-step" },
          h("strong", null, label),
          h("ul", { className: "picker-chips" }, ids.map((id) => h(PickerChip, { key: id, kind, id, names }))),
        ),
      ),
    );
  }

  // The parts the workbench inspector and the list pages' rule card share: the rule's name, source
  // and Off/Dry/Live control, then its steps and who it skips.
  /** @param {{ record: RuleConfigRowWire, titleId: string }} props */
  function RuleHead({ record, titleId }) {
    const mode = quickRuleState(record);
    return h(
      "div",
      { className: "sf-bento-head" },
      h(
        "div",
        { className: "rule-heading" },
        h("h3", { id: titleId }, record.name),
        h(
          "div",
          { className: "tag-group" },
          record.guild_override && h(Badge, { component: "span", className: "badge" }, "server override"),
          !record.guild_override && record.global && h(Badge, { component: "span", className: "badge badge-info" }, "inherited from global"),
          !record.global && h(Badge, { component: "span", className: "badge" }, "server only"),
        ),
      ),
      canEditSettings() && !isPreview() && h(
        "div",
        { className: "sf-tri", role: "group", "aria-label": `${record.name} mode` },
        ...RULE_MODES.map(([target, label]) =>
          h(
            ActionButton,
            {
              component: UnstyledButton,
              key: target,
              type: "button",
              className: mode === target ? `sf-tri-${target}` : "",
              "aria-pressed": mode === target ? "true" : "false",
              onClick: () => quickSetRuleMode(record, target),
            },
            label,
          ),
        ),
      ),
    );
  }

  /** @param {{ record: RuleConfigRowWire, names: ServerNamesState }} props */
  function RuleEnforcement({ record, names }) {
    return h(
      React.Fragment,
      null,
      h("div", { className: "sf-sub-heading" }, "Escalation & actions"),
      h(RuleSteps, { actions: ruleRunSteps(record.rule_id, record.effective) }),
      h("div", { className: "sf-sub-heading" }, "Exemptions"),
      h(RuleExemptions, { rule: record.effective, names }),
    );
  }

  // The rule behind Badwords, Known spam or Known-bad images. It adds in words what the shared
  // parts leave out: the trigger, and what the rule does while it is inactive, off or in dry-run.
  /** @param {{ record: RuleConfigRowWire | undefined, trigger: string }} props */
  function RuleStatusCard({ record, trigger }) {
    const rule = record?.effective;
    const exempt = React.useMemo(() => canonicalRuleExemptions(rule), [rule]);
    const [names] = useServerNames(
      exempt.whitelist_users,
      exempt.whitelist_roles.length + exempt.whitelist_channels.length + exempt.include_channels.length > 0,
    );
    if (!record || !rule) return null;
    const spam = spamRule(record.rule_id);
    const note = spam && !spamConfigured(record.rule_id, rule)
      ? `${record.name} is inactive. Open it to convert it.`
      : [
          ruleStateText(rule.enabled, rule.dry_run),
          // In dry-run these rules store a log step in place of the steps they run live.
          spam && rule.dry_run && `Live: ${ruleOutcomeFor(record.rule_id, rule, spamRuleBan(rule))}.`,
        ].filter(Boolean).join(" ");
    return h(
      SentinelCard,
      { component: "section", className: "list-card list-status", "aria-labelledby": "list-rule-title" },
      h(
        "div",
        { className: "sf-card-body" },
        h("span", { className: "eyebrow" }, "AUTOMOD RULE"),
        h(RuleHead, { record, titleId: "list-rule-title" }),
        note && h("p", { className: "muted" }, note),
        h("div", { className: "sf-sub-heading" }, "Trigger"),
        h("p", null, `${trigger}.`),
        h(RuleEnforcement, { record, names }),
        canEditSettings() && h(
          "div",
          { className: "sf-card-actions" },
          h(ActionButton, { variant: "default", onClick: () => editRule(record) }, "Edit actions & exemptions"),
        ),
      ),
    );
  }

  function automodLogChannel() {
    const id = String((getConfig()?.log_channels ?? []).find((l) => l.event === "automod")?.effective ?? "0");
    return id === "0" ? null : id;
  }

  /** @param {{ record: RuleConfigRowWire | null, names: ServerNamesState }} props */
  function RuleWorkbenchInspector({ record, names }) {
    const [pane, setPane] = useState("preview");
    if (!record) return null;
    const eff = record.effective;
    const glob = record.global || null;
    const mode = quickRuleState(record);
    const editable = canEditSettings() && !isPreview();
    const canResetToGlobal = editable && record.guild_override && glob && (record.rule_id !== ONBOARDING_TRAP_RULE || canManageServer());
    const automodLog = automodLogChannel();
    const logDest = automodLog ? `#${names.channels.find((c) => c.id === automodLog)?.name ?? automodLog}` : "Not routed";
    const automodTemplate = (getConfig()?.templates ?? []).find((t) => t.event === "automod");
    const logSamples = automodLogSamples(record);
    /** @type {readonly (readonly [string, boolean, (rule: RuleConfig) => React.ReactNode])[]} */
    const settings = [
      ["Enabled", Boolean(glob?.enabled) !== Boolean(eff.enabled), (rule) => (rule.enabled ? "On" : "Off")],
      ["Mode", Boolean(glob?.dry_run) !== Boolean(eff.dry_run), (rule) => (rule.dry_run ? "Dry-run" : "Enforce")],
      ["Parameters", !canonicalEqual(glob?.params ?? {}, eff.params ?? {}), ({ params }) => h(RuleParameters, { params, names })],
      ["Actions", !canonicalEqual(glob?.actions ?? [], eff.actions ?? []), ({ actions }) => h(RuleSteps, { actions, banOptions: true })],
      ["Exemptions", !canonicalEqual(canonicalRuleExemptions(glob), canonicalRuleExemptions(eff)), (rule) => h(RuleExemptions, { rule, names })],
    ];
    return h(
      SentinelCard,
      { component: "section", className: "sf-wb-inspector", "aria-labelledby": "sf-rule-inspector-title" },
      h(RuleHead, { record, titleId: "sf-rule-inspector-title" }),
      h(
        "div",
        { className: "sf-bento-head" },
        h(InspectorViews, { label: "Rule inspector view", summary: "Summary & Preview", pane, setPane }),
        h(
          "div",
          { className: "row" },
          editable && h(ActionButton, { variant: "filled", size: "sm", onClick: () => editRule(record) }, "Full editor"),
          canResetToGlobal && h(
            ActionButton,
            {
              variant: "outline",
              color: "red",
              size: "sm",
              onClick: async () => {
                const reqGuildId = getGuildId();
                const reqEnrollmentId = getConfig()?.enrollment_id ?? null;
                const reqId = ++quickRuleRequest;
                const stale = () => reqId !== quickRuleRequest || getGuildId() !== reqGuildId || (getConfig()?.enrollment_id ?? null) !== reqEnrollmentId;
                if (
                  !(await confirmAction(`Reset ${record.name} to the global defaults? This discards this server's own settings for the rule.`, {
                    title: "Reset rule",
                    confirmLabel: "Reset to global",
                    destructive: true,
                  }))
                )
                  return;
                if (stale()) return;
                const saved = await api(`/api/guilds/${reqGuildId}/rules/${record.rule_id}`, "DELETE", { scope: "guild" });
                if (stale()) return;
                if (!applyConfigPatch(saved) && !(await loadConfig())) return;
                if (stale()) return;
                toast("Rule reset to global", "success");
                renderTab();
              },
            },
            "Reset to global",
          ),
        ),
      ),
      pane === "preview"
        ? h(
            React.Fragment,
            null,
            h(RuleEnforcement, { record, names }),
            h("div", { className: "sf-sub-heading" }, "Discord automod log preview"),
            h("p", { className: "muted" }, `Log channel: ${logDest}`),
            logSamples.length === 0 &&
              h("p", { className: "muted" }, `${mode === "off" ? "This rule is off, so it" : "This rule"} posts nothing to the automod log.`),
            automodTemplate && logSamples.map((vars, key) =>
              h(
                "div",
                { key, className: "template-preview" },
                h(LogEmbedPreview, { embed: templateEmbedPreview(automodTemplate, automodTemplate.effective, vars) }),
              ),
            ),
            automodTemplate?.effective.includes("{channel}") && logSamples.some((vars) => !vars.channel) &&
              h("p", { className: "field-help" }, `{channel}: ${TEMPLATE_VARIABLE_GAPS.automod?.channel}`),
          )
        : h(
            React.Fragment,
            null,
            h("p", { className: "muted" }, glob
              ? "How this server’s rule differs from the global defaults."
              : "This rule exists only on this server, so there is no global default to compare."),
            ...settingChanges({ settings, base: glob, current: eff, overridden: Boolean(record.guild_override) }),
          ),
    );
  }

  /**
   * @param {RuleConfigRowWire} r
   * @param {{ selected?: boolean, onSelect?: () => void }} [options]
   */
  function ruleCard(r, options = {}) {
    const rule = r.effective;
    const trap = r.rule_id === ONBOARDING_TRAP_RULE;
    const spam = !isCustomRuleId(r.rule_id) && spamRule(r.rule_id);
    const supported = !spam || spamConfigured(r.rule_id, rule);
    const badge = !rule.enabled || !supported ? "off" : rule.dry_run ? "dry" : "on";
    const label = !rule.enabled
      ? "disabled"
      : !supported
        ? "inactive — convert this rule"
        : rule.dry_run
          ? "dry-run"
          : spam
            ? "delete and ban"
            : "enabled";
    const ruleParams = /** @type {RuleParams | undefined} */ (rule.params);
    return h(
      Paper,
      {
        key: r.rule_id,
        withBorder: true,
        className: `rule-list-card${options.selected ? " sf-wb-selected" : ""}${options.onSelect ? " sf-wb-clickable" : ""}`,
        onClick: options.onSelect
          ? (/** @type {React.MouseEvent<HTMLDivElement>} */ event) => {
              if (event.target instanceof Element && !event.target.closest("button, a, input, select, textarea")) {
                options.onSelect?.();
              }
            }
          : undefined,
      },
      h(
        "div",
        { className: "rule-list-body" },
        h(
          "div",
          { className: "row", style: { justifyContent: "space-between" } },
          h(
            "div",
            { className: "rule-heading" },
            h(
              "h3",
              { className: "sf-card-title" },
              options.onSelect
                ? h(
                    UnstyledButton,
                    {
                      type: "button",
                      className: "sf-wb-select-btn",
                      "aria-pressed": options.selected ? "true" : "false",
                      onClick: options.onSelect,
                    },
                    r.name,
                  )
                : r.name,
            ),
            h(
              "div",
              { className: "tag-group", "aria-label": "Rule status and source" },
              h(
                Badge,
                {
                  component: "span",
                  variant: "outline",
                  className: `rule-badge rule-badge-${badge}`,
                },
                label,
              ),
              r.guild_override
                ? h(Badge, { component: "span", variant: "outline", className: "rule-badge override-tag" }, "server override")
                : null,
              r.global && !trap
                ? h(Badge, { component: "span", variant: "outline", className: "rule-badge scope-tag" }, "global")
                : null,
            ),
          ),
          h(
            "div",
            { className: "sf-card-actions" },
            canEditSettings() && h(IconButton, { action: "edit", label: "Edit", onClick: () => editRule(r) }),
          ),
        ),
        h("p", {}, r.description),
        trap ? h("p", {}, h("a", { href: ONBOARDING_TRAP_GUIDE, className: "link" }, "Onboarding bot trap setup guide")) : null,
        trap && rule.enabled && canEditSettings()
          ? h(SavedOnboardingTrapWarnings, { roleId: String(ruleParams?.role_id ?? "") })
          : null,
      ),
    );
  }

  function tabRules() {
    const guildId = getGuildId();
    const cfg = getConfig();
    const enrollmentId = cfg?.enrollment_id ?? null;
    const rules = cfg.rules.filter((r) => r.rule_id !== "known_spam" &&
      (guildId !== "0" || r.rule_id !== ONBOARDING_TRAP_RULE));
    const initial = getWorkbenchView(guildId, enrollmentId).rules;
    const [query, setQueryState] = useState(initial.query);
    const [modeFilter, setModeFilterState] = useState(initial.modeFilter);
    const [selectedId, setSelectedIdState] = useState(() => initial.selectedId ?? rules[0]?.rule_id ?? null);
    useEffect(() => {
      const saved = getWorkbenchView(guildId, enrollmentId).rules;
      setQueryState(saved.query);
      setModeFilterState(saved.modeFilter);
      setSelectedIdState(saved.selectedId ?? rules[0]?.rule_id ?? null);
    }, [guildId, enrollmentId]);
    /** @param {string} next */
    const setQuery = (next) => {
      patchWorkbenchView(guildId, enrollmentId, "rules", { query: next });
      setQueryState(next);
    };
    /** @param {"all" | "on" | "dry" | "off"} next */
    const setModeFilter = (next) => {
      patchWorkbenchView(guildId, enrollmentId, "rules", { modeFilter: next });
      setModeFilterState(next);
    };
    /** @param {string | null} next */
    const setSelectedId = (next) => {
      patchWorkbenchView(guildId, enrollmentId, "rules", { selectedId: next });
      setSelectedIdState(next);
    };
    const needle = query.trim().toLowerCase();
    const filtered = rules.filter((r) => {
      if (modeFilter !== "all" && quickRuleState(r) !== modeFilter) return false;
      if (!needle) return true;
      return `${r.name} ${r.description || ""} ${r.rule_id}`.toLowerCase().includes(needle);
    });
    const selected = filtered.length === 0 ? null : (filtered.find((r) => r.rule_id === selectedId) ?? filtered[0] ?? null);
    // The Changes view shows both rules. Another array would look up users again, so keep one per rule.
    const shownUsers = React.useMemo(
      () => [...(selected?.effective.whitelist_users ?? []), ...(selected?.global?.whitelist_users ?? [])],
      [selected],
    );
    const [names] = useServerNames(
      shownUsers,
      automodLogChannel() !== null || rules.some(({ effective, global }) => [effective, global].some((rule) => {
        const { whitelist_roles, whitelist_channels, include_channels } = canonicalRuleExemptions(rule);
        return whitelist_roles.length + whitelist_channels.length + include_channels.length > 0 ||
          ruleParamRows(rule?.params).some((row) => row.roleIds);
      })),
    );
    return h(
      "div",
      { className: "automod-rules" },
      pageHeader(
        "Automod rules",
        "Each rule catches one kind of abuse. Use dry-run while you tune it.",
        canEditSettings() && h(
          ActionButton,
          {
            variant: "filled",
            size: "sm",
            onClick: () => openEditor(h(CustomRuleEditor, { record: newCustomRuleDraft(), creating: true })),
          },
          "Add custom rule",
        ),
        canEditSettings() && guildId && guildId !== "0" && h(
          ActionButton,
          {
            size: "sm",
            variant: "default",
            onClick: () => openEditor(h(CustomRuleEditor, { record: newMediaRuleDraft(), creating: true })),
          },
          "No links or media",
        ),
      ),
      h(GoodToKnow, {
        items: [
          "Each time a rule catches a member, they get a strike. Actions are set per strike count.",
          "If a member has reached several steps, only the highest one runs.",
          "Exact image spam and Repeated text delete the message and ban the member.",
          "In dry-run, a rule only logs what it would have done.",
        ],
      }),
      rules.length > 0 && h(
        "div",
        { className: "sf-wb-toolbar" },
        h(FieldInput, {
          type: "search",
          size: "sm",
          className: "sf-wb-search",
          placeholder: "Filter rules by name or description…",
          "aria-label": "Filter automod rules",
          "data-search": true,
          "data-no-draft": true,
          value: query,
          onChange: (event) => setQuery(event.target.value),
        }),
        h(
          "div",
          { className: "sf-tri", role: "group", "aria-label": "Filter rules by mode" },
          ...RULE_MODE_FILTERS.map(([value, label]) =>
            h(
              ActionButton,
              {
                component: UnstyledButton,
                key: value,
                type: "button",
                className: modeFilter === value ? "sf-tri-on" : "",
                "aria-pressed": modeFilter === value ? "true" : "false",
                onClick: () => setModeFilter(value),
              },
              label,
            ),
          ),
        ),
      ),
      h(
        "div",
        { className: rules.length > 0 ? "sf-workbench" : "" },
        h(
          "div",
          { className: "sf-wb-list" },
          filtered.length === 0 && rules.length > 0
            ? h("p", { className: "muted" }, "No automod rules match this filter.")
            : h(
                "div",
                { className: "rule-list" },
                ...filtered.map((rule) =>
                  ruleCard(rule, {
                    selected: selected?.rule_id === rule.rule_id,
                    onSelect: () => setSelectedId(rule.rule_id),
                  }),
                ),
              ),
        ),
        selected && h(RuleWorkbenchInspector, { key: selected.rule_id, record: selected, names }),
      ),
    );
  }

  return { tabRules, ruleCard, editRule, RuleStatusCard, DetailRows, DetailValue, InspectorViews };
}
