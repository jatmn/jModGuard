/**
 * Pure Discord snowflake parser shared across workspace editors.
 */

const MENTIONS = { user: /^<@!?(\d+)>$/, role: /^<@&(\d+)>$/, channel: /^<#(\d+)>$/ };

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
  const url = kind && kind !== "channel" ? null : text.match(/discord(?:app)?\.com\/channels\/\d+\/(\d+)/i);
  const id = mention?.[1] || url?.[1] || text;
  return /^0*[1-9]\d*$/.test(id) ? id : "";
}
