/**
 * Pure Discord snowflake and ID-list parsers shared across workspace editors.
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

/**
 * @param {unknown} raw
 * @param {"user" | "channel" | string} kind
 * @returns {string}
 */
export function parseLogFilterId(raw, kind) {
  const value = String(raw ?? "").trim();
  const match = kind === "user" ? value.match(/^<@!?(\d+)>$/) : value.match(/^<#(\d+)>$/);
  const url =
    kind === "channel"
      ? value.match(/^https?:\/\/(?:canary\.|ptb\.)?discord(?:app)?\.com\/channels\/\d+\/(\d+)\/?$/i)
      : null;
  const id = match?.[1] || url?.[1] || (/^\d+$/.test(value) ? value : "");
  return id && /[1-9]/.test(id) ? id : "";
}
