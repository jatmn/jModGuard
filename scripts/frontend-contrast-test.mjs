import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";

const controls = readFileSync(new URL("../frontend/controls.css", import.meta.url), "utf8");
const css = readFileSync(new URL("../frontend/style.css", import.meta.url), "utf8");

function tokens(selector, source = css) {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const block = source.match(new RegExp(`${escaped}\\s*\\{([^}]+)\\}`));
  assert.ok(block, `missing ${selector} theme tokens`);
  return Object.fromEntries([...block[1].matchAll(/(--[\w-]+):\s*(#[\da-fA-F]{6})/g)]
    .map(([, name, color]) => [name, color]));
}

function luminance(hex) {
  const channels = hex.slice(1).match(/../g).map((value) => parseInt(value, 16) / 255);
  return channels.map((channel) => channel <= 0.04045
    ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4)
    .reduce((sum, channel, index) => sum + channel * [0.2126, 0.7152, 0.0722][index], 0);
}

function contrast(first, second) {
  const [low, high] = [luminance(first), luminance(second)].sort((a, b) => a - b);
  return (high + 0.05) / (low + 0.05);
}

// sRGB hex <-> OKLab, matching color-mix(in oklab, ...) for soft alerts.
const linear = (c) => c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
const gamma = (c) => c <= 0.0031308 ? 12.92 * c : 1.055 * c ** (1 / 2.4) - 0.055;
function oklab(hex) {
  const [r, g, b] = hex.slice(1).match(/../g).map((value) => linear(parseInt(value, 16) / 255));
  const l = Math.cbrt(0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b);
  const m = Math.cbrt(0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b);
  const s = Math.cbrt(0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b);
  return [0.2104542553 * l + 0.793617785 * m - 0.0040720468 * s,
    1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s,
    0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s];
}
function mixOklab(color, base, share) {
  const [L, A, B] = oklab(color).map((value, index) => value * share + oklab(base)[index] * (1 - share));
  const l = (L + 0.3963377774 * A + 0.2158037573 * B) ** 3;
  const m = (L - 0.1055613458 * A - 0.0638541728 * B) ** 3;
  const s = (L - 0.0894841775 * A - 1.291485548 * B) ** 3;
  return `#${[4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
    -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
    -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s]
    .map((c) => Math.round(Math.min(1, Math.max(0, gamma(c))) * 255).toString(16).padStart(2, "0")).join("")}`;
}

function statusColor(name) {
  const group = name === "info" ? ".badge-primary, .badge-info, .alert-info" : `.badge-${name}, .alert-${name}`;
  const body = rule(group, controls);
  const token = declaration(body, "--status-tone")?.match(/^var\((--[\w-]+)\)$/)?.[1];
  assert.ok(token, `missing color token for ${name}`);
  return token;
}

for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
  test(`${theme} controls have a visible boundary on their surfaces`, () => {
    const colors = tokens(selector);
    for (const surface of ["--input", "--panel", "--panel2", "--side-panel"]) {
      const ratio = contrast(colors["--input-border"], colors[surface]);
      assert.ok(ratio >= 3, `${theme} control border on ${surface}: ${ratio.toFixed(2)}:1`);
    }
    assert.ok(contrast(colors["--accent"], colors["--input"]) >= 3,
      `${theme} checked checkbox must contrast with its field background`);
    assert.ok(contrast(colors["--accent-text"], colors["--accent"]) >= 3,
      `${theme} check mark must contrast with its checked background`);
  });
}

for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
  test(`${theme} soft status alerts keep readable text`, () => {
    const colors = tokens(selector);
    assert.match(rule(".alert", controls), /color-mix\(in oklab, var\(--status-tone\) 8%, var\(--panel\)\)/);
    for (const name of ["warning", "info", "error", "success"]) {
      const text = colors[statusColor(name)];
      const ratio = contrast(text, mixOklab(text, colors["--panel"], 0.08));
      assert.ok(ratio >= 4.5, `${theme} alert-soft alert-${name}: ${ratio.toFixed(2)}:1`);
    }
  });
}

test("page notices use soft status alerts", () => {
  // A solid alert paints the status color as the background; ours are tuned as text colors.
  for (const page of ["app.js", "administration.js"]) {
    const source = readFileSync(new URL(`../frontend/${page}`, import.meta.url), "utf8");
    const notices = [...source.matchAll(/className:\s*("[^"\n]*"|`[^`]*`)/g)]
      .map(([, literal]) => literal)
      .filter((literal) => /(?:^|[\s"`])alert\s/.test(literal));
    assert.ok(notices.length > 0, `${page} has no alert class lists`);
    for (const className of notices)
      assert.match(className, /\balert-soft\b/, `${page}: ${className}`);
    // A class list kept in a variable or helper is still a literal somewhere.
    const solid = [...source.matchAll(/"[^"\n]*"|'[^'\n]*'|`[^`]*`/g)]
      .map(([literal]) => literal)
      .filter((literal) => /(?:^|[\s"'`])alert\s(?:.*\s)?alert-(?:warning|info|error|success)\b/.test(literal));
    for (const literal of solid)
      assert.match(literal, /\balert-soft\b/, `${page}: ${literal}`);
  }
});

test("component borders use the contrast-tested theme colors", () => {
  const appearance = readFileSync(new URL("../frontend/appearance.js", import.meta.url), "utf8");
  assert.match(css, /--shell-border:\s*#[\da-fA-F]{6}/);
  assert.match(css, /border:\s*1px solid var\(--shell-border\)/);
  assert.equal(declaration(rule(".input, .select, .textarea", controls), "border"), "1px solid var(--input-border)");
  assert.equal(declaration(rule(".mantine-Button-root", controls), "border"), "var(--button-bd, 1px solid var(--input-border))");
  assert.match(appearance, /"--mantine-color-default-border":\s*"var\(--input-border\)"/);
  assert.equal(declaration(rule(".toggle", controls), "border"), "1px solid var(--input-border)");
  assert.equal(declaration(rule(".checkbox, .toggle", controls), "accent-color"), "var(--accent)");
});

test("daisy-era .btn classes are removed from frontend sources", () => {
  for (const file of [
    "app.js", "administration.js", "appearance.js", "charts.js", "list-controls.js",
    "controls.css", "style.css", "index.html", "administration/index.html",
  ]) {
    const source = readFileSync(new URL(`../frontend/${file}`, import.meta.url), "utf8");
    assert.doesNotMatch(source, /(?:^|[^a-zA-Z0-9_-])\.?btn(?:-|(?=[^a-zA-Z0-9_-]|$))/, file);
  }
});

test("Mantine button migration preserves .link underline specificity and filter chip wrapping", () => {
  assert.match(controls, /^a:where\(:not\(\.mantine-Button-root, \.mantine-ActionIcon-root\)\)\s*\{[^}]*text-decoration:\s*none;/m);
  const chipLabel = rule(".list-filter-chips .mantine-Button-inner, .list-filter-chips .mantine-Button-label");
  assert.match(chipLabel, /white-space:\s*normal/);
  assert.match(chipLabel, /overflow:\s*visible/);
  assert.match(chipLabel, /overflow-wrap:\s*anywhere/);
});

for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
  test(`${theme} Mantine Button variants keep readable text and visible boundaries`, () => {
    const colors = tokens(selector);
    const pairs = [
      ["default button text", colors["--text"], colors["--panel"]],
      ["default button hover text", colors["--text"], colors["--panel2"]],
      ["primary button text", colors["--accent-text"], colors["--accent"]],
      ["primary button hover text", colors["--accent-text"], colors["--accent-hover"]],
      ["destructive button text", colors["--panel"], colors["--bad"]],
      ["destructive outline text", colors["--bad"], colors["--panel"]],
      ["link button text", colors["--accent"], colors["--panel"]],
    ];
    for (const [name, fg, bg] of pairs) {
      const ratio = contrast(fg, bg);
      assert.ok(ratio >= 4.5, `${theme} ${name}: ${ratio.toFixed(2)}:1`);
    }
  });
}

function rule(selector, source = css) {
  const at = source.split("\n").findIndex((line) => line.startsWith(`${selector} {`));
  assert.ok(at >= 0, `missing rule ${selector}`);
  const rest = source.split("\n").slice(at).join("\n");
  return rest.slice(rest.indexOf("{") + 1, rest.indexOf("}"));
}
const escapeRegExp = (text) => text.replace(/[.*+?^${}()|[\]\\-]/g, "\\$&");
function declaration(body, name) {
  const match = body.match(new RegExp(`(?:^|[;{\\s])${escapeRegExp(name)}:\\s*([^;]+);`));
  return match?.[1].trim();
}
test("declaration() matches property names literally", () => {
  assert.equal(declaration("--a.b: 1px;", "--a.b"), "1px");
  assert.equal(declaration("--aXb: 1px;", "--a.b"), undefined);
  assert.equal(declaration("--a\\b: 2px;", "--a\\b"), "2px");
});
function px(value) {
  const match = String(value).match(/^([\d.]+)(rem|px)$/);
  assert.ok(match, `expected a rem/px length, got ${value}`);
  return Number(match[1]) * (match[2] === "rem" ? 16 : 1);
}
function mediaBlock(query, source = css) {
  const start = source.indexOf(`@media ${query} {`);
  assert.ok(start >= 0, `missing @media ${query}`);
  let depth = 0;
  for (let index = source.indexOf("{", start); index < source.length; index++) {
    if (source[index] === "{") depth++;
    if (source[index] === "}" && --depth === 0) return source.slice(source.indexOf("{", start) + 1, index);
  }
  throw new Error(`unterminated @media ${query}`);
}
test("public policies use readable dashboard colors in both system themes", () => {
  const legalCss = readFileSync(new URL("../crates/api/src/web/legal/style.css", import.meta.url), "utf8");
  const light = tokens(".legal-site", legalCss);
  const dark = tokens(".legal-site", mediaBlock("screen and (prefers-color-scheme: dark)", legalCss));

  for (const [palette, dashboard] of [[light, tokens(":root")], [dark, tokens(':root[data-theme="dark"]')]]) {
    for (const [token, color] of Object.entries(palette)) assert.equal(color, dashboard[token], token);
    for (const [foreground, surface] of [
      ["--text", "--bg"], ["--text", "--panel"], ["--text", "--panel2"],
      ["--text", "--hero"], ["--hero-text", "--hero"], ["--muted", "--bg"],
      ["--selected-text", "--selected"], ["--accent", "--bg"], ["--accent", "--panel"],
      ["--accent-hover", "--bg"], ["--accent-hover", "--panel"], ["--accent-hover", "--panel2"],
    ]) {
      assert.ok(contrast(palette[foreground], palette[surface]) >= 4.5, `${foreground} on ${surface}`);
    }
  }
});

test("shared desktop scale keeps controls compact and readable in both themes", () => {
  const shared = rule(":root", controls);
  const value = (name) => px(declaration(shared, name));
  assert.ok(value("--ui-font-size") >= 13 && value("--ui-font-size") <= 14);
  assert.ok(value("--ui-font-size-sm") >= 12);
  assert.ok(value("--control-height") >= 28 && value("--control-height") <= 32);
  assert.ok(value("--compact-height") >= 24);
  assert.equal(value("--target-min"), 24);
  assert.ok(value("--card-p") <= 16);
  assert.ok(value("--ui-gap") <= 12);
  assert.ok(value("--stat-value-size") >= 16 && value("--stat-value-size") <= 22);
});

test("the page uses the scale tokens instead of the old touch-sized values", () => {
  assert.match(rule("body"), /font-size:\s*var\(--ui-font-size\)/);
  assert.match(rule(".stat-value"), /font-size:\s*var\(--stat-value-size\)/);
  assert.match(css, /#content\s*\{[^}]*gap:\s*var\(--ui-gap\)/);
  const heading = declaration(rule("#content h2"), "font-size");
  assert.ok(px(heading) <= 20, `page heading ${heading}`);
  // Old scale: 2rem page headings, 36px/40px content padding, 1.875rem stat numerals.
  assert.doesNotMatch(css, /clamp\(1\.5rem, 2\.2vw, 2rem\)|padding: 36px 40px|clamp\(1\.25rem, 2vw, 1\.875rem\)/);
});

test("compact controls keep a visible focus ring with 3:1 contrast on every surface", () => {
  const focus = css.match(/^:is\(([^)]*)\):focus-visible\s*\{([^}]*)\}/m);
  assert.ok(focus, "missing the shared :focus-visible rule");
  for (const control of [".mantine-Button-root", ".mantine-ActionIcon-root", ".input", ".select", ".textarea", ".checkbox", ".menu button", ".tooltip-trigger", ".mantine-Notification-closeButton", "a", "summary"])
    assert.ok(focus[1].split(/,\s*/).includes(control), `focus ring must cover ${control}`);
  assert.match(focus[2], /outline:\s*2px solid var\(--accent\)/);
  assert.match(focus[2], /outline-offset:\s*2px/);
  // No first-party rule removes the outline from a focused control.
  for (const [, selectors, body] of css.matchAll(/([^{}]*:focus(?:-visible|-within)?[^{}]*)\{([^}]*)\}/g))
    assert.doesNotMatch(body, /outline(?:-style)?:\s*(?:none|0)\b/, selectors.trim());
  for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
    const colors = tokens(selector);
    for (const surface of ["--bg", "--panel", "--panel2", "--input", "--hero", "--sidebar", "--side-panel", "--side-hover", "--selected"]) {
      const ratio = contrast(colors["--accent"], colors[surface]);
      assert.ok(ratio >= 3, `${theme} focus ring on ${surface}: ${ratio.toFixed(2)}:1`);
    }
  }
});

test("the smallest interactive controls keep 24px targets", () => {
  assert.equal(declaration(rule('.mantine-Button-root[data-size="xs"]', controls), "min-height"), "var(--target-min)");
  assert.equal(declaration(rule('.mantine-Button-root[data-size="sm"]', controls), "min-height"), "var(--compact-height)");
  assert.equal(declaration(rule(".input, .select, .textarea", controls), "min-height"), "var(--control-height)");
  assert.match(rule(".tooltip-trigger"), /min-height:\s*var\(--target-min\)/);
  assert.match(rule(".mantine-ActionIcon-root, .tooltip-trigger"), /min-width:\s*var\(--target-min\)/);
  assert.match(rule("#tabs button"), /min-height:\s*var\(--target-min\)/);
  assert.match(rule(".administration-badge"), /min-height:\s*var\(--target-min\)/);
  // No first-party rule pins a control below 24px.
  for (const [, selectors, body] of (css + controls).matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
    // Only rules whose subject (the last compound selector) is the control itself.
    const subjects = selectors.split(",").map((part) => part.trim().split(/\s+|>/).filter(Boolean).at(-1) ?? "");
    if (!subjects.some((subject) => !subject.includes("::") && /^(?:\.(?:mantine-Button-root|mantine-ActionIcon-root|input|select|checkbox|tooltip-trigger)\b|button$)/.test(subject.replace(/^[^.]*(?=\.)/, "")))) continue;
    for (const [, property, value] of body.matchAll(/(?:^|;)\s*((?:min-)?(?:height|width)):\s*([\d.]+(?:px|rem))/g))
      assert.ok(px(value) >= 24, `${selectors.trim()} ${property}: ${value}`);
  }
  // Interactive badges, checkbox and size variants smaller than the floored ones stay unused.
  for (const page of ["app.js", "administration.js", "charts.js", "appearance.js"]) {
    const source = readFileSync(new URL(`../frontend/${page}`, import.meta.url), "utf8");
    assert.doesNotMatch(source, /\b(?:checkbox|badge|input|select)-xs\b|\bcheckbox-sm\b/, page);
    assert.doesNotMatch(source, /h\((?:"button"|Button|ActionButton)[^)]*className:\s*"badge/, page);
  }
});

test("narrow and touch screens scale controls up, never below the 24px target", () => {
  const narrow = mediaBlock("(max-width: 720px), (pointer: coarse)", controls);
  const desktop = rule(":root", controls);
  for (const size of ["--control-height", "--compact-height"]) {
    assert.ok(px(declaration(narrow, size)) >= px(declaration(desktop, size)), `${size} grows on narrow screens`);
  }
  for (const source of [controls, css]) {
    for (const [, query] of source.matchAll(/@media ([^{]+)\{/g)) {
      assert.doesNotMatch(mediaBlock(query.trim(), source), /--target-min|--ui-font-size/, query);
    }
  }
});

for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
  test(`${theme} compact text, links and tooltip colors keep 4.5:1`, () => {
    const colors = tokens(selector);
    const color = (body, property) => {
      const name = declaration(body, property)?.match(/^var\((--[\w-]+)\)$/)?.[1];
      assert.ok(name && colors[name], `${property} must use a theme token, got ${declaration(body, property)}`);
      return colors[name];
    };
    const tip = rule(".mantine-Tooltip-tooltip");
    const trigger = rule(".tooltip-trigger");
    const notification = rule(".mantine-Notification-root");
    const preview = rule(".template-preview .discord-markdown");
    const subtext = rule(".template-preview .discord-markdown small");
    assert.equal(Number(declaration(subtext, "opacity") ?? 1), 1,
      "template subtext must not fade the links inside it");
    const pairs = [
      ["tooltip text", color(tip, "color"), color(tip, "background")],
      ["tooltip trigger", color(trigger, "color"), colors["--panel"]],
      ["tooltip trigger hover", color(trigger, "color"), color(rule(".tooltip-trigger:hover"), "background")],
      ["notification text", color(rule(".mantine-Notification-description"), "color"), color(notification, "background")],
      ["notification close button", color(rule(".mantine-Notification-closeButton"), "color"), color(notification, "background")],
      ["page title", colors["--text"], colors["--bg"]],
      ["page header detail", color(rule(".muted"), "color"), colors["--bg"]],
      ["stat label", color(rule(".stat-title"), "color"), colors["--panel"]],
      ["setup step help", color(rule(".setup-link span span"), "color"), colors["--input"]],
      ["setup note", color(rule(".setup-note"), "color"), colors["--panel"]],
      ["field help", color(rule(".field-help"), "color"), colors["--panel"]],
      ["analytics note", color(rule(".dashboard-note p"), "color"), color(rule(".dashboard-note"), "background")],
      ["template preview link", color(rule(".template-preview .discord-markdown a"), "color"), color(preview, "background")],
      ["template preview subtext", color(subtext, "color"), color(preview, "background")],
      ["sidebar labels", colors["--side-muted"], colors["--sidebar"]],
      ["active navigation", colors["--selected-text"], colors["--selected"]],
    ];
    for (const [name, text, background] of pairs) {
      const ratio = contrast(text, background);
      assert.ok(ratio >= 4.5, `${theme} ${name}: ${ratio.toFixed(2)}:1`);
    }
  });
}

// #588: fixed-meaning icon colors. Each --icon-* intent has one light and one dark shade,
// separate from the theme tokens, and every shade stays visible on each surface an
// icon is drawn on in its theme.
const iconIntents = JSON.parse(readFileSync(new URL("../frontend/icons.js", import.meta.url), "utf8")
  .match(/export const ICON_INTENTS = (\[[^\]]*\]);/)[1]);
function iconPalettes() {
  const palettes = {};
  for (const [, selector, body] of css.matchAll(/([^{}]+)\{([^{}]*--icon-[\w-]+\s*:[^{}]*)\}/g)) {
    const theme = /dark/.test(selector.replace(/\/\*[\s\S]*?\*\//g, "")) ? "dark" : "light";
    assert.equal(palettes[theme], undefined, `one ${theme} icon palette`);
    palettes[theme] = Object.fromEntries([...body.matchAll(/--icon-([\w-]+):\s*([^;]+);/g)].map(([, name, value]) => [name, value.trim()]));
  }
  for (const theme of ["light", "dark"]) assert.ok(palettes[theme], `missing ${theme} --icon-* palette`);
  return palettes;
}
function hue(hex) {
  const [r, g, b] = hex.slice(1).match(/../g).map((value) => parseInt(value, 16) / 255);
  const max = Math.max(r, g, b), d = max - Math.min(r, g, b);
  if (!d) return 0;
  const h = max === r ? ((g - b) / d) % 6 : max === g ? (b - r) / d + 2 : (r - g) / d + 4;
  return (h * 60 + 360) % 360;
}
function iconCssRule(selector) {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const block = css.match(new RegExp(`(?:^|\\})\\s*${escaped}\\s*\\{([^}]*)\\}`, "m"));
  assert.ok(block, `missing ${selector} rule`);
  return block[1];
}

for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
  test(`${theme} icon colors keep 3:1 on every surface icons sit on`, () => {
    const colors = tokens(selector);
    const icons = iconPalettes()[theme];
    const surfaces = {
      panel: colors["--panel"], "panel2 (icon button hover)": colors["--panel2"], "panel2 (zebra rows)": colors["--panel2"],
      bg: colors["--bg"], input: colors["--input"], sidebar: colors["--sidebar"], "side-hover": colors["--side-hover"],
      "selected (sidebar active)": colors["--selected"],
      ...Object.fromEntries(["warning", "info", "error", "success"].map((name) =>
        [`badge-soft ${name}`, mixOklab(colors[statusColor(name)], colors["--panel"], 0.08)])),
    };
    for (const intent of iconIntents) {
      for (const [surface, color] of Object.entries(surfaces)) {
        const ratio = contrast(icons[intent], color);
        assert.ok(ratio >= 3, `${theme} --icon-${intent} ${icons[intent]} on ${surface} ${color}: ${ratio.toFixed(2)}:1`);
      }
      // Readable as text on cards too, should an icon color ever label something.
      const text = contrast(icons[intent], colors["--panel"]);
      assert.ok(text >= 4.5, `${theme} --icon-${intent} as text on --panel: ${text.toFixed(2)}:1`);
    }
    // The icon button focus ring and hover outline stay visible on the same surfaces.
    for (const [token, floor] of [["--accent", 3], ["--text", 3]])
      for (const surface of ["--panel", "--panel2", "--hero", "--bg"]) {
        const ratio = contrast(colors[token], colors[surface]);
        assert.ok(ratio >= floor, `${theme} ${token} ring on ${surface}: ${ratio.toFixed(2)}:1`);
      }
  });
}

test("icon colors are their own palette, the same meanings in both themes", () => {
  const { light, dark } = iconPalettes();
  assert.ok(iconIntents.length >= 7);
  assert.deepEqual(Object.keys(light).sort(), [...iconIntents].sort(), "light theme defines every icon color");
  assert.deepEqual(Object.keys(dark).sort(), [...iconIntents].sort(), "dark theme defines every icon color");
  for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
    const palette = { light, dark }[theme];
    const themeColors = new Set(Object.values(tokens(selector)).map((value) => value.toLowerCase()));
    for (const [intent, value] of Object.entries(palette)) {
      assert.match(value, /^#[\da-f]{6}$/i, `${theme} --icon-${intent} is a fixed color, not a theme alias`);
      assert.ok(!themeColors.has(value.toLowerCase()), `${theme} --icon-${intent} is not a theme token color`);
    }
    assert.equal(new Set(Object.values(palette)).size, iconIntents.length, `${theme} meanings have distinct colors`);
  }
  for (const intent of iconIntents) {
    // One rule maps a meaning to its color for every theme; only the shade differs.
    assert.equal(iconCssRule(`svg.icon-${intent}`).trim(), `color: var(--icon-${intent});`);
    if (intent !== "neutral") {
      const drift = Math.abs(hue(light[intent]) - hue(dark[intent]));
      assert.ok(Math.min(drift, 360 - drift) <= 20, `--icon-${intent} keeps its hue across themes (${drift.toFixed(0)} degrees)`);
    }
  }
  // Icon meanings have their own palette.
  for (const [, selector, body] of css.matchAll(/([^{}]*(?:svg\.icon|mantine-ActionIcon-root|nav-icon)[^{}]*)\{([^{}]*)\}/g)) {
    assert.doesNotMatch(body, /--color-(?:primary|secondary|accent)|var\(--(?:focus|selected)\)|(?:^|[;\s])color:\s*var\(--accent\)/,
      `${selector.trim()} uses a theme color for an icon`);
  }
});

test("icon buttons keep a 24px target and a visible focus ring", () => {
  const button = iconCssRule(".mantine-ActionIcon-root");
  const rem = (value) => Number(value.match(/([\d.]+)rem/)[1]);
  assert.equal(declaration(button, "height"), "var(--target-min)");
  for (const property of ["min-width", "min-height"]) {
    const value = declaration(button, property)?.match(/^var\(--target-min, ([^)]+)\)$/)?.[1];
    assert.ok(value && rem(value) >= 1.5, `${property} floor is at least 24px`);
  }
  assert.match(iconCssRule(".mantine-ActionIcon-root:focus-visible"), /outline:\s*2px solid var\(--accent\)/);
  assert.match(iconCssRule(".mantine-ActionIcon-root:hover:not(:disabled)"), /background-color:\s*var\(--panel2\)/);
  assert.match(iconCssRule(".mantine-ActionIcon-root:hover:not(:disabled)"), /border-color:\s*var\(--text\)/);
  // Busy and disabled actions grey their icon with the control.
  assert.match(iconCssRule(':is(.mantine-Button-root, .mantine-ActionIcon-root):is(:disabled, [aria-disabled="true"]) svg.icon'), /color:\s*inherit/);
  // Sidebar icons sit on their own --panel tile so the inverted active row keeps their color.
  const nav = iconCssRule(".sidebar svg.nav-icon");
  assert.match(nav, /background:\s*var\(--panel\)/);
  assert.ok(rem(nav.match(/width:\s*([^;]+)/)[1]) >= 1.25, "sidebar icons stay legible");
});

// #608: Dashboard Overview tiles and Getting started links draw icons from the shared map.
// Each icon color keeps 3:1 on the background its card or link actually paints, in both themes.
const iconMaps = vm.runInNewContext(`${readFileSync(new URL("../frontend/icons.js", import.meta.url), "utf8")
  .replace(/^import .*;$/gm, "").replaceAll("export ", "")}\n({ DASHBOARD_ICONS, NAV_ICONS })`, { React: {} });
const SETUP_LINK_TABS = ["rules", "commands", "logchannels"];
for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
  test(`${theme} dashboard card and setup link icons keep 3:1 on their backgrounds`, () => {
    const colors = tokens(selector);
    const icons = iconPalettes()[theme];
    const token = (body, property) => {
      const name = declaration(body, property)?.match(/^var\((--[\w-]+)\)$/)?.[1];
      assert.ok(name && colors[name], `${property} must use a theme token, got ${declaration(body, property)}`);
      return colors[name];
    };
    const tile = token(rule(".dashboard-section .stats"), "background");
    const link = token(rule(".setup-link"), "background-color");
    const surfaces = { "Overview tile": tile, "Getting started card": colors["--panel"], "setup link": link, "setup link hover": token(rule(".setup-link:hover:not(:disabled)"), "background-color") };
    const tiles = Object.entries(iconMaps.DASHBOARD_ICONS);
    assert.equal(tiles.length, 11, "one icon per Overview tile");
    const checks = [
      ...tiles.map(([key, entry]) => [`tile ${key}`, entry, ["Overview tile", "Getting started card"]]),
      ...SETUP_LINK_TABS.map((tab) => [`setup link ${tab}`, iconMaps.NAV_ICONS[tab], ["setup link", "setup link hover"]]),
    ];
    for (const [name, entry, on] of checks) {
      assert.ok(icons[entry.intent], `${name} uses a palette color, got ${entry.intent}`);
      for (const surface of on) {
        const ratio = contrast(icons[entry.intent], surfaces[surface]);
        assert.ok(ratio >= 3, `${theme} ${name} --icon-${entry.intent} ${icons[entry.intent]} on ${surface} ${surfaces[surface]}: ${ratio.toFixed(2)}:1`);
      }
    }
  });
}

test("dashboard icons use the shared icon size, not a page-specific scale", () => {
  assert.match(iconCssRule("svg.icon"), /width:\s*1rem;\s*height:\s*1rem/);
  for (const [, selector, body] of css.matchAll(/([^{}]*(?:dashboard|stat|setup)[^{}]*)\{([^{}]*)\}/g)) {
    if (!/\bsvg\b|\.icon\b/.test(selector)) continue;
    assert.doesNotMatch(body, /(?:^|[;\s])(?:width|height|font-size|--size)\s*:/, `${selector.trim()} resizes dashboard icons`);
  }
  // A busy setup link still greys its icon with the label.
  assert.match(iconCssRule(':is(.mantine-Button-root, .mantine-ActionIcon-root):is(:disabled, [aria-disabled="true"]) svg.icon'), /color:\s*inherit/);
});

// Analytics dashboard (#587): one delimited stylesheet section, series colors
// readable in both themes, no wrapping numbers and a one-column narrow layout.
const ANALYTICS_START = "Analytics dashboard (#587). Self-contained";
const ANALYTICS_END = "/* ==== end Analytics dashboard (#587) ==== */";
function analyticsCss() {
  const start = css.indexOf(ANALYTICS_START);
  const end = css.indexOf(ANALYTICS_END);
  assert.ok(start > 0 && end > start, "analytics styles live in one delimited section");
  return css.slice(css.lastIndexOf("/*", start), end + ANALYTICS_END.length);
}

test("analytics styles stay inside their delimited section", () => {
  const section = analyticsCss();
  const outside = css.replace(section, "");
  assert.doesNotMatch(outside, /\.an-[\w-]+|\.analytics-page/, "no analytics selector outside the section");
  for (const [, selectors] of section.replace(/\/\*[\s\S]*?\*\//g, "").matchAll(/([^{}]+)\{[^{}]*\}/g)) {
    const trimmed = selectors.trim();
    if (trimmed.startsWith("@media")) continue;
    for (const selector of trimmed.split(",").map((part) => part.trim()))
      assert.match(selector, /(?:^|\s|\[data-theme="dark"\] )(?:\.analytics-page|\.an-|#content \.an-)/, `scoped selector: ${selector}`);
  }
});

for (const [theme, rootSelector, analyticsSelector] of [
  ["light", ":root", ".analytics-page"],
  ["dark", ':root[data-theme="dark"]', '[data-theme="dark"] .analytics-page'],
]) {
  test(`${theme} analytics series and secondary text stay readable on panels`, () => {
    const shell = tokens(rootSelector);
    const series = tokens(analyticsSelector);
    const names = ["--an-warns", "--an-bans", "--an-spam", "--an-mod", "--an-timeouts", "--an-joins", "--an-leaves"];
    for (const name of names) {
      assert.ok(series[name], `${theme} defines ${name}`);
      // WCAG 1.4.11: chart marks need 3:1 against the panel they sit on.
      const ratio = contrast(series[name], shell["--panel"]);
      assert.ok(ratio >= 3, `${theme} ${name} on panel: ${ratio.toFixed(2)}:1`);
    }
    assert.equal(new Set(names.map((name) => series[name].toLowerCase())).size, names.length, `${theme} series colors are distinct`);
    const section = analyticsCss();
    for (const selector of [".an-kpi-label", ".an-delta"])
      assert.match(rule(selector, section), /color:\s*var\(--muted\)/, selector);
    assert.ok(contrast(shell["--muted"], shell["--panel"]) >= 4.5, `${theme} muted labels`);
    assert.ok(contrast(shell["--warn"], shell["--panel"]) >= 4.5, `${theme} coverage badge`);
    assert.ok(contrast(shell["--accent-text"], shell["--accent"]) >= 4.5, `${theme} selected range`);
  });
}

test("analytics numbers never wrap and the grid collapses on narrow screens", () => {
  const section = analyticsCss();
  for (const selector of [".an-kpi-value", ".an-delta", ".an-rank-count", ".an-badge"])
    assert.match(rule(selector, section), /white-space:\s*nowrap/, selector);
  assert.match(rule(".an-kpi-body", section), /white-space:\s*nowrap/);
  assert.match(rule(".an-kpi-value", section), /font-variant-numeric:\s*tabular-nums/);
  // Headline numerals stay below the shared stat scale (no oversized numbers).
  assert.ok(px(declaration(rule(".an-kpi-value", section), "font-size")) <= 20);
  assert.match(rule(".an-kpis", section), /grid-template-columns:\s*repeat\(auto-fit,\s*minmax\(/);
  const narrow = section.slice(section.indexOf("@media (max-width: 720px) {"));
  assert.match(narrow, /\.an-grid\s*\{\s*grid-template-columns:\s*minmax\(0,\s*1fr\);/);
  assert.match(narrow, /\.an-span-4, \.an-span-5, \.an-span-7, \.an-span-12\s*\{\s*grid-column:\s*auto;/);
  const medium = section.slice(section.indexOf("@media (max-width: 1100px) {"));
  assert.match(medium, /\.an-span-5, \.an-span-7\s*\{\s*grid-column:\s*span 12;/);
});

// Database usage (#613): one delimited stylesheet section; gauge fills and
// threshold marks keep 3:1 against their track, text stays readable.
const USAGE_START = "Database usage (#613). Self-contained";
const USAGE_END = "/* ==== end Database usage (#613) ==== */";
function usageCss() {
  const start = css.indexOf(USAGE_START);
  const end = css.indexOf(USAGE_END);
  assert.ok(start > 0 && end > start, "database usage styles live in one delimited section");
  return css.slice(css.lastIndexOf("/*", start), end + USAGE_END.length);
}

test("database usage styles stay inside their delimited section", () => {
  const section = usageCss();
  assert.doesNotMatch(css.replace(section, ""), /\.du-[\w-]+|\.database-usage-page/, "no database usage selector outside the section");
  for (const [, selectors] of section.replace(/\/\*[\s\S]*?\*\//g, "").matchAll(/([^{}]+)\{[^{}]*\}/g))
    for (const selector of selectors.trim().split(",").map((part) => part.trim()))
      assert.match(selector, /^(?:#content )?\.(?:du-|database-usage-page)/, `scoped selector: ${selector}`);
});

for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
  test(`${theme} database usage fills, marks and captions stay readable`, () => {
    const colors = tokens(selector);
    const section = usageCss();
    const tones = Object.fromEntries([...section.matchAll(/\.du-tone-(\w+)\s*\{\s*--du-tone:\s*var\((--[\w-]+)\)/g)].map(([, tone, token]) => [tone, token]));
    assert.deepEqual(Object.keys(tones).sort(), ["accent", "bad", "muted", "ok", "warn"]);
    for (const [tone, token] of Object.entries(tones)) {
      // WCAG 1.4.11: a fill must stand out from the track it is drawn on.
      const ratio = contrast(colors[token], colors["--panel2"]);
      assert.ok(ratio >= 3, `${theme} ${tone} fill on track: ${ratio.toFixed(2)}:1`);
    }
    assert.match(rule(".du-gauge-mark", section), /background:\s*var\(--text\)/);
    assert.ok(contrast(colors["--text"], colors["--panel2"]) >= 3, `${theme} threshold marks`);
    // The empty track keeps a visible boundary on the card.
    assert.match(rule(".du-gauge-track, .du-share", section), /border:\s*1px solid var\(--input-border\)/);
    assert.ok(contrast(colors["--input-border"], colors["--panel"]) >= 3, `${theme} track boundary`);
    for (const caption of [".du-chip", ".du-metric-caption", ".du-facts dt", ".du-unknown"])
      assert.match(rule(caption, section), /color:\s*var\(--muted\)/, caption);
    assert.ok(contrast(colors["--muted"], colors["--panel"]) >= 4.5, `${theme} muted captions`);
    assert.match(rule(".du-stale", section), /color:\s*var\(--warn\)/);
    assert.ok(contrast(colors["--warn"], colors["--panel"]) >= 4.5, `${theme} stale warning`);
  });
}
