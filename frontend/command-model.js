/**
 * Pure command behavior metadata, validation, action-plan step projection,
 * and plain-language command summary helpers (#623).
 */
import { canonicalValue } from "./rule-model.js";

/**
 * @typedef {import("./api-types.d.ts").BuiltinCommandBehaviorKind} BuiltinCommandBehaviorKind
 * @typedef {import("./api-types.d.ts").CommandBehaviorWire} CommandBehaviorWire
 * @typedef {import("./api-types.d.ts").CommandDefWire} CommandDefWire
 * @typedef {import("./api-types.d.ts").PlanStepType} PlanStepType
 * @typedef {import("./api-types.d.ts").PlanStepWire} PlanStepWire
 * @typedef {{ key: string, type: "text", label: string, hint?: string }} CommandTextFieldSpec
 * @typedef {{ key: string, type: "days", label: string, hint?: string }} CommandDaysFieldSpec
 * @typedef {{ key: string, type: "number", label: string, unit: string, min: number, max: number, hint?: string }} CommandNumberFieldSpec
 * @typedef {{ key: string, type: "choice", label: string, options: readonly string[], unlisted: string, hint?: string }} CommandChoiceFieldSpec
 * @typedef {CommandTextFieldSpec | CommandDaysFieldSpec | CommandNumberFieldSpec | CommandChoiceFieldSpec} CommandBehaviorFieldSpec
 * @typedef {{ does: string, fields?: readonly CommandBehaviorFieldSpec[] }} CommandBehaviorSpec
 * @typedef {{
 *   type?: PlanStepType | (string & {}),
 *   template?: string,
 *   event?: string,
 *   role_id?: string,
 *   minutes?: number,
 *   delete_days?: number,
 *   emoji?: string,
 *   secs?: number,
 *   [key: string]: unknown,
 * }} PlanStep
 * @typedef {CommandBehaviorWire | {
 *   kind?: string,
 *   params?: { steps?: readonly PlanStep[], delete_days?: number, [key: string]: unknown } | null,
 * }} CommandBehavior
 * @typedef {{
 *   [K in Exclude<keyof CommandDefWire, "cooldown_secs" | "roles" | "grant_roles" | "channels" | "behavior">]?: CommandDefWire[K]
 * } & {
 *   cooldown_secs?: unknown,
 *   roles?: readonly unknown[],
 *   grant_roles?: readonly unknown[],
 *   channels?: readonly unknown[],
 *   behavior?: CommandBehavior | null,
 * }} CommandFormData
 * @typedef {{ roles: readonly { id: string, name: string }[] }} CommandNameDirectory
 */

// What each command behavior does and the settings it takes (#623), keyed by the
// saved `behavior.kind` (src/types.rs Behavior). `does` starts the live summary;
// each field edits one of the behavior's own params, so no JSON is needed.
/** @type {CommandTextFieldSpec} */
export const COMMAND_REASON = {
  key: "default_reason",
  type: "text",
  label: "Default reason",
  hint: "Used when the moderator gives none.",
};

// The saved action runs only when the command gets no arguments at all (run_rule,
// run_template and run_logchannel in crates/bot), and every other subcommand needs
// a rule or event argument, so `list` is the only default that can run. A saved
// value outside `options` is still shown and kept: empty shows as Not set, any
// other value is marked with `unlisted`.
/** @type {CommandChoiceFieldSpec} */
export const COMMAND_SUBCOMMAND = {
  key: "action",
  type: "choice",
  label: "Default subcommand",
  hint: "Runs when the command is used with no arguments. Other subcommands must be typed.",
  options: ["list"],
  unlisted: "fails without arguments",
};

