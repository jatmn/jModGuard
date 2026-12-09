/**
 * Pure, linear-time Discord-flavored Markdown preview renderer.
 * Accepts a `createElement` (`h`) callback so React escapes all text before
 * DOM output while keeping the parser zero-dependency and directly importable
 * in Node tests without a browser or DOM runtime.
 */

/**
 * @typedef {(type: string, props?: Record<string, unknown> | null, ...children: unknown[]) => unknown} ElementFactory
 */

// Render only fixed elements and text children so React escapes text before DOM output.
/**
 * @param {string} text
 * @param {ElementFactory} h
 * @param {number} [depth]
 * @returns {unknown[]}
 */
export function previewInline(text, h, depth = 0) {
  if (depth >= 20) return [text];
  /** @type {unknown[]} */
  const out = [];
  let plain = "";
  const flushPlain = () => {
    if (plain) {
      out.push(plain);
      plain = "";
    }
  };
  // A code opener runs to the end of its backtick run, and its closer is the
  // next run with at least that many ticks. Index every run once, right to
  // left, so unmatched ticks do not rescan the rest of the text.
  /** @type {Map<number, [number, number]> | undefined} */
  let codeSpans;
  /** @param {number} start */
  const codeSpan = (start) => {
    if (!codeSpans) {
      codeSpans = new Map();
      /** @type {number[]} */
      const next = [];
      for (let end = text.length; end > 0;) {
        if (text[end - 1] !== "`") {
          end--;
          continue;
        }
        let run = end - 1;
        while (run > 0 && text[run - 1] === "`") run--;
        for (let i = run; i < end; i++) codeSpans.set(i, [end - i, next[end - i] ?? -1]);
        for (let ticks = 1; ticks <= end - run; ticks++) next[ticks] = run;
        end = run;
      }
    }
    return codeSpans.get(start) ?? [1, -1];
  };
  // Like Discord, italics skip a nested bold or underline pair, and an emphasis
  // closer must end its delimiter run, so `*a **b** c*` and `**a *b***` nest.
  /**
   * @param {string} marker
   * @param {number} start
   * @param {boolean} [skipCode]
   */
  const closing = (marker, start, skipCode = false) => {
    const emphasis = skipCode && ["*", "_", "**", "__"].includes(marker);
    for (let i = start; i < text.length; i++) {
      if (text[i] === "\\") {
        i++;
        continue;
      }
      if (skipCode && text[i] === "`") {
        const [ticks, end] = codeSpan(i);
        if (end >= 0) {
          i = end + ticks - 1;
          continue;
        }
      }
      if (i > start && emphasis && marker.length === 1 && text.startsWith(marker + marker, i)) {
        i++;
        continue;
      }
      if (text.startsWith(marker, i) && (i === start || !emphasis || text[i + marker.length] !== marker[0])) return i;
    }
    return -1;
  };
  // Bracket queries advance monotonically. Reuse the next label closer,
  // including a failed search, until the caller passes it.
  /** @type {number | undefined} */
  let labelEnd;
  /** @type {Map<number, number> | undefined} */
  let linkEnds;
  /** @param {number} start */
  const linkEnd = (start) => {
    if (!linkEnds) {
      linkEnds = new Map();
      /** @type {number[]} */
      const open = [];
      // Match destination parentheses once, with the same escape and balance
      // rules as the forward scan. An unmatched outer '(' can contain a
      // matched inner link, so a failed outer search cannot skip the suffix.
      for (let i = start; i < text.length; i++) {
        if (text[i] === "\\") {
          i++;
          continue;
        }
        if (text[i] === "(") open.push(i);
        if (text[i] === ")" && open.length) {
          const opener = open.pop();
          if (opener !== undefined) linkEnds.set(opener, i);
        }
      }
    }
    return linkEnds.get(start) ?? -1;
  };
  /** @type {readonly (readonly [string, string])[]} */
  const emphasisMarkers = [
    ["***", "strong"],
    ["**", "strong"],
    ["__", "u"],
    ["~~", "s"],
    ["||", "details"],
    ["*", "em"],
    ["_", "em"],
  ];
  for (let i = 0; i < text.length;) {
    const key = i;
    const ch = text[i];
    if (ch === "\\" && /[\\`*_{}[\]()#+\-.!>~|]/.test(text[i + 1] || "")) {
      plain += text[i + 1] ?? "";
      i += 2;
      continue;
    }
    if (ch === "`") {
      const [ticks, end] = codeSpan(i);
      if (end >= 0) {
        flushPlain();
        out.push(h("code", { key }, text.slice(i + ticks, end)));
        i = end + ticks;
        continue;
      }
    }
    if (ch === "[") {
      if (labelEnd === undefined || (labelEnd >= 0 && labelEnd < i + 1)) labelEnd = closing("](", i + 1);
      if (labelEnd >= 0) {
        const end = linkEnd(labelEnd + 1);
        if (end >= 0) {
          const url = text.slice(labelEnd + 2, end).replace(/\\([()])/g, "$1");
          if (/^https?:\/\/[^\s<>\\]+$/i.test(url)) {
            flushPlain();
            out.push(
              h(
                "a",
                { key, href: url, target: "_blank", rel: "noreferrer noopener" },
                previewInline(text.slice(i + 1, labelEnd), h, depth + 1),
              ),
            );
            i = end + 1;
            continue;
          }
          // An unsafe target stays literal, including any Markdown within it.
          plain += text.slice(i, end + 1);
          i = end + 1;
          continue;
        }
      }
    }
    let matched = false;
    if (ch === "*" || ch === "_" || ch === "~" || ch === "|") {
      for (const [marker, tag] of emphasisMarkers) {
        if (!text.startsWith(marker, i)) continue;
        const end = closing(marker, i + marker.length, true);
        if (end <= i + marker.length) continue;
        /** @type {unknown} */
        let children = previewInline(text.slice(i + marker.length, end), h, depth + 1);
        if (marker === "***") children = h("em", {}, children);
        flushPlain();
        out.push(
          marker === "||"
            ? h(tag, { key, className: "preview-spoiler" }, h("summary", {}, "Spoiler"), children)
            : h(tag, { key }, children),
        );
        i = end + marker.length;
        matched = true;
        break;
      }
    }
    if (!matched) {
      plain += ch ?? "";
      i++;
    }
  }
  flushPlain();
  return out;
}

/**
 * @param {string} text
 * @param {ElementFactory} h
 * @param {number} [depth]
 * @returns {unknown[]}
 */
export function previewMarkdown(text, h, depth = 0) {
  if (depth >= 20) return [text];
  const lines = text.replace(/\r\n?/g, "\n").split("\n");
  /** @type {unknown[]} */
  const out = [];
  /** @param {string} line */
  const listItem = (line) => line.match(/^( *)([-*]|\d+\.) (.*)$/);
  for (let i = 0; i < lines.length;) {
    const key = i;
    const line = lines[i] ?? "";
    const fence = line.match(/^(`{3,})([^`]*)$/);
    if (fence) {
      const ticks = fence[1] ?? "```";
      const code = [];
      i++;
      const closer = new RegExp("^`{" + ticks.length + ",}\\s*$");
      while (i < lines.length) {
        const nextLine = lines[i] ?? "";
        if (closer.test(nextLine)) break;
        code.push(nextLine);
        i++;
      }
      if (i < lines.length) i++;
      out.push(h("pre", { key }, h("code", {}, code.join("\n"))));
      continue;
    }
    if (line.startsWith(">>> ")) {
      const quoted = [line.slice(4), ...lines.slice(i + 1)].join("\n");
      out.push(h("blockquote", { key }, previewMarkdown(quoted, h, depth + 1)));
      break;
    }
    if (line.startsWith("> ")) {
      const quoted = [];
      while (i < lines.length) {
        const nextLine = lines[i] ?? "";
        if (!nextLine.startsWith("> ")) break;
        quoted.push(nextLine.slice(2));
        i++;
      }
      out.push(h("blockquote", { key }, previewMarkdown(quoted.join("\n"), h, depth + 1)));
      continue;
    }
    const item = listItem(line);
    if (item) {
      const marker = item[2] ?? "-";
      const ordered = marker.endsWith(".");
      const indent = (item[1] ?? "").length;
      const items = [];
      while (i < lines.length) {
        const next = listItem(lines[i] ?? "");
        const nextMarker = next?.[2] ?? "";
        if (!next || (next[1] ?? "").length !== indent || nextMarker.endsWith(".") !== ordered) break;
        const body = [next[3] ?? ""];
        const itemKey = i++;
        const childIndent = " ".repeat(indent + 2);
        while (i < lines.length) {
          const contLine = lines[i] ?? "";
          if (!contLine.startsWith(childIndent)) break;
          body.push(contLine.slice(indent + 2));
          i++;
        }
        items.push(h("li", { key: itemKey }, previewMarkdown(body.join("\n"), h, depth + 1)));
      }
      out.push(
        h(
          ordered ? "ol" : "ul",
          { key, ...(ordered ? { start: Number.parseInt(marker, 10) } : {}) },
          items,
        ),
      );
      continue;
    }
    const heading = line.match(/^(#{1,3}|-#) (.*)$/);
    const headingTag = heading?.[1];
    out.push(
      h(
        headingTag ? (headingTag === "-#" ? "small" : "h" + headingTag.length) : "div",
        { key },
        line === "" ? h("br") : previewInline(heading ? (heading[2] ?? "") : line, h),
      ),
    );
    i++;
  }
  return out;
}
