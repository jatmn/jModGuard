// Pure event-template variable catalog, event-to-variable mapping, and gap
// explanations shared by frontend/app.js and contract/unit tests.

/**
 * @typedef {import("./api-types.d.ts").ActivityLogEventType} ActivityLogEventType
 * @typedef {import("./api-types.d.ts").CoreLogEventType} CoreLogEventType
 * @typedef {CoreLogEventType | ActivityLogEventType} LogEventType
 * @typedef {"common" | "message" | "moderation" | "cleanup" | "role" | "thread" | "member"} TemplateVariableGroup
 * @typedef {{
 *   readonly name: string,
 *   readonly group: TemplateVariableGroup,
 *   readonly meaning: string,
 *   readonly example: string,
 * }} TemplateVariableSpec
 * @typedef {TemplateVariableSpec & { readonly gap: string | null }} TemplateEventVariableSpec
 */

/** @type {readonly (readonly [TemplateVariableGroup, string])[]} */
export const TEMPLATE_VARIABLE_GROUPS = [
  ["common", "Who, where and when"],
  ["message", "Messages"],
  ["moderation", "Moderation"],
  ["cleanup", "Automod cleanup"],
  ["role", "Roles"],
  ["thread", "Threads"],
  ["member", "Member details"],
];

const EXAMPLE_USER_SNOWFLAKE = "123456789012345678";
const EXAMPLE_ACTOR_SNOWFLAKE = "123456789012345682";

/** @type {readonly (readonly [string, TemplateVariableGroup, string, string])[]} */
const RAW_TEMPLATE_VARIABLES = [
  ["user", "common", "The member's display name", "Alice"],
  ["mention", "common", "The member as an @mention (log posts never ping anyone)", "@alice"],
  ["user_id", "common", "The member's Discord ID", EXAMPLE_USER_SNOWFLAKE],
  ["username", "common", "The member's username", "alice"],
  ["guild", "common", "This server's ID", "987654321098765432"],
  ["channel", "common", "The channel it happened in", "#general"],
  ["time", "common", "When it happened, in UTC", "Nov 09, 2026 • 22:35:54 UTC"],
  ["emoji", "common", "The event's emoji, for your own wording", "an inbox tray for joins"],
  ["message_id", "message", "The message's ID", "123456789012345681"],
  ["message_url", "message", "A link to the message", "https://discord.com/channels/1/2/3"],
  ["content", "message", "The message text, automod evidence or other details", "FREE NITRO https://example.test"],
  ["before", "message", "The old value: earlier message text, nickname, username, thread name or voice channel", "Previous text"],
  ["after", "message", "The new value", "Updated text"],
  ["attachments", "message", "Files that were on the message", "none"],
  ["coverage", "message", "How complete the bot's copy of the message is", "retained snapshot"],
  ["count", "message", "How many messages were deleted", "3"],
  ["retained", "message", "How many of those the bot had a copy of", "2"],
  ["unavailable", "message", "How many the bot knows it had no copy of", "1"],
  ["unknown", "message", "How many the bot couldn't check", "0"],
  ["filtered", "message", "How many were left out by your ignore list", "0"],
  ["omitted", "message", "How many were left out of the attached transcript", "0"],
  ["details", "message", "Where to find the full list of deleted messages", "transcript attached"],
  ["actor", "moderation", "The moderator or member who did it", "Bob (mod)"],
  ["actor_id", "moderation", "That moderator's Discord ID", EXAMPLE_ACTOR_SNOWFLAKE],
  ["reason", "moderation", "The reason given", "spam"],
  ["action", "moderation", "What was done", "ban"],
  ["rule", "moderation", "The automod rule that acted", "mention_spam"],
  ["rule_id", "moderation", "That rule's ID", "mention_spam"],
  ["duration", "moderation", "How long: a timeout's length, or time spent in the server", "1d"],
  ["command", "moderation", "The custom command that ran", "example"],
  ["cleanup_action", "cleanup", "The enforcement outcome and case link, when available", "Banned · Open case"],
  ["cleanup_total", "cleanup", "The number of messages deleted", "6"],
  ["cleanup_channels", "cleanup", "How many messages were deleted from each channel", "#general 4, #media 2"],
  ["cleanup_first", "cleanup", "The earliest delete observation or failure, in UTC", "2026-11-09 22:35:49 UTC"],
  ["cleanup_last", "cleanup", "The latest delete observation or failure, in UTC", "2026-11-09 22:35:54 UTC"],
  ["cleanup_sample", "cleanup", "One short message sample, when available", "Repeated image caption"],
  ["cleanup_evidence", "cleanup", "The matched evidence hash, when available", "SHA-256 abcd…"],
  ["cleanup_failures", "cleanup", "The failure count and reasons by channel", "2 · missing permission (#media 2)"],
  ["cleanup_source_channels", "cleanup", "Comma-separated IDs of the source channels", "42,84"],
  ["added", "role", "Roles that were added", "@Member"],
  ["removed", "role", "Roles that were removed", "none"],
  ["role", "role", "The role, as a mention", "@Member"],
  ["role_id", "role", "The role's ID", "123456789012345679"],
  ["role_name", "role", "The role's name", "Member"],
  ["detail", "role", "What changed about the role", "Permissions updated"],
  ["thread", "thread", "The thread, as a link", "#discussion"],
  ["thread_id", "thread", "The thread's ID", "123456789012345680"],
  ["thread_name", "thread", "The thread's name", "Discussion"],
  ["notice", "thread", "A short note: whether a thread is new, or about a returning member's cases", "created"],
  ["archived", "thread", "Whether the thread is archived", "false"],
  ["locked", "thread", "Whether the thread is locked", "false"],
  ["auto_archive", "thread", "How long the thread stays open after going quiet", "1d"],
  ["invitable", "thread", "Whether members can invite others to the private thread", "true"],
  ["account_created", "member", "When the account was created", "Nov 01, 2026 • 10:00:00 UTC"],
  ["account_age", "member", "How old the account is", "1w 1d"],
  ["joined", "member", "When they joined the server", "Nov 08, 2026 • 22:35:54 UTC"],
  ["cases", "member", "Their earlier moderation cases", "Case #1: warning"],
  ["before_global", "member", "Their display name before the change", "Alice"],
  ["after_global", "member", "Their display name after the change", "Alice Example"],
];