/** @type {Record<BuiltinCommandBehaviorKind, CommandBehaviorSpec>} */
export const COMMAND_BEHAVIORS = {
  ban: { does: "bans the target", fields: [COMMAND_REASON, { key: "delete_days", type: "days", label: "Delete messages" }] },
  softban: { does: "bans the target, deletes their last day of messages, then unbans", fields: [COMMAND_REASON] },
  unban: { does: "unbans the target", fields: [COMMAND_REASON] },
  kick: { does: "kicks the target", fields: [COMMAND_REASON] },
  warn: { does: "warns the target", fields: [COMMAND_REASON] },
  timeout: {
    does: "times out the target",
    fields: [{ key: "default_minutes", type: "number", label: "Default length", unit: "min", min: 0, max: 40320, hint: "Used when no minutes are given. 0 removes a timeout." }],
  },
  purge: { does: "deletes recent messages", fields: [{ key: "default_count", type: "number", label: "Default count", unit: "messages", min: 1, max: 100 }] },
  slowmode: { does: "sets this channel's slowmode", fields: [{ key: "default_seconds", type: "number", label: "Default slowmode", unit: "s", min: 0, max: 21600 }] },
  rule: { does: "manages Automod rules", fields: [COMMAND_SUBCOMMAND] },
  template: { does: "manages log templates", fields: [COMMAND_SUBCOMMAND] },
  logchannel: { does: "manages log channels", fields: [COMMAND_SUBCOMMAND] },
  warns: { does: "lists the target's warnings" },
  warn_clear: { does: "clears the target's warnings" },
  user_info: { does: "shows a member's profile, warnings and recent cases" },
  banlist: { does: "lists recent bans" },
  voice: { does: "reports which voice channel a user is in" },
  say: { does: "posts a message as the bot" },
  setname: { does: "sets the bot's nickname" },
  set_prefix: { does: "changes the command prefix" },
  help: { does: "lists commands" },
  about: { does: "shows bot info" },
  stats: { does: "shows server counts, release state and container use" },
  testregex: { does: "tests a regex against a sample" },
};

/** @type {Record<string, string>} */
export const COMMAND_PERMISSIONS = {
  everyone: "Everyone",
  mod: "Mods and up",
  admin: "Admins and up",
  owner: "Bot owner only",
};

// Action plan steps (PlanStep): the label in the step picker and the summary phrase.
/** @type {Record<PlanStepType, string>} */
export const PLAN_STEP_LABELS = {
  reply: "Reply",
  dm: "Send DM",
  log: "Log",
  add_role: "Add role",
  remove_role: "Remove role",
  timeout: "Timeout",
  kick: "Kick",
  ban: "Ban",
  delete_command_message: "Delete command message",
  react: "React",
  wait: "Wait",
};

export const STEP_TIMEOUT_MAX = 40320;

// Common reactions offered first; "Other…" takes any Unicode emoji (the bot reacts with
// Unicode only). None are from the bot's log emoji map, which the WebUI never copies.
/** @type {readonly [string, ...string[]]} */
export const REACT_EMOJI = ["👍", "👋", "🎉", "❤️", "👀", "🙏", "😂", "🔥", "💯", "👏"];

/**
 * @param {unknown} value
 * @param {number} min
 * @param {number} max
 * @returns {value is number}
 */
export function wholeIn(value, min, max) {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= min && value <= max;
}

/** @param {number} days */
export function daysText(days) {
  return `${days} day${days === 1 ? "" : "s"}`;
}

/** @param {number} days */
export function deleteDaysLabel(days) {
  return days ? `Delete ${daysText(days)}` : "Keep messages";
}

/** @param {unknown} event */
export function logEventLabel(event) {
  return String(event).replaceAll("_", " ").replace(/^./, (c) => c.toUpperCase());
}

/** @param {readonly string[]} parts */
export function joinPhrases(parts) {
  return parts.length > 1 ? `${parts.slice(0, -1).join(", ")} and ${parts.at(-1)}` : parts[0] || "";
}

/** @param {unknown} text */
export function quoted(text) {
  const value = String(text ?? "").trim();
  return value ? `“${value}”` : "…";
}

/**
 * @param {unknown} value
 * @param {string} [unit]
 */
export function countShown(value, unit = "") {
  return typeof value === "number" && Number.isSafeInteger(value) ? `${value}${unit}` : "…";
}

/**
 * @param {unknown} id
 * @param {CommandNameDirectory} names
 */
export function roleShown(id, names) {
  if (!id) return "a role (none yet)";
  const role = names.roles.find((r) => r.id === String(id));
  return role ? `@${role.name}` : `role ${id}`;
}

/** @param {unknown} raw */
export function numberValue(raw) {
  const text = String(raw ?? "").trim();
  return text === "" ? NaN : Number(text);
}

/** @param {unknown} step */
export function summarizePlanStep(step) {
  if (!step || typeof step !== "object") return "step";
  const record = /** @type {Record<string, unknown>} */ (step);
  const type = String(record.type || "step");
  const canonical = /** @type {Record<string, unknown>} */ (canonicalValue(record));
  const details = Object.entries(canonical)
    .filter(([k, v]) => k !== "type" && v != null && v !== "")
    .map(([k, v]) => `${k}=${typeof v === "object" ? JSON.stringify(v) : v}`);
  return details.length ? `${type}(${details.join(", ")})` : type;
}

