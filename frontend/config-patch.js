/**
 * Pure configuration-snapshot patch application helpers for acknowledged
 * single-item mutations (spam lists, rules, badwords, templates, settings).
 */

import { isCustomRuleId } from "./rule-model.js";

/** @typedef {import("./api-types.d.ts").RuleDefWire} RuleDefWire */

/**
 * @typedef {{
 *   id: number,
 *   guild_id?: string,
 *   pattern?: string,
 *   note?: string | null,
 *   word?: string | null,
 *   valid?: boolean,
 *   error?: string,
 * }} BadwordRow
 */

/**
 * @typedef {{
 *   hash: string,
 *   added_at?: string,
 *   added_via?: string,
 *   actor?: string,
 *   note?: string | null,
 * }} KnownBadImageRow
 */

/**
 * @typedef {{
 *   id: string,
 *   guild_id: string,
 *   kind?: string,
 *   value?: string,
 *   note?: string | null,
 * }} KnownSpamRow
 */

/**
 * @typedef {{
 *   rule_id: string,
 *   name: string,
 *   description: string,
 *   effective: RuleDefWire,
 *   guild_override: RuleDefWire | null,
 *   global: RuleDefWire | null,
 * }} RuleConfigRow
 */

/**
 * @typedef {{
 *   event: string,
 *   effective: string,
 *   guild_override: string | null,
 *   global: string | null,
 *   shipped?: string,
 * }} TemplateConfigRow
 */

/**
 * @typedef {{
 *   prefix?: string | null,
 *   bot_name?: string | null,
 * }} SettingsMap
 */

/**
 * @typedef {{
 *   config_revision?: string,
 *   known_spam?: KnownSpamRow[],
 *   known_bad_images?: KnownBadImageRow[],
 *   rules?: RuleConfigRow[],
 *   badwords?: BadwordRow[],
 *   templates?: TemplateConfigRow[],
 *   settings?: SettingsMap,
 *   settings_override?: SettingsMap | null,
 *   global_settings?: SettingsMap,
 *   global_settings_override?: SettingsMap | null,
 *   nickname_reconcile?: unknown,
 * }} MutableGuildConfig
 */

/**
 * @typedef {{
 *   kind: "known_spam",
 *   operation: "add" | "delete",
 *   value?: KnownSpamRow | string,
 *   previous_revision?: string,
 *   revision?: string,
 * }} KnownSpamPatch
 */

/**
 * @typedef {{
 *   kind: "known_bad_images",
 *   operation: "add" | "delete",
 *   value?: KnownBadImageRow | string,
 *   previous_revision?: string,
 *   revision?: string,
 * }} KnownBadImagesPatch
 */

/**
 * @typedef {KnownSpamPatch | KnownBadImagesPatch} SpamListPatch
 */

/**
 * @typedef {{
 *   kind: "rule",
 *   id: string,
 *   scope: "global" | "guild",
 *   value: RuleDefWire | null,
 *   cleared_guild_override?: boolean,
 * }} RuleConfigPatch
 */

/**
 * @typedef {{
 *   kind: "badword",
 *   operation: "add" | "add_many" | "delete",
 *   value?: BadwordRow,
 *   ids?: readonly number[],
 *   id?: number,
 * }} BadwordConfigPatch
 */

/**
 * @typedef {{
 *   kind: "template",
 *   event: string,
 *   scope: "global" | "guild",
 *   value: string | null,
 * }} TemplateConfigPatch
 */

/**
 * @typedef {{
 *   kind: "settings",
 *   scope: "global" | "guild",
 *   settings?: SettingsMap,
 *   prefix_present?: boolean,
 *   prefix?: string | null,
 *   bot_name_present?: boolean,
 *   bot_name?: string | null,
 *   sync_nickname?: boolean,
 *   nickname_reconcile?: unknown,
 * }} SettingsConfigPatch
 */

/**
 * @typedef {SpamListPatch | RuleConfigPatch | BadwordConfigPatch | TemplateConfigPatch | SettingsConfigPatch} ConfigPatch
 */

const HEX_REVISION_RE = /^[a-f0-9]{32}$/;
const DECIMAL_ID_RE = /^\d+$/;

/**
 * Apply an acknowledged `known_spam` or `known_bad_images` delta patch onto an
 * in-memory guild config snapshot, verifying exact revision continuity.
 * @param {MutableGuildConfig} config
 * @param {SpamListPatch} patch
 * @param {string | null | undefined} guildId
 * @returns {boolean}
 */