// One row per variable: [name, group, meaning, example]. The examples are also the
// Templates preview's sample data, so the table and the preview always agree.
/** @type {readonly TemplateVariableSpec[]} */
export const TEMPLATE_VARIABLES = RAW_TEMPLATE_VARIABLES.map(([name, group, meaning, example]) => ({
  name,
  group,
  meaning,
  example,
}));

/** @type {readonly string[]} */
export const CLEANUP_VARIABLE_NAMES = TEMPLATE_VARIABLES
  .filter((v) => v.group === "cleanup")
  .map((v) => v.name);

// Variables each event supplies besides {guild}, {time} and {emoji}. Every variable
// in a shipped template is listed here.
/** @type {Record<LogEventType, string>} */
export const TEMPLATE_EVENT_VARIABLES = {
  member_join: "user mention user_id username account_created account_age joined",
  member_leave: "user mention user_id username account_created account_age joined duration",
  member_ban: "user mention user_id username account_created account_age actor actor_id reason",
  member_unban: "user mention user_id username account_created account_age actor actor_id reason",
  member_kick: "user mention user_id actor reason",
  message_edit: "channel mention message_id message_url before after attachments coverage",
  message_delete: "channel mention message_id message_url content attachments coverage",
  message_bulk_delete: "channel count retained unavailable unknown filtered omitted details",
  automod: "mention channel content rule action reason",
  mod_action: "user mention actor reason action",
  timeout_add: "user mention user_id actor reason duration",
  timeout_remove: "user mention user_id actor",
  plan_executed: "content actor command",
  system: "content",
  member_role_update: "user mention user_id added removed",
  role_change: "action role role_id role_name detail",
  voice_join: "user mention user_id channel",
  voice_leave: "user mention user_id channel",
  voice_move: "user mention user_id channel before",
  nickname_change: "user mention user_id before after",
  username_change: "user mention user_id before after before_global after_global",
  thread_create: "mention channel thread thread_id thread_name notice",
  thread_update: "channel before thread thread_id thread_name archived locked auto_archive invitable",
  thread_delete: "channel thread thread_id thread_name",
  automod_delete: `mention user_id channel message_id message_url content attachments coverage reason rule rule_id ${CLEANUP_VARIABLE_NAMES.join(" ")}`,
  member_rejoin: "user mention user_id notice cases",
};

// What a variable shows when the bot can't fill it in, per event: the same name can
// come from different places. These variables get the "?" mark.
const NOT_SEEN = "Shows “unavailable” if the bot didn't see the original message.";
const JOIN_UNKNOWN = "Shows “Unavailable” if the bot doesn't know when they joined.";
const BAN_AUDIT = "Shows “unavailable” if the bot can't match this in Discord's audit log. The bot needs View Audit Log.";
const NOT_IN_UPDATE = "Shows “not supplied in this update” if Discord's update left it out and the bot has no copy.";
const THREAD_PARENT = "Shows “unavailable” if Discord didn't say which channel the thread is in.";
const THREAD_STATE = "Shows “unavailable” if Discord didn't send the thread's settings.";