/** @param {{ behavior?: CommandBehavior | null } | null | undefined} def */
export function summarizeCommandBehavior(def) {
  const behavior = def?.behavior;
  if (!behavior || typeof behavior !== "object") return "Default";
  const kind = String(behavior.kind || "custom");
  const rawParams = "params" in behavior ? behavior.params : undefined;
  const params = rawParams && typeof rawParams === "object" ? /** @type {Record<string, unknown>} */ (rawParams) : {};
  if (kind === "plan") {
    const steps = Array.isArray(params.steps) ? params.steps : [];
    if (!steps.length) return "plan (0 steps)";
    return `plan (${steps.length}): ${steps.map(summarizePlanStep).join("; ")}`;
  }
  const canonical = /** @type {Record<string, unknown>} */ (canonicalValue(params));
  const entries = Object.entries(canonical).filter(([, v]) => v != null && v !== "");
  return entries.length ? `${kind} (${entries.map(([k, v]) => `${k}=${typeof v === "object" ? JSON.stringify(v) : v}`).join(", ")})` : kind;
}

/**
 * @param {PlanStep} step
 * @param {CommandNameDirectory} names
 */
export function planStepPhrase(step, names) {
  switch (step.type) {
    case "reply": return `replies ${quoted(step.template)}`;
    case "dm": return `DMs ${quoted(step.template)}`;
    case "log": return `logs ${step.event ? logEventLabel(step.event) : "an event"}`;
    case "add_role": return `gives ${roleShown(step.role_id, names)}`;
    case "remove_role": return `removes ${roleShown(step.role_id, names)}`;
    case "timeout": return `times out the target for ${countShown(step.minutes, " min")}`;
    case "kick": return "kicks the target";
    case "ban": return step.delete_days ? `bans the target (deleting ${daysText(step.delete_days)} of messages)` : "bans the target";
    case "delete_command_message": return "deletes the command message";
    case "react": return `reacts ${String(step.emoji || "").trim() || "…"}`;
    case "wait": return `waits ${countShown(step.secs, "s")}`;
    default: return `runs ${step.type || "an unknown step"}`;
  }
}

/**
 * @param {CommandFormData} data
 * @param {CommandNameDirectory} names
 * @returns {string[]}
 */
export function commandDoesParts(data, names) {
  const behavior = data.behavior || {};
  const rawParams = "params" in behavior ? behavior.params : undefined;
  const params = rawParams && typeof rawParams === "object"
    ? /** @type {{ steps?: readonly PlanStep[], delete_days?: number, [key: string]: unknown }} */ (rawParams)
    : {};
  if (behavior.kind === "plan") return (params.steps || []).map((step) => planStepPhrase(step, names));
  const kind = behavior.kind || "";
  /** @type {Record<string, CommandBehaviorSpec>} */
  const behaviors = COMMAND_BEHAVIORS;
  const spec = Object.hasOwn(behaviors, kind) ? behaviors[kind] : undefined;
  if (!spec) return [`runs the ${behavior.kind || "unknown"} behavior`];
  if (behavior.kind === "ban" && params.delete_days) return [spec.does, `deletes ${daysText(params.delete_days)} of messages`];
  const number = (spec.fields || []).find((f) => f.type === "number");
  if (number) return [`${spec.does} (default ${countShown(params[number.key], number.unit === "s" ? "s" : ` ${number.unit}`)})`];
  const choice = spec.fields?.[0];
  if (choice?.type === "choice") {
    const value = params[choice.key];
    const stale = value && !choice.options.includes(String(value)) ? `, which ${choice.unlisted}` : "";
    return [`${spec.does} (default: ${value || "…"}${stale})`];
  }
  return [spec.does];
}

// One sentence for the whole command, e.g. "!ban <user> [reason]: bans the target, deletes
// 1 day of messages and replies “Banned {target}”. Mods and up, 5s cooldown."
/**
 * @param {CommandFormData} data
 * @param {CommandNameDirectory} names
 * @param {string} [prefix]
 */
