/**
 * Pure Discord log-embed template preview renderer and emoji-safe UTF-16
 * clipper matching `src/log_embeds.rs` (verified against
 * `crates/api/src/web/template_preview_cases.json`).
 */

/**
 * @typedef {{
 *   title: string,
 *   color: number,
 *   removal_color?: number | null,
 *   action_colors?: Record<string, number> | null,
 * }} EmbedStyle
 * @typedef {{
 *   title?: string | null,
 *   actions?: Record<string, string> | null,
 *   labels?: Record<string, string> | null,
 * }} PreviewEmojiMap
 * @typedef {{
 *   shipped?: string | null,
 *   embed_style?: EmbedStyle | null,
 *   preview_emoji?: PreviewEmojiMap | null,
 * }} TemplatePreviewRecord
 * @typedef {{
 *   title: string,
 *   color: number,
 *   description: string,
 *   fields: { name: string, value: string }[],
 * }} RenderedEmbedPreview
 */

// Joiners, presentation selectors and modifiers that continue an emoji sequence.
/** @param {string | undefined} ch */
export function continuesEmojiSequence(ch) {
  if (!ch) return false;
  const cp = ch.codePointAt(0);
  if (cp === undefined) return false;
  return (
    cp === 0x200d ||
    cp === 0xfe0e ||
    cp === 0xfe0f ||
    cp === 0x20e3 ||
    (cp >= 0x1f3fb && cp <= 0x1f3ff) ||
    (cp >= 0xe0020 && cp <= 0xe007f)
  );
}

// Same UTF-16 budget and substitution order as the shared log renderer. Like
// the bot, a cut never splits an emoji sequence.
/**
 * @param {string} text
 * @param {number} limit
 * @returns {string}
 */
export function clipEmbedText(text, limit) {
  if (limit <= 0) return "";
  if (text.length <= limit) return text;
  const chars = Array.from(text);
  let end = 0;
  let units = 0;
  while (end < chars.length) {
    const ch = chars[end];
    if (ch === undefined || units + ch.length >= limit) break;
    units += ch.length;
    end++;
  }
  while (end > 0 && (continuesEmojiSequence(chars[end]) || chars[end - 1] === "\u200d")) end--;
  return chars.slice(0, end).join("") + "…";
}

/**
 * @param {string} template
 * @param {Record<string, string>} vars
 * @param {number} limit
 * @returns {string}
 */
export function renderEmbedText(template, vars, limit) {
  let out = "";
  for (let pos = 0; pos < template.length;) {
    const close = template.indexOf("}", pos);
    const end = close === -1 ? template.length : close + 1;
    const chunk = template.slice(pos, end);
    pos = end;
    const start = close !== -1 ? chunk.lastIndexOf("{") : -1;
    const key = start >= 0 ? chunk.slice(start + 1, -1) : "";
    const value = Object.hasOwn(vars, key) ? vars[key] : undefined;
    for (const text of value === undefined ? [chunk] : [chunk.slice(0, start), value]) {
      for (const ch of text) {
        if (out.length + ch.length > limit) {
          if (limit <= 0) return "";
          // Rust pops the last scalar only when the budget is exhausted.
          if (out.length === limit) out = Array.from(out).slice(0, -1).join("");
          return out + "…";
        }
        out += ch;
      }
    }
  }
  return out;
}

// Discord preview: the bot's map emoji arrive from the API in record.preview_emoji.
/**
 * @param {TemplatePreviewRecord} record
 * @param {string} template
 * @param {Record<string, string>} vars
 * @returns {RenderedEmbedPreview}
 */
export function templateEmbedPreview(record, template, vars) {
  const style = record.embed_style || { title: "Log event", color: 0xffb347 };
  const emoji = record.preview_emoji || {};
  const action = (vars.action || "").trim().toLowerCase();
  const actionColors = style.action_colors || {};
  const color =
    style.removal_color && vars.removed && vars.removed !== "none"
      ? style.removal_color
      : (Object.hasOwn(actionColors, action) ? actionColors[action] : undefined) ?? style.color;
  const actionEmojiMap = emoji.actions || {};
  const titleEmoji = (Object.hasOwn(actionEmojiMap, action) ? actionEmojiMap[action] : null) || emoji.title;
  const shipped = template === record.shipped;
  const title = clipEmbedText(shipped && titleEmoji ? `${titleEmoji} ${style.title}` : style.title, 256);
  let left = 6000 - title.length;
  /** @type {{ name: string, value: string }[]} */
  const fields = [];
  let description = "";
  if (shipped) {
    const labelEmojiMap = emoji.labels || {};
    for (const line of template.split("\n").slice(1)) {
      const match = line.match(/^\*\*(.*?):\*\* (.*)$/);
      if (!match || fields.length === 25 || left < 2) continue;
      const rawLabel = match[1] ?? "";
      const rawValue = match[2] ?? "";
      const labelEmoji = Object.hasOwn(labelEmojiMap, rawLabel) ? labelEmojiMap[rawLabel] : null;
      const name = clipEmbedText(labelEmoji ? `${labelEmoji} ${rawLabel}` : rawLabel, Math.min(256, left - 1));
      left -= name.length;
      const value = clipEmbedText(renderEmbedText(rawValue, vars, 1024) || "—", Math.min(1024, left));
      left -= value.length;
      fields.push({ name, value });
    }
  } else {
    // Custom wording opts in with {emoji}; values supplied by the caller win.
    const opted =
      template.includes("{emoji}") && titleEmoji && !Object.hasOwn(vars, "emoji")
        ? { ...vars, emoji: titleEmoji }
        : vars;
    description = renderEmbedText(template, opted, Math.min(4096, left));
  }
  return { title, color, description, fields };
}
