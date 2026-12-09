/**
 * Pure automod rule drafts, canonicalization, spam-rule threshold validation,
 * and plain-language summary helpers (#620, #621).
 */

export const ONBOARDING_TRAP_RULE = "onboarding_bot_trap";
export const ONBOARDING_TRAP_GUIDE = "https://github.com/jatmn/jModGuard/blob/main/docs/ONBOARDING-BOT-TRAP.md";

export const MEDIA_RULE_PRESET = "no_links_or_media";
export const CHANNEL_REPLY_DEFAULT = {
  template: "{user} No links or media are allowed in {channel}.",
  delete_after_seconds: 10,
};

/** @type {readonly string[]} */
export const CUSTOM_RULE_ACTIONS = ["delete", "log", "channel_reply", "warn", "timeout", "kick", "ban"];

/**
 * @typedef {import("./api-types.d.ts").BuiltinRuleId} BuiltinRuleId
 * @typedef {import("./api-types.d.ts").RuleActionDefWire} RuleActionDefWire
 * @typedef {import("./api-types.d.ts").RuleDefWire} RuleDefWire
 * @typedef {Pick<RuleActionDefWire, "action"> & {
 *   [K in Exclude<keyof RuleActionDefWire, "action">]?: RuleActionDefWire[K]
 * }} RuleActionStep
 * @typedef {{
 *   kind?: string,
 *   preset?: string,
 *   mode?: string,
 *   pattern?: string,
 *   links?: boolean,
 *   attachments?: boolean,
 *   gifs?: boolean,
 *   stickers?: boolean,
 *   channel_reply?: { template: string, delete_after_seconds: number },
 *   allowlist_codes?: unknown,
 *   window_secs?: number,
 *   min_channels?: number,
 *   min_attachments?: number,
 *   min_length?: number,
 *   [key: string]: unknown,
 * }} RuleParams
 * @typedef {{
 *   [K in Exclude<keyof RuleDefWire, "params" | "actions" | "whitelist_roles" | "whitelist_channels" | "whitelist_users" | "include_channels">]?: RuleDefWire[K]
 * } & {
 *   params?: RuleParams,
 *   actions?: readonly RuleActionStep[],
 *   whitelist_roles?: readonly unknown[],
 *   whitelist_channels?: readonly unknown[],
 *   whitelist_users?: readonly unknown[],
 *   include_channels?: readonly unknown[],
 * }} RuleConfig
 * @typedef {{
 *   rule_id: string,
 *   name?: string,
 *   description?: string,
 *   effective?: RuleConfig | null,
 *   guild_override?: RuleConfig | null,
 *   global?: RuleConfig | null,
 * }} RuleRecord
 * @typedef {{
 *   key: string,
 *   label: string,
 *   fallback: number,
 *   min?: number,
 *   max?: number,
 *   before?: string,
 *   after?: string,
 * }} RuleTriggerField
 * @typedef {{
 *   fields?: readonly RuleTriggerField[],
 *   text?: string,
 *   hint?: string,
 *   phrase: (values: Record<string, string>) => string,
 * }} RuleTriggerSpec
 */

/** @param {string | null | undefined} id */
export function isCustomRuleId(id) {
  const rest = String(id || "").slice("custom:".length);
  return Boolean(id?.startsWith("custom:")) && rest.length >= 8 && rest.length <= 32 && /^[0-9a-f]+$/.test(rest);
}

/** @returns {RuleRecord & { effective: RuleConfig }} */
export function newCustomRuleDraft() {
  const hex = crypto.randomUUID().replace(/-/g, "").slice(0, 16);
  return {
    rule_id: `custom:${hex}`,
    name: "Custom rule",
    description: "",
    effective: {
      name: "Custom rule",
      description: "",
      enabled: true,
      dry_run: true,
      params: { kind: "pattern", pattern: "" },
      actions: [{ at: 1, action: "delete", duration_minutes: 0, delete_days: 0, reason: "" }],
      whitelist_roles: [],
      whitelist_channels: [],
      whitelist_users: [],
      skip_moderators: false,
      include_channels: [],
      log_automod: true,
      open_case: true,
    },
    guild_override: null,
    global: null,
  };
}