export function commandSummaryText(data, names, prefix = "!") {
  const call = String(data.usage || "").trim() || `${prefix}${String(data.name || "").trim().toLowerCase() || "…"}`;
  const parts = commandDoesParts(data, names);
  if (String(data.response || "").trim()) parts.push(`replies ${quoted(data.response)}`);
  const permKey = data.permission || "";
  const permLabel = (Object.hasOwn(COMMAND_PERMISSIONS, permKey) ? COMMAND_PERMISSIONS[permKey] : undefined) || data.permission || "Everyone";
  const who = [permLabel];
  const roles = data.roles || [];
  const grantRoles = data.grant_roles || [];
  const channels = data.channels || [];
  const grants = grantRoles.length;
  if (grants && (data.permission === "mod" || data.permission === "admin")) {
    who[0] += ` or ${grants === 1 ? "1 allowed role" : `one of ${grants} allowed roles`}`;
  }
  if (roles.length) who.push(`with ${roles.length === 1 ? "1 chosen role" : `one of ${roles.length} roles`}`);
  if (channels.length) who.push(`in ${channels.length === 1 ? "1 channel" : `${channels.length} channels`}`);
  const cooldown = Number(data.cooldown_secs);
  if (cooldown > 0) who.push(`${countShown(cooldown, "s")} cooldown`);
  const logs = data.log_event ? ` Logs ${logEventLabel(data.log_event)}.` : "";
  const off = data.enabled ? "" : " Off: the bot replies that it is disabled.";
  return `${call}: ${parts.length ? joinPhrases(parts) : "does nothing yet"}. ${who.join(", ")}.${logs}${off}`;
}

// The first thing Save must refuse, or null. Numbers are checked here so a typo
// stops the save with a message instead of being clamped or sent as-is.
/**
 * @param {CommandFormData} data
 * @returns {string | null}
 */
export function commandFormError(data) {
  if (!wholeIn(data.cooldown_secs, 0, Number.MAX_SAFE_INTEGER)) return "Cooldown must be a whole number of seconds.";
  const behavior = data.behavior || {};
  const rawParams = "params" in behavior ? behavior.params : undefined;
  const params = rawParams && typeof rawParams === "object"
    ? /** @type {{ steps?: readonly PlanStep[], [key: string]: unknown }} */ (rawParams)
    : {};
  const kind = behavior.kind || "";
  /** @type {Record<string, CommandBehaviorSpec>} */
  const behaviors = COMMAND_BEHAVIORS;
  const spec = Object.hasOwn(behaviors, kind) ? behaviors[kind] : undefined;
  for (const f of spec?.fields || []) {
    if (f.type === "number" && !wholeIn(params[f.key], f.min, f.max)) {
      return `${f.label} must be a whole number from ${f.min} to ${f.max}.`;
    }
  }
  if (behavior.kind !== "plan") return null;
  for (const [i, step] of (params.steps || []).entries()) {
    const n = `Step ${i + 1}`;
    if ((step.type === "add_role" || step.type === "remove_role") && !step.role_id) return `${n}: choose a role.`;
    if (step.type === "timeout" && !wholeIn(step.minutes, 1, STEP_TIMEOUT_MAX)) return `${n}: timeout must be 1 to ${STEP_TIMEOUT_MAX} minutes.`;
    if (step.type === "wait" && !wholeIn(step.secs, 1, Number.MAX_SAFE_INTEGER)) return `${n}: wait must be a whole number of seconds, at least 1.`;
    if (step.type === "react" && !String(step.emoji || "").trim()) return `${n}: choose an emoji.`;
    if (step.type === "log" && !step.event) return `${n}: choose a log event.`;
  }
  return null;
}

// The fields a step of this type saves. Shared values carry over when the type changes.
/**
 * @param {string} type
 * @param {PlanStep} prev
 * @returns {PlanStep}
 */
export function planStepFor(type, prev) {
  const template = typeof prev.template === "string" ? prev.template : "";
  switch (type) {
    case "reply":
    case "dm": return { type, template };
    case "log": return { type, event: prev.event || "plan_executed", template };
    case "add_role":
    case "remove_role": return { type, role_id: prev.role_id || "" };
    case "timeout": return { type, minutes: wholeIn(prev.minutes, 1, STEP_TIMEOUT_MAX) ? prev.minutes : 60 };
    case "ban": return { type, delete_days: prev.delete_days || 0 };
    case "react": return { type, emoji: prev.emoji || REACT_EMOJI[0] };
    case "wait": return { type, secs: wholeIn(prev.secs, 1, Number.MAX_SAFE_INTEGER) ? prev.secs : 5 };
    default: return { type };
  }
}
