/**
 * Pure automod rule drafts, canonicalization, spam-rule threshold validation,
 * plain-language summary helpers (#620, #621) and automod log samples.
 */
import { renderEmbedText } from "./template-preview.js";
import { TEMPLATE_VARIABLES } from "./template-variables.js";

export const ONBOARDING_TRAP_RULE = "onboarding_bot_trap";
export const ONBOARDING_TRAP_GUIDE = "https://github.com/jatmn/jModGuard/blob/main/docs/ONBOARDING-BOT-TRAP.md";

export const MEDIA_RULE_PRESET = "no_links_or_media";
export const CHANNEL_REPLY_DEFAULT = {
  template: "{user} No links or media are allowed in {channel}.",
  delete_after_seconds: 10,
};

/** @type {readonly string[]} */
export const CUSTOM_RULE_ACTIONS = ["delete", "log", "channel_reply", "warn", "timeout", "kick", "ban"];

/** @type {readonly (readonly [string, string])[]} */
export const CUSTOM_RULE_KINDS = [
  ["pattern", "Pattern (regex)"],
  ["word", "Word list"],
  ["channel_content", "Channel content"],
  ["everyone_attempt", "@everyone / @here attempt"],
  ["honeypot_role", "Honeypot role"],
];

/** @type {readonly (readonly ["links" | "attachments" | "gifs" | "stickers", string])[]} */
export const CHANNEL_CONTENT_FLAGS = [
  ["links", "Links"],
  ["attachments", "Attachments and images"],
  ["gifs", "GIF picker links"],
  ["stickers", "Stickers"],
];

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
 *   label: string,
 *   text?: string,
 *   empty?: string,
 *   kind?: "role" | "channel",
 *   ids?: readonly string[],
 *   mono?: boolean,
 * }} DetailRow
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
function canonicalValue(value) {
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

/**
 * Channels in both Skip channels and Only check these channels. Skip wins, so the rule never
 * checks them; the API refuses the same rules (`refuse_channel_conflicts`).
 * @param {RuleConfig} rule
 */
export function conflictingChannelIds(rule) {
  const checked = new Set(canonicalIdList(rule.include_channels));
  return canonicalIdList(rule.whitelist_channels).filter((id) => checked.has(id));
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

// The rule editors' labels for the settings in a rule's `params`, in the order they are listed.
/** @type {Map<string, string>} */
const PARAM_LABELS = new Map([
  ["kind", "Type"],
  ["preset", "Preset"],
  ["mode", "Matches"],
  ...Object.values(RULE_TRIGGERS).flatMap(({ fields = [] }) => fields.map((f) => /** @type {const} */ ([f.key, f.label]))),
  ["allowlist_codes", "Allowed invite codes"],
  ["allowlist_guilds", "Allowed servers (old setting, not used)"],
  ["pattern", "Pattern"],
  ["words", "Words"],
  ...CHANNEL_CONTENT_FLAGS,
  ["allowed_domains", "Allowed domains"],
  ["role_id", "Trap role"],
  ["join_window_minutes", "Join window (minutes)"],
  ["remove_role_ids", "Roles to remove before kicking"],
  ["cleanup_window_minutes", "Recent-message cleanup (minutes)"],
  ["channel_reply", "Channel reply"],
  ["template", "text"],
  ["delete_after_seconds", "delete after (seconds)"],
]);

// Settings that store a code word, as `key:value`.
/** @type {Map<string, string>} */
const PARAM_VALUES = new Map([
  ...CUSTOM_RULE_KINDS.map(([kind, label]) => /** @type {const} */ ([`kind:${kind}`, label])),
  [`preset:${MEDIA_RULE_PRESET}`, "No links or media"],
  ["mode:exact_image_test", "Identical images (log only)"],
  ["mode:exact_image", "Identical images"],
  ["mode:exact_text", "Identical text"],
]);

/** @param {unknown} value @returns {value is RuleParams} */
const isParamGroup = (value) => value !== null && typeof value === "object" && !Array.isArray(value);

// A setting without a value reads in parentheses, so it can't pass for a stored word such as "None".
/**
 * @param {unknown} value
 * @returns {string}
 */
function paramText(value) {
  if (Array.isArray(value)) return value.map(paramText).join(", ") || "(none)";
  if (isParamGroup(value)) return ruleParamRows(value).map((row) => `${row.label}: ${row.text}`).join("; ") || "(none)";
  if (typeof value === "boolean") return value ? "On" : "Off";
  return value === "" ? "(empty)" : String(value ?? "(not set)");
}

// A rule's stored trigger settings as labelled rows. A setting with no label above, such as a legacy
// one, is named after its key. `roleIds` are set when the value is roles, to show by name.
/**
 * @param {RuleParams | null | undefined} params
 * @returns {{ key: string, label: string, text: string, roleIds?: string[] }[]}
 */
export function ruleParamRows(params) {
  const stored = params ?? {};
  const known = [...PARAM_LABELS.keys()].filter((key) => Object.hasOwn(stored, key));
  const unknown = Object.keys(stored).filter((key) => !PARAM_LABELS.has(key)).sort();
  return [...known, ...unknown].flatMap((key) => {
    const value = stored[key];
    const name = key.replaceAll("_", " ");
    const label = key === "role_id" && stored.kind ? "Honeypot role" : (PARAM_LABELS.get(key) ?? name.charAt(0).toUpperCase() + name.slice(1));
    const group = isParamGroup(value) ? ruleParamRows(value) : [];
    if (group.length) return group.map((row) => ({ ...row, key: `${key}.${row.key}`, label: `${label}: ${row.label}` }));
    /** @type {unknown[]} */
    const ids = key === "role_id" ? [value] : key === "remove_role_ids" && Array.isArray(value) ? value : [];
    const named = ids.length > 0 && ids.every((id) => typeof id === "string" && id !== "");
    // The bot ignores a number saved as text, so “5” and 5 must not read the same.
    const quoted = typeof value === "string" && value.trim() !== "" && !Number.isNaN(Number(value));
    const word = typeof value === "string" ? PARAM_VALUES.get(`${key}:${value}`) : undefined;
    const text = word ?? (quoted ? `“${value}”` : paramText(value));
    return [{ key, label, text, ...(named ? { roleIds: ids.map(String) } : {}) }];
  });
}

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
 * @param {readonly RuleActionStep[]} actions
 * @param {number} strike
 */
function stepForStrike(actions, strike) {
  return actions.reduce(
    /** @param {RuleActionStep | null} best */
    (best, step) => ((step.at ?? 0) <= strike && (!best || (step.at ?? 0) >= (best.at ?? 0)) ? step : best),
    null,
  );
}

// Strikes start at 1, so a step at 0 first runs on strike 1.
/** @param {readonly RuleActionStep[]} actions */
function actionStrikes(actions) {
  return [...new Set(actions.map((step) => Math.max(1, step.at ?? 0)))].sort((a, b) => a - b);
}

/**
 * @param {readonly RuleActionStep[]} actions
 * @returns {RuleActionStep[]}
 */
function strikeSteps(actions) {
  return actionStrikes(actions).flatMap((at) => {
    const step = stepForStrike(actions, at);
    return step ? [{ ...step, at }] : [];
  });
}

/**
 * @param {RuleConfig} rule
 * @param {(step: RuleActionStep) => string} [name]
 * @returns {string}
 */
export function describeRuleActions(rule, name = ruleActionName) {
  return strikeSteps(rule.actions ?? []).map((step) => `Strike ${step.at}: ${name(step)}`).join(" · ") || "No actions set";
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

// The bot runs this one step for Known spam, whatever steps the rule stores (known_spam::action).
/** @type {readonly RuleActionStep[]} */
const KNOWN_SPAM_ACTIONS = [{ at: 1, action: "ban", purge_last_hour: true, reason: "Known spam message" }];

// The steps the bot can run. Custom and spam rules run every stored step; other rules run one per strike.
/**
 * @param {string} ruleId
 * @param {RuleConfig} rule
 * @returns {readonly RuleActionStep[]}
 */
export function ruleRunSteps(ruleId, rule) {
  if (ruleId === "known_spam") return KNOWN_SPAM_ACTIONS;
  const actions = rule.actions ?? [];
  return isCustomRuleId(ruleId) || spamRule(ruleId) ? actions : strikeSteps(actions);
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

// What a rule that is off or in dry-run does instead; empty for a live rule.
/**
 * @param {boolean | undefined} enabled
 * @param {boolean | undefined} dryRun
 */
export function ruleStateText(enabled, dryRun) {
  return !enabled ? "Off: the rule is ignored." : dryRun ? "Dry-run: only logs." : "";
}

/**
 * @param {string} trigger
 * @param {string} outcome
 * @param {boolean | undefined} enabled
 * @param {boolean | undefined} dryRun
 */
export function ruleSummaryText(trigger, outcome, enabled, dryRun) {
  return `${trigger}: ${outcome}. ${ruleStateText(enabled, dryRun)}`.trimEnd();
}

// Weakest first; log and channel_reply rank below all of these (action_rank in src/custom_rules.rs).
const ACTION_SEVERITY = ["delete", "warn", "timeout", "kick", "ban"];

// What the bot posts to the automod log the first time a rule acts, as event-template variables:
// one entry per report, none when it posts nothing. The wording follows execute_pending_with in
// crates/bot/src/automod.rs, and spam_actions.rs and onboarding_trap.rs beside it. A variable the
// bot leaves out is left out here too, so the preview shows it as typed, like the real post.
/**
 * @param {RuleRecord} record
 * @returns {Record<string, string>[]}
 */
export function automodLogSamples(record) {
  const rule = record.effective || {};
  const actions = rule.actions ?? [];
  const params = rule.params ?? {};
  const dry = rule.dry_run;
  if (!rule.enabled || !actions.length) return [];
  const source = { source_channel_id: "987654321098765430" };
  /** @param {readonly string[]} names */
  const samples = (names) =>
    Object.fromEntries(TEMPLATE_VARIABLES.filter((v) => names.includes(v.name)).map((v) => [v.name, v.example]));

  // Exact image spam and Repeated text report their own fixed names and reasons, not the rule's.
  if (spamRule(record.rule_id)) {
    if (!spamConfigured(record.rule_id, rule)) return [];
    const images = record.rule_id === "attachment_flood" ? Number(params.min_attachments) : 0;
    const seconds = Number(params.window_secs);
    const span = [seconds >= 60 && `${Math.floor(seconds / 60)}m`, seconds % 60 && `${seconds % 60}s`].filter(Boolean).join(" ");
    const posts = Array.from({ length: Number(params.min_channels) }, (_, i) => [`98765432109876543${i}`, `12345678901234568${i}`]);
    const name = images ? "Exact image spam" : "Repeated text";
    return [{
      ...samples(["mention", "user_id", "channel", "guild", "time"]),
      ...source,
      event: "automod",
      rule: dry ? `${name} test` : name,
      action: dry ? "log only; no punishment" : `ban Succeeded, deleted ${posts.length} messages`,
      reason: images
        ? `Verified identical image bytes: at least ${images} common distinct images across ${posts.length} channels in ${span}`
        : `Exact trimmed text across ${posts.length} channels in ${span} (minimum ${params.min_length} scalars)`,
      content: [
        images && `sha256 ${Array.from({ length: images }, (_, i) => `${i}f86d081884c7d65`.repeat(4)).join(",")}`,
        (images || dry) && posts.map(([channel, message]) => `channel ${channel}, message ${message}`).join("; "),
        !dry && posts.map(([channel, message]) => `${channel}/${message} Succeeded`).join("; "),
      ].filter(Boolean).join("; "),
    }];
  }

  // A custom rule runs all its steps on every match; a built-in one runs the step for the strike.
  const custom = isCustomRuleId(record.rule_id);
  const trap = record.rule_id === ONBOARDING_TRAP_RULE;
  const honeypot = params.kind === "honeypot_role";
  // The two role rules act on a role, so there is no message to quote.
  const message = !trap && !honeypot;
  const strike = custom ? 1 : (actionStrikes(actions)[0] ?? 1);
  const steps = custom ? actions : [stepForStrike(actions, strike) ?? { action: "log" }];
  const vars = {
    ...samples(["user", "mention", "user_id", "username", "time"]),
    ...(message ? source : {}),
    rule: rule.name || record.name || "",
    strikes: String(strike),
  };
  /** @param {RuleActionStep} step */
  const reason = (step) => renderEmbedText(step.reason || "", { ...vars, action: step.action }, Infinity);
  /** @param {string} action @param {string} text */
  const report = (action, text) => ({
    ...vars,
    ...samples(["guild", "channel"]),
    event: "automod",
    action,
    reason: text,
    content: "@everyone FREE NITRO https://discord.gg/example",
    ...(message ? {} : { channel: "none", content: "" }),
  });
  const removals = trap && Array.isArray(params.remove_role_ids) ? params.remove_role_ids.length : 0;
  const cleanup = trap ? Number(params.cleanup_window_minutes ?? 0) : 0;

  if (dry) {
    /** @param {RuleActionStep} step */
    const severity = (step) => ACTION_SEVERITY.indexOf(step.action);
    const strongest = steps.reduce((best, step) => (severity(step) > severity(best) ? step : best));
    return [report(
      `[DRY RUN] ${removals ? "would attempt to remove selected roles, then " : ""}would ${
        steps.map((step) => `${step.action}: ${step.reason || ""}`).join(", ")
      }${cleanup ? ` and would clean tracked messages from the last ${cleanup} minutes` : ""}`,
      reason(strongest),
    )];
  }
  // A custom rule's own log step posts one report of the steps before it, instead of one per step.
  const logStep = custom ? steps.find((step) => step.action === "log") : undefined;
  if (logStep) {
    const earlier = steps.slice(0, steps.indexOf(logStep));
    const reasons = earlier.filter(reason).map((step) => `${step.action}: ${reason(step)}`);
    if (reasons.length && reason(logStep)) reasons.push(`log: ${reason(logStep)}`);
    return [report(
      earlier.map((step) => `${step.action} (${honeypot && step.action === "delete" ? "skipped" : "succeeded"})`).join(", ") || "log",
      reasons.join("; ") || reason(logStep),
    )];
  }
  if (rule.log_automod === false) return [];
  return steps.map((step) =>
    report(
      step.action === "ban" && (step.purge_last_hour || step.delete_days)
        ? "ban, deleted 3 tracked messages"
        : `${removals ? `roles removed (${removals}), unconfirmed or skipped (0); ` : ""}${step.action}${cleanup ? ", tracked messages deleted (3)" : ""}`,
      reason(step),
    ),
  );
}