/** @returns {RuleRecord & { effective: RuleConfig }} */
export function newMediaRuleDraft() {
  const draft = newCustomRuleDraft();
  const name = "No links or media";
  const description = "Delete links and media in selected channels.";
  return {
    ...draft,
    name,
    description,
    effective: {
      ...draft.effective,
      name,
      description,
      enabled: false,
      skip_moderators: true,
      log_automod: false,
      open_case: false,
      params: {
        kind: "channel_content",
        preset: MEDIA_RULE_PRESET,
        links: true,
        attachments: true,
        gifs: true,
        stickers: true,
        channel_reply: { ...CHANNEL_REPLY_DEFAULT },
      },
      actions: [{ at: 1, action: "delete" }, { at: 1, action: "log" }],
    },
  };
}

/**
 * @param {unknown} list
 * @returns {string[]}
 */
export function canonicalIdList(list) {
  return [...new Set((Array.isArray(list) ? list : []).map(String))].sort();
}

/**
 * @param {unknown} value
 * @returns {unknown}
 */
export function canonicalValue(value) {
  if (Array.isArray(value)) return value.map(canonicalValue);
  if (value && typeof value === "object") {
    const record = /** @type {Record<string, unknown>} */ (value);
    return Object.fromEntries(Object.keys(record).sort().map((key) => [key, canonicalValue(record[key])]));
  }
  return value ?? null;
}

/**
 * @param {unknown} first
 * @param {unknown} second
 * @returns {boolean}
 */
export function canonicalEqual(first, second) {
  return JSON.stringify(canonicalValue(first)) === JSON.stringify(canonicalValue(second));
}

/** @param {RuleConfig | null | undefined} rule */
export function canonicalRuleExemptions(rule) {
  return {
    whitelist_roles: canonicalIdList(rule?.whitelist_roles),
    whitelist_channels: canonicalIdList(rule?.whitelist_channels),
    whitelist_users: canonicalIdList(rule?.whitelist_users),
    include_channels: canonicalIdList(rule?.include_channels),
    skip_moderators: Boolean(rule?.skip_moderators),
  };
}

/** @param {string | null | undefined} id */
export function spamRule(id) {
  return id === "attachment_flood" || id === "repeat_text";
}

/**
 * @param {RuleParams} p
 * @param {string} id
 */
export function spamThresholds(p, id) {
  const keys =
    id === "repeat_text"
      ? ["mode", "window_secs", "min_channels", "min_length"]
      : ["mode", "window_secs", "min_channels", "min_attachments"];
  if (!Object.keys(p).every((k) => keys.includes(k))) return false;
  /** @type {readonly [unknown, number, number][]} */
  const ranges =
    id === "repeat_text"
      ? [
          [p.window_secs, 1, 600],
          [p.min_channels, 2, 10],
          [p.min_length, 1, 2000],
        ]
      : [
          [p.window_secs, 1, 600],
          [p.min_channels, 2, 10],
          [p.min_attachments, 1, 10],
        ];
  return ranges.every(([n, min, max]) => typeof n === "number" && Number.isInteger(n) && n >= min && n <= max);
}

/**
 * @param {string} id
 * @param {RuleConfig} rule
 */
export function spamConfigured(id, rule) {
  const p = rule.params || {};
  if (id === "attachment_flood") {
    const test =
      (p.mode === "exact_image_test" || (p.mode === "exact_image" && rule.dry_run === true)) &&
      (rule.actions || []).every((a) => a.action === "log") &&
      rule.dry_run === true;
    const enforce =
      p.mode === "exact_image" &&
      rule.dry_run === false &&
      (rule.actions || []).some((a) => a.action === "delete") &&
      (rule.actions || []).some((a) => a.action === "ban") &&
      (rule.actions || []).every((a) => ["delete", "ban", "log"].includes(a.action));
    return (test || enforce) && spamThresholds(p, id);
  }
  if (id === "repeat_text") {
    const test =
      p.mode === "exact_text" &&
      rule.dry_run === true &&
      (rule.actions || []).every((a) => a.action === "log");
    const enforce =
      p.mode === "exact_text" &&
      rule.dry_run === false &&
      (rule.actions || []).some((a) => a.action === "delete") &&
      (rule.actions || []).some((a) => a.action === "ban") &&
      (rule.actions || []).every((a) => ["delete", "ban", "log"].includes(a.action));
    return (test || enforce) && spamThresholds(p, id);
  }
  return false;
}

/**
 * @param {RuleConfig} rule
 * @param {boolean} creating
 * @returns {RuleConfig}
 */