export function applySpamListPatch(config, patch, guildId) {
  const prevRev = patch.previous_revision;
  const nextRev = patch.revision;
  if (
    typeof prevRev !== "string" ||
    typeof nextRev !== "string" ||
    prevRev !== config.config_revision ||
    !HEX_REVISION_RE.test(prevRev) ||
    !HEX_REVISION_RE.test(nextRev)
  ) {
    return false;
  }

  if (patch.kind === "known_spam") {
    const rows = config.known_spam;
    if (!Array.isArray(rows)) return false;
    if (patch.operation === "add" && patch.value && typeof patch.value === "object") {
      const row = patch.value;
      if (typeof row.id !== "string" || !DECIMAL_ID_RE.test(row.id)) return false;
      if (row.guild_id !== "0" && row.guild_id !== guildId) return false;
      // An unchanged row absent from this snapshot may be outside its bounded list.
      if (prevRev === nextRev && !rows.some((entry) => entry.id === row.id)) return false;
      if (rows.some((entry) => typeof entry.id !== "string" || !DECIMAL_ID_RE.test(entry.id))) return false;
      const updated = [...rows.filter((entry) => entry.id !== row.id), row];
      updated.sort((a, b) => {
        const left = BigInt(a.id);
        const right = BigInt(b.id);
        return left < right ? -1 : left > right ? 1 : 0;
      });
      config.known_spam = updated;
    } else if (patch.operation === "delete" && typeof patch.value === "string") {
      config.known_spam = rows.filter((entry) => entry.id !== patch.value);
    } else {
      return false;
    }
    config.config_revision = nextRev;
    return true;
  }

  if (patch.kind === "known_bad_images") {
    const rows = config.known_bad_images;
    if (!Array.isArray(rows)) return false;
    if (patch.operation === "add" && patch.value && typeof patch.value === "object") {
      const row = patch.value;
      if (typeof row.hash !== "string") return false;
      if (prevRev === nextRev && !rows.some((entry) => entry.hash === row.hash)) return false;
      const updated = [...rows.filter((entry) => entry.hash !== row.hash), row];
      updated.sort((a, b) => (a.hash < b.hash ? -1 : a.hash > b.hash ? 1 : 0));
      config.known_bad_images = updated;
    } else if (patch.operation === "delete" && typeof patch.value === "string") {
      config.known_bad_images = rows.filter((entry) => entry.hash !== patch.value);
    } else {
      return false;
    }
    config.config_revision = nextRev;
    return true;
  }

  return false;
}

/**
 * Apply an acknowledged non-spam-list config patch (`rule`, `badword`,
 * `template`, `settings`) onto an in-memory guild config snapshot.
 * @param {MutableGuildConfig} config
 * @param {RuleConfigPatch | BadwordConfigPatch | TemplateConfigPatch | SettingsConfigPatch} patch
 * @returns {boolean}
 */
export function applyConfigMutationPatch(config, patch) {
  if (patch.kind === "rule") {
    const custom = isCustomRuleId(patch.id);
    if (custom && patch.value == null) {
      config.rules = (config.rules || []).filter((rule) => rule.rule_id !== patch.id);
      return true;
    }
    const row = config.rules?.find((rule) => rule.rule_id === patch.id);
    if (!row && custom && patch.value) {
      config.rules ||= [];
      config.rules.push({
        rule_id: patch.id,
        name: patch.value.name,
        description: patch.value.description || "",
        effective: patch.value,
        guild_override: patch.value,
        global: null,
      });
      return true;
    }
    if (!row || (patch.value == null && (patch.scope === "global" || row.global == null))) return false;
    if (patch.scope === "global") {
      if (patch.value == null) return false;
      row.global = patch.value;
      if (patch.cleared_guild_override) row.guild_override = null;
      if (!row.guild_override) row.effective = patch.value;
    } else {
      row.guild_override = patch.value;
      const effective = patch.value ?? row.global;
      if (!effective) return false;
      row.effective = effective;
    }
    if (custom) row.name = row.effective.name;
    return true;
  }

  if (patch.kind === "badword") {
    if (!Array.isArray(config.badwords)) return false;
    if (patch.operation === "add" && patch.value) config.badwords.push(patch.value);
    // Batch acknowledgements contain only IDs. Reload authoritative rows/notes.
    else if (patch.operation === "add_many") return false;
    else if (patch.operation === "delete")
      config.badwords = config.badwords.filter((word) => word.id !== patch.id);
    else return false;
    return true;
  }

  // A command save reloads instead (#623): built-in overrides are normalized
  // and aliases resolve across commands, so one saved row can change others.
  if (patch.kind === "template") {
    const row = config.templates?.find((template) => template.event === patch.event);
    if (!row || (patch.value == null && (patch.scope === "global" || row.global == null))) return false;
    if (patch.scope === "global") {
      if (patch.value == null) return false;
      row.global = patch.value;
      if (row.guild_override == null) row.effective = patch.value;
    } else {
      row.guild_override = patch.value;
      const effective = patch.value ?? row.global;
      if (effective == null) return false;
      row.effective = effective;
    }
    return true;
  }

  if (patch.kind === "settings" && !patch.sync_nickname && patch.settings) {
    if (patch.bot_name_present && !patch.nickname_reconcile) return false;
    /** @type {readonly (readonly ["prefix" | "bot_name", boolean | undefined])[]} */
    const fields = [
      ["prefix", patch.prefix_present],
      ["bot_name", patch.bot_name_present],
    ];
    if (patch.scope === "global") {
      config.global_settings = patch.settings;
      config.global_settings_override ||= {};
      config.settings ||= {};
      for (const [field, present] of fields) {
        if (!present) continue;
        config.global_settings_override[field] = patch[field] ?? null;
        if (config.settings_override?.[field] == null) config.settings[field] = patch.settings[field];
      }
    } else {
      config.settings = patch.settings;
      config.settings_override ||= {};
      for (const [field, present] of fields) {
        if (!present) continue;
        const parent = config.global_settings?.[field];
        config.settings_override[field] =
          patch[field] == null || patch.settings[field] === parent ? null : patch.settings[field];
      }
      if (patch.bot_name_present) config.nickname_reconcile = patch.nickname_reconcile;
    }
    return true;
  }

  return false;
}
