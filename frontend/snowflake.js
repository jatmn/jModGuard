/**
 * Pure Discord snowflake parser shared across workspace editors.
 */

const MENTIONS = { user: /^<@!?(\d+)>$/, role: /^<@&(\d+)>$/, channel: /^<#(\d+)>$/ };
// A link to a message in the channel names the channel too.
const CHANNEL_LINK = /^(?:https?:\/\/)?(?:(?:www|canary|ptb)\.)?discord(?:app)?\.com\/channels\/\d+\/(\d+)(?:\/\d+)?\/?$/i;

/**
 * With a `kind`, a mention or link of another kind is refused. So is an ID of only zeros.
 *
 * @param {unknown} raw
 * @param {keyof typeof MENTIONS} [kind]
 * @returns {string}
 */
export function parseSnowflake(raw, kind) {
  const text = String(raw ?? "").trim();
  if (!text) return "";
  const mention = text.match(kind ? MENTIONS[kind] : /^<(?:#|@!?|@&)(\d+)>$/);
  const url = kind && kind !== "channel" ? null : text.match(CHANNEL_LINK);
  const id = mention?.[1] || url?.[1] || text;
  return /^0*[1-9]\d*$/.test(id) ? id : "";
}