export function buildCustomRuleSaveBody(rule, creating) {
  const body = /** @type {RuleConfig} */ (JSON.parse(JSON.stringify(rule)));
  if (creating) body.dry_run = true;
  if (body.params?.preset === MEDIA_RULE_PRESET && !(body.include_channels?.length)) body.enabled = false;
  if ((body.actions || []).some((action) => action.action === "channel_reply")) {
    body.params ||= {};
    body.params.channel_reply ||= { ...CHANNEL_REPLY_DEFAULT };
  }
  return body;
}

// Built-in rule triggers. Each input keeps a full label for screen readers; the
// visible words around it read as one short sentence. Phrases follow the bot's
// checks in crates/bot/src/automod.rs (mention and message counts must exceed
// the maximum; new-member links count up to the grace period).
/** @type {Record<Exclude<BuiltinRuleId, "onboarding_bot_trap">, RuleTriggerSpec>} */
export const RULE_TRIGGERS = {
  mention_spam: {
    fields: [
      { key: "max_mentions_in_window", label: "Maximum mentions in window", fallback: 5, before: "More than", after: "mentions in" },
      { key: "window_secs", label: "Window (seconds)", fallback: 10, after: "seconds" },
    ],
    hint: "Counts @everyone, @here and role mentions.",
    phrase: (v) =>
      `When someone sends more than ${v.max_mentions_in_window} @everyone, @here or role mentions within ${v.window_secs} seconds`,
  },
  velocity: {
    fields: [
      { key: "max_messages", label: "Maximum messages in window", fallback: 8, max: 1023, before: "More than", after: "messages in" },
      { key: "window_secs", label: "Window (seconds)", fallback: 10, after: "seconds" },
    ],
    phrase: (v) => `When someone sends more than ${v.max_messages} messages within ${v.window_secs} seconds`,
  },
  new_member_url: {
    fields: [
      { key: "grace_secs", label: "Seconds after joining", fallback: 120, before: "A link or invite within", after: "seconds of joining" },
    ],
    phrase: (v) => `When a member posts a link or invite within ${v.grace_secs} seconds of joining`,
  },
  account_age: {
    fields: [
      { key: "min_age_days", label: "Minimum account age (days)", fallback: 3, before: "A message from an account younger than", after: "days" },
    ],
    hint: "Uses the Discord account's age, not time in this server.",
    phrase: (v) => `When an account younger than ${v.min_age_days} days posts a message`,
  },
  attachment_flood: {
    fields: [
      { key: "min_attachments", label: "Common distinct images per message", fallback: 2, min: 1, max: 10, before: "The same", after: "images in" },
      { key: "min_channels", label: "Distinct channels", fallback: 3, min: 2, max: 10, after: "channels within" },
      { key: "window_secs", label: "Window (seconds)", fallback: 60, after: "seconds" },
    ],
    hint: "These thresholds apply to identical image files. The rule also matches the same filename, size and media type in two channels up to 10 seconds apart, within the rule window.",
    phrase: (v) =>
      `When someone posts the same ${v.min_attachments} or more images in ${v.min_channels} or more channels within ${v.window_secs} seconds`,
  },
  repeat_text: {
    fields: [
      { key: "min_length", label: "Minimum length (characters)", fallback: 20, min: 1, max: 2000, before: "The same text of at least", after: "characters in" },
      { key: "min_channels", label: "Distinct channels", fallback: 3, min: 2, max: 10, after: "channels within" },
      { key: "window_secs", label: "Window (seconds)", fallback: 60, after: "seconds" },
    ],
    hint: "Exact match. Spaces at the ends are ignored; upper and lower case differ.",
    phrase: (v) =>
      `When someone posts the same text (at least ${v.min_length} characters) in ${v.min_channels} or more channels within ${v.window_secs} seconds`,
  },
  invite: {
    phrase: (v) =>
      String(v.allowlist_codes || "").trim()
        ? "When someone posts a Discord invite that isn't on the allowed list"
        : "When someone posts a Discord invite",
  },
  badword: {
    text: "A message matches your Badwords list.",
    hint: "Manage words and advanced regex on the Badwords page.",
    phrase: () => "When a message matches your Badwords list",
  },
  known_spam: {
    text: "A message matches a saved Known spam message or URL pattern.",
    hint: "Manage samples and URLs on the Known spam page.",
    phrase: () => "When a message matches Known spam",
  },
};

