/**
 * Pure Discord snowflake and ID-list parsers shared across workspace editors.
 */

const MENTIONS = { user: /^<@!?(\d+)>$/, role: /^<@&(\d+)>$/, channel: /^<#(\d+)>$/ };

/**
 * With a `kind`, a mention or link of another kind is refused.
 *
 * @param {unknown} raw
 * @param {keyof typeof MENTIONS} [kind]
 * @returns {string}
 */
export function parseSnowflake(raw, kind) {
  const text = String(raw ?? "").trim();
  if (!text) return "";
  const mention = text.match(kind ? MENTIONS[kind] : /^<(?:#|@!?|@&)(\d+)>$/);
  if (mention?.[1]) return mention[1];
  const url = kind && kind !== "channel" ? null : text.match(/discord(?:app)?\.com\/channels\/\d+\/(\d+)/i);
  if (url?.[1]) return url[1];
  return /^\d+$/.test(text) ? text : "";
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