/** @type {Partial<Record<LogEventType, Readonly<Record<string, string>>>>} */
export const TEMPLATE_VARIABLE_GAPS = {
  member_join: { joined: JOIN_UNKNOWN },
  member_leave: { joined: JOIN_UNKNOWN, duration: JOIN_UNKNOWN },
  member_ban: {
    actor: BAN_AUDIT,
    actor_id: BAN_AUDIT,
    reason: `${BAN_AUDIT} Shows “No reason provided” if the moderator gave none.`,
  },
  member_unban: {
    actor: BAN_AUDIT,
    actor_id: BAN_AUDIT,
    reason: `${BAN_AUDIT} Shows “No reason provided” if the moderator gave none.`,
  },
  member_kick: { reason: "Stays as typed if the command that logged the kick has no reason." },
  message_edit: {
    mention: "Shows “unavailable” if the bot doesn't know who wrote the message.",
    before: "Shows “unavailable” if the bot didn't see the message before the edit.",
    after: NOT_IN_UPDATE,
    attachments: NOT_IN_UPDATE,
  },
  message_delete: { mention: NOT_SEEN, content: NOT_SEEN, attachments: NOT_SEEN },
  automod: {
    channel: "Shows “none” for rules that act on a role change rather than a message, such as the honeypot role rule.",
    content: "Empty for the honeypot role rule, which acts on a role change rather than a message.",
  },
  timeout_add: { actor: "Only filled in when a bot command gave the timeout. For a timeout given in Discord, it stays as typed." },
  timeout_remove: { actor: "Only filled in when a bot command removed the timeout. For a timeout removed in Discord, it stays as typed." },
  plan_executed: { content: "Empty when none of the command's steps sent a reply." },
  role_change: { role_name: "Shows “unavailable” if the bot didn't know a deleted role's name." },
  thread_create: {
    mention: "Shows “unavailable” if Discord didn't say who owns the thread.",
    channel: THREAD_PARENT,
  },
  thread_update: {
    channel: THREAD_PARENT,
    before: "Shows “unavailable” if the bot didn't know the thread's name before the change.",
    archived: THREAD_STATE,
    locked: THREAD_STATE,
    auto_archive: THREAD_STATE,
    invitable: THREAD_STATE,
  },
  thread_delete: {
    channel: THREAD_PARENT,
    thread_name: "Shows “unavailable” if the bot didn't know the deleted thread's name.",
  },
  automod_delete: { mention: NOT_SEEN, content: NOT_SEEN, attachments: NOT_SEEN },
  member_rejoin: {
    cases: "Empty when the bot can't list their cases yet. {notice} then says why.",
    notice: "Empty when every case is listed.",
  },
};

/**
 * @param {string} event
 * @returns {readonly TemplateEventVariableSpec[]}
 */
export function templateEventVariables(event) {
  const raw = Object.hasOwn(TEMPLATE_EVENT_VARIABLES, event)
    ? TEMPLATE_EVENT_VARIABLES[/** @type {LogEventType} */ (event)]
    : "";
  const supplied = new Set([...raw.split(" ").filter(Boolean), "guild", "time", "emoji"]);
  const gaps = Object.hasOwn(TEMPLATE_VARIABLE_GAPS, event)
    ? TEMPLATE_VARIABLE_GAPS[/** @type {LogEventType} */ (event)]
    : undefined;
  return TEMPLATE_VARIABLES
    .filter((v) => supplied.has(v.name))
    .map((v) => ({
      ...v,
      gap: gaps && Object.hasOwn(gaps, v.name) ? (gaps[v.name] ?? null) : null,
    }));
}

/** @type {readonly string[]} */
export const TEMPLATE_RENDERING_NOTES = [
  "Built-in templates show up in Discord as a card with one field per line. Your own text replaces those fields and becomes the card's main text.",
  "Edits and deletes only include the old message text if the bot saw the original message. The bot doesn't keep message history or look old messages up in Discord.",
  "Role, voice, nickname and thread events don't include message text.",
  "Times are shown in UTC, to the second.",
  "If an event doesn't have a variable, it stays in the post as typed, like {reason}, so mistakes are easy to spot.",
  "Each post's colored edge matches the event. Add {emoji} to your own text to show the event's emoji.",
  "The preview uses sample data and Discord's length limits.",
  "When the built-in wording improves, templates still using the old built-in text update once. Your own text is never changed.",
];