/** @type {Record<string, string>} */
export const RULE_ACTION_LABELS = {
  log: "Log only",
  channel_reply: "Reply in channel",
  delete: "Delete message",
  warn: "Warn",
  timeout: "Timeout",
  kick: "Kick",
  ban: "Ban",
};

// A rule's escalation steps in plain words (#620), e.g. "Strike 1: Warn · Strike 3: Timeout 10 min".
// Lists only the steps the bot can run: at each strike it picks the last step with the highest
// strike count reached (RuleDef::action_for_strike), and a timeout lasts at least one minute.
/** @param {RuleActionStep} step */
export function ruleActionName(step) {
  if (step.action === "timeout") return `Timeout ${Math.max(1, Number(step.duration_minutes) || 0)} min`;
  if (step.action === "ban")
    return step.purge_last_hour
      ? "Ban and delete the last hour of messages"
      : step.delete_days
        ? `Ban and delete ${step.delete_days} day(s) of messages`
        : "Ban";
  const action = String(step.action || "unknown");
  return (action[0] ?? "").toUpperCase() + action.slice(1);
}

/**
 * @param {RuleConfig} rule
 * @param {(step: RuleActionStep) => string} [name]
 * @returns {string}
 */
export function describeRuleActions(rule, name = ruleActionName) {
  const actions = rule.actions ?? [];
  /** @param {RuleActionStep} step */
  const at = (step) => step.at ?? 0;
  /** @param {number} strike */
  const forStrike = (strike) =>
    actions.reduce(
      /** @param {RuleActionStep | null} best */
      (best, step) => (at(step) <= strike && (!best || at(step) >= at(best)) ? step : best),
      null,
    );
  // Strikes start at 1, so a step at 0 first runs on strike 1.
  const strikes = [...new Set(actions.map((step) => Math.max(1, at(step))))].sort((a, b) => a - b);
  return strikes.length
    ? strikes
        .map((strike) => {
          const step = forStrike(strike);
          return `Strike ${strike}: ${step ? name(step) : "No action"}`;
        })
        .join(" · ")
    : "No actions set";
}

/** @param {RuleActionStep} step */
export function banMessagesLabel(step) {
  return step.purge_last_hour ? "Delete last hour" : step.delete_days ? `Delete ${step.delete_days} day(s)` : "Keep messages";
}

// One escalation step in the words the summary uses, e.g. "Ban (keep messages)".
/** @param {RuleActionStep} step */
export function ruleStepPhrase(step) {
  if (step.action === "timeout") return `Timeout ${Math.max(1, Number(step.duration_minutes) || 0)} min`;
  if (step.action === "ban") return `Ban (${banMessagesLabel(step).toLowerCase()})`;
  if (step.action === "delete") return "Delete the message";
  return (Object.hasOwn(RULE_ACTION_LABELS, step.action) ? RULE_ACTION_LABELS[step.action] : undefined) || ruleActionName(step);
}

// What the bot does on a match: one step reads as itself, several as a strike list.
/** @param {RuleConfig} rule */
export function ruleOutcome(rule) {
  const steps = describeRuleActions(rule, ruleStepPhrase);
  if (steps === "No actions set") return "no action";
  return steps.startsWith("Strike 1: ") && !steps.includes(" · ") ? steps.slice("Strike 1: ".length) : steps;
}

// Exact image spam and Repeated text store test and enforce as different shapes:
// test logs only, enforce deletes then bans. Thresholds come from `number(key)`.
/**
 * @param {RuleConfig} rule
 * @param {string} ruleId
 * @param {boolean} punish
 * @param {(key: string) => number} number
 * @param {RuleActionStep} ban
 */
export function setSpamRuleMode(rule, ruleId, punish, number, ban) {
  const textRule = ruleId === "repeat_text";
  rule.params = textRule
    ? {
        mode: "exact_text",
        min_channels: number("min_channels"),
        window_secs: number("window_secs"),
        min_length: number("min_length"),
      }
    : {
        mode: punish ? "exact_image" : "exact_image_test",
        min_channels: number("min_channels"),
        min_attachments: number("min_attachments"),
        window_secs: number("window_secs"),
      };
  rule.dry_run = !punish;
  rule.actions = punish
    ? [
        { at: 1, action: "delete", reason: "spam match", duration_minutes: 0, delete_days: 0 },
        { at: 1, action: "ban", reason: "spam match", duration_minutes: 0, delete_days: ban.delete_days || 0, purge_last_hour: ban.purge_last_hour === true },
      ]
    : [
        {
          at: 1,
          action: "log",
          reason: textRule ? "Repeated text test" : "Exact image spam test",
          duration_minutes: 0,
          delete_days: ban.delete_days || 0,
          purge_last_hour: ban.purge_last_hour === true,
        },
      ];
}

// The ban step a spam rule keeps across test and enforce modes.
/**
 * @param {RuleConfig} rule
 * @returns {RuleActionStep}
 */
export function spamRuleBan(rule) {
  return (rule.actions || []).find((action) => action.action === "ban") || (rule.actions || [])[0] || { action: "ban", purge_last_hour: true };
}

// The "then" half of a rule summary, in the bot's terms.
/**
 * @param {string} ruleId
 * @param {RuleConfig} rule
 * @param {RuleActionStep} spamBan
 */
export function ruleOutcomeFor(ruleId, rule, spamBan) {
  if (ruleId === "known_spam") return "Ban and delete the last hour of messages";
  if (spamRule(ruleId)) return `Delete the messages and ban (${banMessagesLabel(spamBan).toLowerCase()})`;
  return ruleOutcome(rule);
}

/**
 * @param {string} trigger
 * @param {string} outcome
 * @param {boolean | undefined} enabled
 * @param {boolean | undefined} dryRun
 */
export function ruleSummaryText(trigger, outcome, enabled, dryRun) {
  const state = !enabled ? " Off: the rule is ignored." : dryRun ? " Dry-run: only logs." : "";
  return `${trigger}: ${outcome}.${state}`;
}

/** @param {RuleRecord} record */
export function formatRuleSummaryFor(record) {
  const rule = record.effective || {};
  /** @type {Record<string, RuleTriggerSpec>} */
  const triggers = RULE_TRIGGERS;
  const trigger = Object.hasOwn(triggers, record.rule_id) ? triggers[record.rule_id] : undefined;
  if (trigger) {
    /** @type {Record<string, string>} */
    const shown = {};
    for (const f of trigger.fields || []) shown[f.key] = String(rule.params?.[f.key] ?? f.fallback);
    if (record.rule_id === "invite") {
      const codes = Array.isArray(rule.params?.allowlist_codes)
        ? rule.params.allowlist_codes.filter((code) => typeof code === "string")
        : [];
      shown.allowlist_codes = codes.join(", ");
    }
    const outcome = ruleOutcomeFor(record.rule_id, rule, spamRuleBan(rule));
    return ruleSummaryText(trigger.phrase(shown), outcome, rule.enabled, rule.dry_run);
  }
  return record.description || "Custom automod rule.";
}

/** @param {RuleConfig | null | undefined} rule */
export function summarizeRuleActions(rule) {
  const list = rule?.actions ?? [];
  if (!list.length) return "None";
  return list
    .map((a) => {
      const details = [];
      if (a.action === "timeout" && a.duration_minutes) details.push(`${a.duration_minutes}m`);
      if (a.action === "ban" && a.purge_last_hour) details.push("purge 1h");
      if (a.action === "ban" && a.delete_days) details.push(`delete ${a.delete_days}d`);
      if (a.reason) details.push(a.reason);
      const suffix = details.length ? ` (${details.join(", ")})` : "";
      return `Strike ${a.at ?? 1}: ${a.action}${suffix}`;
    })
    .join("; ");
}

/** @param {RuleConfig | null | undefined} rule */
export function summarizeRuleExemptions(rule) {
  if (!rule) return "None";
  const parts = [];
  const roles = canonicalIdList(rule.whitelist_roles);
  const channels = canonicalIdList(rule.whitelist_channels);
  const users = canonicalIdList(rule.whitelist_users);
  const include = canonicalIdList(rule.include_channels);
  if (roles.length) parts.push(`roles: ${roles.join(", ")}`);
  if (channels.length) parts.push(`channels: ${channels.join(", ")}`);
  if (users.length) parts.push(`users: ${users.join(", ")}`);
  if (include.length) parts.push(`only channels: ${include.join(", ")}`);
  if (rule.skip_moderators) parts.push("skip moderators");
  return parts.length ? parts.join("; ") : "None";
}
