import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";
import { JSDOM } from "../tools/webui/node_modules/jsdom/lib/api.js";
import React, { useEffect, useState } from "../tools/webui/node_modules/react/index.js";
import { renderToStaticMarkup } from "../tools/webui/node_modules/react-dom/server.node.js";
import { ActionIcon, Box, Button, MantineProvider, NativeSelect, Notifications } from "../tools/webui/mantine.js";

const controls = readFileSync(new URL("../frontend/controls.css", import.meta.url), "utf8");
const css = readFileSync(new URL("../frontend/style.css", import.meta.url), "utf8");
const appearanceSource = readFileSync(new URL("../frontend/appearance.js", import.meta.url), "utf8");
const mantineBaseline = readFileSync(
  new URL("../tools/webui/node_modules/@mantine/core/styles/baseline.layer.css", import.meta.url),
  "utf8",
);
const webuiStyleEntry = readFileSync(new URL("../tools/webui/style.css", import.meta.url), "utf8");

function loadAppearance(extraGlobals = {}) {
  const runnable = appearanceSource.replace(/^import .*;$/gm, "").replaceAll("export function", "function");
  return vm.runInNewContext(`${runnable}\n({ WebuiTheme, useAppearance, Appearance })`, {
    React, useEffect, useState, MantineProvider, NativeSelect, Notifications, ...extraGlobals,
  });
}

function emittedMantineVariables() {
  const { WebuiTheme } = loadAppearance();
  const markup = renderToStaticMarkup(React.createElement(WebuiTheme, { scheme: "light", notifications: false }, null));
  const style = markup.match(/<style data-mantine-styles="true">([\s\S]*?)<\/style>/);
  assert.ok(style, "MantineProvider must emit data-mantine-styles");
  const blocks = [...style[1].matchAll(/([^{}]+)\{([^}]*)\}/g)]
    .map(([, selector, body]) => [selector.trim(), body.trim()])
    .filter(([, body]) => body.length > 0);
  assert.equal(blocks.length, 1, "expected one shared :root/:host Mantine CSS variable block with no scheme shadow overrides");
  assert.equal(blocks[0][0], ":root, :host");
  return Object.fromEntries([...blocks[0][1].matchAll(/(--[\w-]+):\s*([^;]+);/g)]
    .map(([, name, value]) => [name, value.trim()]));
}

function emittedControlVars(Component, props, prefix) {
  const { WebuiTheme } = loadAppearance();
  const markup = renderToStaticMarkup(
    React.createElement(WebuiTheme, { scheme: "light", notifications: false },
      React.createElement(Component, props, Component === Button ? "Action" : "x")),
  );
  const styleMatch = markup.match(/<button\b[^>]*\bstyle="([^"]+)"/);
  assert.ok(styleMatch, `expected inline style vars on rendered ${Component.displayName ?? "control"}`);
  const entries = [...styleMatch[1].matchAll(new RegExp(`(--${prefix}-[\\w-]+):\\s*([^;]+)`, "g"))]
    .map(([, name, value]) => [name, value.trim()]);
  return Object.fromEntries(entries);
}

function tokens(selector, source = css) {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const block = source.match(new RegExp(`${escaped}\\s*\\{([^}]+)\\}`));
  assert.ok(block, `missing ${selector} theme tokens`);
  const palette = Object.fromEntries([...block[1].matchAll(/(--[\w-]+):\s*(#[\da-fA-F]{6})/g)]
    .map(([, name, color]) => [name, color]));
  // Resolve direct aliases in the same palette (e.g. light control edges keep the old shell color).
  for (const [, name, ref] of block[1].matchAll(/(--[\w-]+):\s*var\((--[\w-]+)\)/g)) {
    if (palette[ref]) palette[name] = palette[ref];
  }
  return palette;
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
  const group = name === "info" ? ".badge-primary, .badge-info" : `.badge-${name}, .alert-${name}`;
  const body = rule(group, controls);
  const token = declaration(body, "--status-tone")?.match(/^var\((--[\w-]+)\)$/)?.[1];
  assert.ok(token, `missing color token for ${name}`);
  return token;
}

function resolveCssColor(value, palette) {
  if (!value || value === "transparent") return null;
  const trimmed = value.replace(/^1px solid\s+/, "").trim();
  if (trimmed === "transparent") return null;
  const varMatch = trimmed.match(/^var\((--[\w-]+)\)$/);
  if (varMatch) {
    assert.ok(palette[varMatch[1]], `unknown theme token ${varMatch[1]}`);
    return palette[varMatch[1]];
  }
  const mixMatch = trimmed.match(/^color-mix\(in oklab,\s*var\((--[\w-]+)\)\s*(\d+(?:\.\d+)?)%,\s*var\((--[\w-]+)\)\)$/);
  if (mixMatch) {
    const [, colorTok, pct, baseTok] = mixMatch;
    assert.ok(palette[colorTok] && palette[baseTok], `unknown color-mix tokens in ${trimmed}`);
    return mixOklab(palette[colorTok], palette[baseTok], Number(pct) / 100);
  }
  assert.fail(`expected CSS token expression, got ${value}`);
}

for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
  test(`${theme} essential control boundaries have >= 3:1 contrast on their surfaces`, () => {
    const colors = tokens(selector);
    for (const [border, surfaces] of [
      ["--input-border", ["--input", "--panel", "--panel2", "--side-panel", "--bg", "--btn-bg", "--btn-subtle-bg"]],
      ["--control-border", ["--bg", "--panel", "--panel2", "--input", "--btn-subtle-bg", "--hero"]],
      ["--control-hover-border", ["--btn-hover"]],
      ["--btn-hover-border", ["--btn-hover"]],
      ["--rail-border", ["--sidebar", "--side-panel", "--panel"]],
      ["--selected-border", ["--sidebar", "--side-panel", "--selected", "--panel", "--panel2"]],
    ]) {
      for (const surface of surfaces) {
        const ratio = contrast(colors[border], colors[surface]);
        assert.ok(ratio >= 3, `${theme} ${border} on ${surface}: ${ratio.toFixed(2)}:1`);
      }
    }
    assert.ok(contrast(colors["--accent"], colors["--input"]) >= 3,
      `${theme} checked checkbox must contrast with its field background`);
    assert.ok(contrast(colors["--accent-text"], colors["--accent"]) >= 3,
      `${theme} check mark and checked switch thumb must contrast with their checked background`);
    assert.ok(contrast(colors["--muted"], colors["--panel2"]) >= 3,
      `${theme} unchecked switch thumb must contrast with its track background`);
  });
}

test("light mode keeps its original separators, button, rail and selection colors", () => {
  const light = tokens(":root");
  for (const [name, original] of [
    ["--control-border", "--shell-border"], ["--control-hover-border", "--input-border"],
    ["--btn-hover-border", "--text"], ["--card-accent", "--accent"],
    ["--rail-border", "--side-border"], ["--selected-border", "--side-border"],
    ["--good-border", "--good"], ["--warn-border", "--warn"], ["--bad-border", "--bad"],
  ]) assert.equal(light[name], light[original], name);
  for (const surface of ["--hero", "--panel"]) assert.ok(contrast(light["--hero-border"], light[surface]) >= 3);
  assert.ok(contrast(light["--shell-border"], light["--panel"]) >= 3, "light modal and confirmation frames on --panel");
  assert.ok(contrast(light["--shell-border"], light["--panel2"]) >= 3, "light quote stripe on --panel2");
});

test("dark decorative dividers are visible without competing with controls", () => {
  const dark = tokens(':root[data-theme="dark"]');
  const badges = rule('[data-theme="dark"] :is(.an-badge, .rule-list-card .rule-badge, .badge)', controls);
  const share = declaration(badges, "border-color").match(/^color-mix\(in oklab, currentColor (\d+)%, var\(--panel\)\)$/);
  assert.ok(share, "status pills should use a soft mix of their label and panel colors");
  for (const tone of ["--accent", "--muted", "--good", "--bad", "--warn"]) {
    const border = mixOklab(dark[tone], dark["--panel"], Number(share[1]) / 100);
    assert.ok(contrast(border, dark["--panel"]) <= 2.25, `${tone} badge edge too bright`);
  }
  for (const [border, surfaces] of [
    ["--shell-border", ["--bg", "--panel", "--panel2", "--input", "--btn-subtle-bg", "--sidebar"]],
    ["--hero-border", ["--hero", "--panel"]],
    ["--side-border", ["--sidebar", "--side-panel"]],
    ["--card-accent", ["--panel", "--hero"]],
  ]) {
    for (const surface of surfaces) {
      const ratio = contrast(dark[border], dark[surface]);
      assert.ok(ratio >= 1.15 && ratio <= 2.25, `${border} on ${surface}: ${ratio.toFixed(2)}:1`);
    }
  }
  for (const [selector, property] of [
    [".sf-list-row", "border-bottom"], [".commands-table td", "border-bottom"],
    [".id-chip", "border"], [".du-chip", "border"], [".administration-header", "border-bottom"],
  ]) {
    assert.equal(declaration(rule(selector), property), "1px solid var(--shell-border)", selector);
  }
  assert.equal(declaration(rule(".template-preview .discord-markdown blockquote"), "border-left"), "3px solid var(--shell-border)");
});

test("dark control edges and scrollbars stay muted next to labels", () => {
  const dark = tokens(':root[data-theme="dark"]');
  const scrollbar = declaration(rule(':root[data-theme="dark"]'), "scrollbar-color");
  assert.equal(scrollbar, "var(--input-border) var(--panel)");
  assert.ok(contrast(dark["--input-border"], dark["--panel"]) >= 3, "scrollbar thumb on track");
  for (const [border, surface] of [
    ["--input-border", "--input"], ["--input-border", "--btn-bg"], ["--rail-border", "--sidebar"],
  ]) {
    assert.ok(contrast(dark[border], dark[surface]) <= 5.25, `${border} too bright on ${surface}`);
    assert.ok(contrast(dark["--muted"], dark[border]) >= 1.5, `${border} competes with secondary text`);
  }
});

test("dark workspace and owner headings, copy and secondary labels stay distinct and readable", () => {
  const dark = tokens(':root[data-theme="dark"]');
  assert.equal(declaration(rule('[data-theme="dark"] :where(h1, h2, h3, h4)'), "color"), "var(--heading)");
  assert.ok(luminance(dark["--heading"]) > luminance(dark["--text"]));
  assert.ok(luminance(dark["--text"]) > luminance(dark["--muted"]));
  for (const fg of ["--heading", "--text", "--muted", "--accent", "--good", "--warn", "--bad"]) {
    for (const surface of ["--bg", "--panel", "--panel2", "--hero", "--input", "--side-hover"]) {
      const ratio = contrast(dark[fg], dark[surface]);
      assert.ok(ratio >= 4.5, `${fg} on ${surface}: ${ratio.toFixed(2)}:1`);
    }
  }
});

test("dark shield and rule selections keep a visible edge inside the segmented control", () => {
  const dark = tokens(':root[data-theme="dark"]');
  const track = resolveCssColor(declaration(rule(".sf-tri"), "background"), dark);
  for (const mode of ["on", "dry", "off"]) {
    const selector = `.sf-tri button.sf-tri-${mode}`;
    const body = rule(selector);
    const fill = resolveCssColor(declaration(body, "background"), dark);
    const text = resolveCssColor(declaration(body, "color"), dark);
    const borderRule = mode === "off" ? body : rule(`[data-theme="dark"] ${selector}`);
    const border = resolveCssColor(declaration(borderRule, "border-color"), dark);
    assert.ok(contrast(text, fill) >= 4.5, `${mode} label`);
    for (const surface of [track, fill, dark["--panel2"]]) {
      const ratio = contrast(border, surface);
      assert.ok(ratio >= 3, `${mode} border on ${surface}: ${ratio.toFixed(2)}:1`);
    }
  }
});

test("dark server and command selections stay visible when keyboard focus moves", () => {
  const dark = tokens(':root[data-theme="dark"]');
  const selectedRow = resolveCssColor(declaration(rule(".sf-cmd-row-selected td"), "background"), dark);
  for (const [selector, fill] of [
    ['.server-picker-list [aria-selected="true"]', dark["--selected"]],
    [".sf-cmd-row-selected td:first-child", selectedRow],
  ]) {
    assert.equal(declaration(rule(`[data-theme="dark"] ${selector}`), "box-shadow"), "inset 3px 0 var(--accent)");
    assert.ok(contrast(dark["--accent"], fill) >= 3, selector);
  }
  assert.equal(declaration(rule(".server-picker-list [role=option].menu-focus"), "outline"), "2px solid var(--accent)");
});

test("dark mode structural surfaces form clearly separated layers", () => {
  const dark = tokens(':root[data-theme="dark"]');
  const orderedChain = [
    "--bg", "--input", "--sidebar", "--panel", "--side-panel", "--panel2", "--side-hover", "--selected",
  ];
  for (let i = 0; i < orderedChain.length - 1; i++) {
    const low = orderedChain[i];
    const high = orderedChain[i + 1];
    assert.ok(
      luminance(dark[low]) < luminance(dark[high]),
      `dark layer order: expected ${low} (${dark[low]}) darker than ${high} (${dark[high]})`,
    );
  }
  assert.ok(luminance(dark["--panel"]) < luminance(dark["--hero"]), "dark --hero sits above --panel");
  assert.ok(
    luminance(dark["--panel"]) < luminance(dark["--btn-subtle-bg"]) &&
    luminance(dark["--btn-subtle-bg"]) < luminance(dark["--btn-bg"]) &&
    luminance(dark["--btn-bg"]) < luminance(dark["--btn-hover"]),
    "dark button surfaces step cleanly above --panel",
  );

  // Check layer separation with both WCAG contrast and OKLab lightness.
  const separations = [
    ["--bg", "--panel", 1.20, 0.08],
    ["--bg", "--panel2", 1.50, 0.14],
    ["--panel", "--panel2", 1.25, 0.06],
    ["--panel", "--input", 1.18, 0.07],
    ["--sidebar", "--side-panel", 1.20, 0.06],
    ["--sidebar", "--side-hover", 1.65, 0.14],
    ["--sidebar", "--selected", 2.20, 0.20],
    ["--panel", "--hero", 1.28, 0.06],
    ["--panel", "--btn-bg", 1.35, 0.08],
    ["--btn-bg", "--btn-hover", 1.25, 0.06],
  ];
  for (const [first, second, minRatio, minDeltaL] of separations) {
    const ratio = contrast(dark[first], dark[second]);
    const deltaL = Math.abs(oklab(dark[first])[0] - oklab(dark[second])[0]);
    assert.ok(
      ratio >= minRatio,
      `dark layer separation ${first} (${dark[first]}) vs ${second} (${dark[second]}): ${ratio.toFixed(2)}:1 (need >= ${minRatio}:1)`,
    );
    assert.ok(
      deltaL >= minDeltaL,
      `dark perceptual separation ${first} vs ${second}: dL=${deltaL.toFixed(3)} (need >= ${minDeltaL})`,
    );
  }
});

for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
  test(`${theme} soft status alerts and badges keep readable text`, () => {
    const colors = tokens(selector);
    assert.match(rule(".alert", controls), /color-mix\(in oklab, var\(--status-tone\) 8%, var\(--panel\)\)/);
    for (const name of ["warning", "error", "success"]) {
      const text = colors[statusColor(name)];
      const ratio = contrast(text, mixOklab(text, colors["--panel"], 0.08));
      assert.ok(ratio >= 4.5, `${theme} alert-${name}: ${ratio.toFixed(2)}:1`);
    }
    assert.match(rule(".badge", controls), /color-mix\(in oklab, var\(--status-tone\) 12%, var\(--panel\)\)/);
    for (const name of ["warning", "info", "error", "success"]) {
      const text = colors[statusColor(name)];
      const ratio = contrast(text, mixOklab(text, colors["--panel"], 0.12));
      assert.ok(ratio >= 4.5, `${theme} badge-${name}: ${ratio.toFixed(2)}:1`);
    }
  });
}

test("NativeSelect renders the first-party chevron icon with readable contrast in both themes", () => {
  const { WebuiTheme } = loadAppearance();
  const markup = renderToStaticMarkup(
    React.createElement(WebuiTheme, { scheme: "light", notifications: false },
      React.createElement(NativeSelect, { "aria-label": "Sample", data: ["One"] })),
  );
  assert.match(markup, /class="select-chevron"/, "NativeSelect must render the first-party select-chevron SVG");
  assert.doesNotMatch(markup, /ComboboxChevron|mantine-ComboboxChevron/, "NativeSelect must not render Mantine ComboboxChevron");
  assert.equal(declaration(rule(".select-chevron", controls), "color"), "var(--muted)");
  assert.equal(declaration(rule(".mantine-Input-wrapper[data-error] .select-chevron", controls), "color"), "var(--bad)");
  for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
    const colors = tokens(selector);
    assert.ok(contrast(colors["--muted"], colors["--input"]) >= 3, `${theme} select chevron on --input`);
    assert.ok(contrast(colors["--bad"], colors["--input"]) >= 3, `${theme} error select chevron on --input`);
  }
});

test("page notices use soft status alerts and dead daisyUI modifiers are removed", () => {
  // .alert always paints a soft tinted surface; dead daisyUI modifiers stay unused.
  assert.match(rule(".alert", controls), /color-mix\(in oklab, var\(--status-tone\) 8%, var\(--panel\)\)/);
  assert.match(rule(".badge", controls), /color-mix\(in oklab, var\(--status-tone\) 12%, var\(--panel\)\)/);
  for (const page of ["app.js", "administration.js"]) {
    const source = readFileSync(new URL(`../frontend/${page}`, import.meta.url), "utf8");
    const notices = [...source.matchAll(/className:\s*("[^"\n]*"|`[^`]*`)/g)]
      .map(([, literal]) => literal)
      .filter((literal) => /(?:^|[\s"`])alert\s/.test(literal));
    assert.ok(notices.length > 0, `${page} has no alert class lists`);
  }
  const deadModifiers = /\b(?:alert-soft|badge-soft|badge-sm|badge-neutral|menu-sm|toggle-sm|toast-end|toast-bottom)\b/;
  for (const file of [
    "app.js", "administration.js", "appearance.js", "charts.js", "list-controls.js",
    "controls.css", "style.css", "index.html", "administration/index.html",
  ]) {
    const source = readFileSync(new URL(`../frontend/${file}`, import.meta.url), "utf8");
    assert.doesNotMatch(source, deadModifiers, `${file} contains retired daisyUI modifier`);
  }
});

test("component borders use the contrast-tested theme colors", () => {
  const appearance = readFileSync(new URL("../frontend/appearance.js", import.meta.url), "utf8");
  assert.match(css, /--shell-border:\s*#[\da-fA-F]{6}/);
  assert.match(css, /border:\s*1px solid var\(--shell-border\)/);
  assert.equal(declaration(rule(".mantine-Input-input", controls), "border"), "1px solid var(--input-bd, var(--input-border))");
  assert.equal(declaration(rule(".mantine-Button-root", controls), "border"), "var(--button-bd, 1px solid var(--input-border))");
  assert.match(appearance, /"--mantine-color-default-border":\s*"var\(--input-border\)"/);
  assert.equal(declaration(rule(".mantine-Checkbox-input", controls), "border"), "1px solid var(--input-border)");
  assert.equal(declaration(rule(".mantine-Checkbox-root", controls), "--checkbox-color"), "var(--accent)");
  assert.equal(declaration(rule(".mantine-Checkbox-root", controls), "--checkbox-icon-color"), "var(--accent-text)");
  assert.equal(declaration(rule(".mantine-Switch-track", controls), "border"), "1px solid var(--input-border)");
  assert.equal(declaration(rule(".mantine-Switch-root", controls), "--switch-color"), "var(--accent)");
  assert.equal(declaration(rule(".mantine-Switch-input:disabled", controls), "opacity"), "0");
  assert.equal(declaration(rule(".mantine-Switch-input:disabled + .mantine-Switch-track", controls), "opacity"), ".65");
  assert.equal(declaration(rule(".server-picker-trigger"), "border"), "1px solid var(--input-border)");
  const logHoverIdx = css.indexOf(".sf-log-nav-btn:hover:where(:not(:disabled))");
  const logActiveIdx = css.indexOf(".sf-log-nav-btn.sf-log-nav-active");
  assert.ok(logHoverIdx >= 0 && logActiveIdx > logHoverIdx, "active Log Channels nav rule must follow equal-specificity hover rule");
  assert.equal(declaration(rule(".sf-log-nav-btn:hover:where(:not(:disabled))"), "border-color"), "var(--control-border)");
  assert.equal(declaration(rule(".sf-log-nav-btn.sf-log-nav-active"), "border-color"), "var(--selected-border)");
  assert.equal(declaration(rule(".setup-link"), "border-color"), "var(--control-border)");
  assert.equal(declaration(rule(".setup-link:hover:not(:disabled)"), "border-color"), "var(--input-border)");
  assert.equal(declaration(rule(".sf-rail-toggle"), "border"), "1px solid var(--rail-border)");
  assert.equal(declaration(rule(".sf-srv-btn"), "border"), "1px solid var(--rail-border)");
});

test("daisy-era form control classes are removed from frontend sources", () => {
  for (const file of [
    "app.js", "administration.js", "appearance.js", "charts.js", "list-controls.js",
    "controls.css", "style.css", "index.html", "administration/index.html",
  ]) {
    const source = readFileSync(new URL(`../frontend/${file}`, import.meta.url), "utf8");
    assert.doesNotMatch(source, /\b(?:input|select|textarea|toggle|checkbox)-(?:xs|sm|md|lg|xl|bordered|ghost|error)\b/, file);
    if (file.endsWith(".css")) {
      assert.doesNotMatch(source, /(?:^|[^a-zA-Z0-9_-])\.(?:input|select|textarea|toggle|checkbox)(?=[^a-zA-Z0-9_-]|$)/, file);
    }
    if (file.endsWith(".js")) {
      for (const [, literal] of source.matchAll(/className:\s*("[^"\n]*"|`[^`]*`)/g)) {
        assert.doesNotMatch(literal, /(?:^|[\s"`])(?:input|select|textarea|toggle|checkbox)(?=$|[\s"`])/, `${file}: ${literal}`);
      }
    }
    if (file.endsWith(".html")) {
      for (const [, literal] of source.matchAll(/class="([^"]*)"/g)) {
        assert.doesNotMatch(literal, /(?:^|\s)(?:input|select|textarea|toggle|checkbox)(?=$|\s)/, `${file}: ${literal}`);
      }
    }
  }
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

test("daisy-era .table and .table-zebra classes are removed from frontend sources", () => {
  for (const file of [
    "app.js", "administration.js", "appearance.js", "charts.js", "list-controls.js",
    "controls.css", "style.css", "index.html", "administration/index.html",
  ]) {
    const source = readFileSync(new URL(`../frontend/${file}`, import.meta.url), "utf8");
    assert.doesNotMatch(source, /\btable-(?:zebra|sm|xs|lg|md|xl|pin-rows|pin-cols)\b/, file);
    if (file.endsWith(".css")) {
      assert.doesNotMatch(source, /(?:^|[^a-zA-Z0-9_-])\.table(?=[^a-zA-Z0-9_-]|$)/, file);
    }
    if (file.endsWith(".js")) {
      for (const [, literal] of source.matchAll(/className:\s*("[^"\n]*"|`[^`]*`)/g)) {
        assert.doesNotMatch(literal, /(?:^|[\s"`])table(?=$|[\s"`])/, `${file}: ${literal}`);
      }
    }
    if (file.endsWith(".html")) {
      for (const [, literal] of source.matchAll(/class="([^"]*)"/g)) {
        assert.doesNotMatch(literal, /(?:^|\s)table(?=$|\s)/, `${file}: ${literal}`);
      }
    }
  }
});

test("daisy-era card, hero, bg-base, rounded-box and text-warning classes are removed from frontend sources", () => {
  const retiredTokens = /(?:^|[\s"`])(?:card|card-border|card-body|card-title|card-actions|bg-base-100|bg-base-200|rounded-box|hero|hero-content|hero-copy|text-warning)(?=$|[\s"`])/;
  const retiredCss = /(?:^|[^a-zA-Z0-9_-])\.(?:card|card-border|card-body|card-title|card-actions|bg-base-100|bg-base-200|rounded-box|hero|hero-content|hero-copy|text-warning)(?=[^a-zA-Z0-9_-]|$)/;
  for (const file of [
    "app.js", "administration.js", "appearance.js", "charts.js", "list-controls.js",
    "controls.css", "style.css", "index.html", "administration/index.html",
  ]) {
    const source = readFileSync(new URL(`../frontend/${file}`, import.meta.url), "utf8");
    if (file.endsWith(".css")) {
      assert.doesNotMatch(source, retiredCss, file);
    }
    if (file.endsWith(".js")) {
      for (const [, literal] of source.matchAll(/className:\s*("[^"\n]*"|`[^`]*`)/g)) {
        assert.doesNotMatch(literal, retiredTokens, `${file}: ${literal}`);
      }
    }
    if (file.endsWith(".html")) {
      for (const [, literal] of source.matchAll(/class="([^"]*)"/g)) {
        assert.doesNotMatch(literal, /(?:^|\s)(?:card|card-border|card-body|card-title|card-actions|bg-base-100|bg-base-200|rounded-box|hero|hero-content|hero-copy|text-warning)(?=$|\s)/, `${file}: ${literal}`);
      }
    }
  }
  assert.equal(declaration(rule(".sf-card-body"), "padding"), "var(--card-p)");
  assert.equal(declaration(rule(".sf-card-body"), "gap"), "var(--ui-gap)");
  assert.equal(declaration(rule(".sf-empty-panel"), "background"), "var(--hero)");
  assert.equal(declaration(rule(".sf-empty-panel"), "border-color"), "var(--hero-border)");
  assert.equal(declaration(rule(".sf-empty-panel-copy p"), "color"), "var(--hero-text)");
  for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
    const colors = tokens(selector);
    assert.ok(contrast(colors["--text"], colors["--hero"]) >= 4.5, `${theme} empty panel heading on --hero`);
    assert.ok(contrast(colors["--hero-text"], colors["--hero"]) >= 4.5, `${theme} empty panel copy on --hero`);
  }
});

test("daisy-era .modal-box, .modal-action, and .modal-overlay classes are removed from frontend sources", () => {
  for (const file of [
    "app.js", "administration.js", "appearance.js", "charts.js", "list-controls.js",
    "controls.css", "style.css", "index.html", "administration/index.html",
  ]) {
    const source = readFileSync(new URL(`../frontend/${file}`, import.meta.url), "utf8");
    assert.doesNotMatch(source, /\bmodal-(?:box|action|overlay)\b/, file);
  }
});

test("dark modal and confirmation frames stand out against the dimmed page and panel", () => {
  const selector = ':root[data-theme="dark"]';
  const dark = tokens(selector);
  // Read all eight digits because tokens() only captures RGB.
  const overlay = declaration(rule(selector), "--overlay");
  assert.match(overlay, /^#[\da-f]{8}$/i);
  const rgba = Buffer.from(overlay.slice(1), "hex");
  const alpha = rgba[3] / 255;
  for (const surface of ["--bg", "--panel"]) {
    const base = Buffer.from(dark[surface].slice(1), "hex");
    const dimmed = base.map((channel, i) => Math.round(rgba[i] * alpha + channel * (1 - alpha)));
    const ratio = contrast(dark["--shell-border"], `#${dimmed.toString("hex")}`);
    // The 2:1 floor guards visual separation in this palette.
    assert.ok(ratio >= 2, `dark dialog frame over dimmed ${surface}: ${ratio.toFixed(3)}:1`);
  }
});

test("Mantine Modal shell, typography, close button, and footer keep Sentinel tokens, targets, and contrast", () => {
  assert.equal(declaration(rule(".mantine-Modal-content"), "border"), "1px solid var(--shell-border)");
  assert.equal(declaration(rule(".mantine-Modal-content"), "background"), "var(--panel)");
  assert.equal(declaration(rule(".mantine-Modal-header"), "border-bottom"), "1px solid var(--shell-border)");
  assert.equal(declaration(rule(".mantine-Modal-header"), "background"), "var(--panel)");
  assert.equal(declaration(rule(".sf-modal-footer"), "border-top"), "1px solid var(--shell-border)");
  assert.equal(declaration(rule(".sf-modal-footer"), "background"), "var(--panel)");

  const titleRule = rule(".mantine-Modal-title");
  assert.match(declaration(titleRule, "font-size"), /^[\d.]+rem$/);
  assert.ok(px(declaration(titleRule, "font-size")) <= 20, "modal title stays within page heading scale");
  assert.equal(declaration(titleRule, "color"), "var(--text)");

  const bodyHeadingRule = rule(".sf-modal-body :where(h3)");
  assert.match(declaration(bodyHeadingRule, "font-size"), /^[\d.]+rem$/);
  assert.equal(declaration(bodyHeadingRule, "color"), "var(--text)");

  const shortViewport = mediaBlock("(max-height: 36rem)", css);
  assert.match(shortViewport, /\.sf-modal-shell\s*\{[^}]*overflow:\s*auto;/);
  assert.match(shortViewport, /\.sf-modal-body\s*\{[^}]*flex:\s*0 0 auto;[^}]*overflow:\s*visible;/);

  const closeRule = rule(".mantine-Modal-close");
  assert.equal(declaration(closeRule, "border"), "1px solid var(--control-border)");
  assert.equal(declaration(rule(".mantine-Modal-close:hover:not(:disabled)"), "border-color"), "var(--control-hover-border)");
  assert.equal(declaration(closeRule, "min-width"), "var(--target-min)");
  assert.equal(declaration(closeRule, "min-height"), "var(--target-min)");
  const focus = css.match(/^:is\(([^)]*)\):focus-visible\s*\{([^}]*)\}/m);
  assert.ok(focus[1].split(/,\s*/).includes(".mantine-CloseButton-root"), "shared :focus-visible ring covers .mantine-CloseButton-root");

  const narrow = mediaBlock("(max-width: 720px)", css.slice(css.indexOf("@media (max-width: 1100px)")));
  assert.match(narrow, /\.sf-modal-footer \.mantine-Button-root\s*\{[^}]*max-width:\s*100%;[^}]*height:\s*auto;/);
  assert.match(narrow, /\.sf-modal-footer \.mantine-Button-label\s*\{[^}]*white-space:\s*normal;[^}]*overflow:\s*visible;/);

  for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
    const colors = tokens(selector);
    for (const [label, fg, bg, floor] of [
      ["modal title on panel", colors["--text"], colors["--panel"], 4.5],
      ["modal close icon on rest", colors["--text"], colors["--btn-subtle-bg"], 4.5],
      ["modal close icon on hover", colors["--text"], colors["--btn-hover"], 4.5],
      ["modal close border on panel", colors["--control-border"], colors["--panel"], 3],
      ["modal close hover border on hover", colors["--control-hover-border"], colors["--btn-hover"], 3],
    ]) {
      const ratio = contrast(fg, bg);
      assert.ok(ratio >= floor, `${theme} ${label}: ${ratio.toFixed(2)}:1 (need >= ${floor}:1)`);
    }
  }
});

test("Mantine Table maps stripe, hover, border and header tokens to Sentinel palette", () => {
  const appearance = readFileSync(new URL("../frontend/appearance.js", import.meta.url), "utf8");
  assert.match(appearance, /"--table-border-color":\s*"var\(--shell-border\)"/);
  assert.match(appearance, /"--table-striped-color":\s*"var\(--panel2\)"/);
  assert.match(appearance, /"--table-hover-color":\s*"var\(--panel2\)"/);
  const tableRule = rule(".mantine-Table-table", controls);
  assert.equal(declaration(tableRule, "--table-border-color"), "var(--shell-border)");
  assert.equal(declaration(tableRule, "--table-striped-color"), "var(--panel2)");
  assert.equal(declaration(tableRule, "--table-hover-color"), "var(--panel2)");
  const thRule = rule(".mantine-Table-th", controls);
  assert.equal(declaration(thRule, "font-size"), "var(--ui-font-size-sm)");
  assert.equal(declaration(thRule, "color"), "var(--muted)");
  for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
    const colors = tokens(selector);
    for (const [name, fg, bg] of [
      ["table text on panel", colors["--text"], colors["--panel"]],
      ["table text on stripe", colors["--text"], colors["--panel2"]],
      ["table header on panel", colors["--muted"], colors["--panel"]],
    ]) {
      const ratio = contrast(fg, bg);
      assert.ok(ratio >= 4.5, `${theme} ${name}: ${ratio.toFixed(2)}:1`);
    }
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
  test(`${theme} Mantine Button and ActionIcon variants have clear affordance and readable contrast`, () => {
    const colors = tokens(selector);
    const panel = colors["--panel"];
    const minDefaultStep = theme === "light" ? 1.15 : 1.35;
    const minHoverStep = theme === "light" ? 1.10 : 1.25;
    const minSubtleStep = theme === "light" ? 1.08 : 1.12;

    // Default button: visibly distinct from --panel cards, crisp >=3:1 border, distinct hover, >=4.5:1 text.
    const defVars = emittedControlVars(Button, { variant: "default" }, "button");
    const defBg = resolveCssColor(defVars["--button-bg"], colors);
    const defHover = resolveCssColor(defVars["--button-hover"], colors);
    const defFg = resolveCssColor(defVars["--button-color"], colors);
    const defBd = resolveCssColor(defVars["--button-bd"], colors);
    assert.ok(defBg && contrast(defBg, panel) >= minDefaultStep,
      `${theme} default button fill vs --panel: ${contrast(defBg, panel).toFixed(2)}:1`);
    assert.ok(defHover && contrast(defHover, defBg) >= minHoverStep,
      `${theme} default button hover vs rest: ${contrast(defHover, defBg).toFixed(2)}:1`);
    assert.ok(defBd && contrast(defBd, panel) >= 3 && contrast(defBd, defBg) >= 3,
      `${theme} default button border >= 3:1 on panel and fill`);
    assert.ok(contrast(defFg, defBg) >= 4.5, `${theme} default button text on rest: ${contrast(defFg, defBg).toFixed(2)}:1`);
    assert.ok(contrast(defFg, defHover) >= 4.5, `${theme} default button text on hover: ${contrast(defFg, defHover).toFixed(2)}:1`);

    // Neutral outline button: clear >=3:1 border, subtle tinted rest surface, distinct hover, >=4.5:1 text.
    const outVars = emittedControlVars(Button, { variant: "outline" }, "button");
    const outBg = resolveCssColor(outVars["--button-bg"], colors);
    const outHover = resolveCssColor(outVars["--button-hover"], colors);
    const outFg = resolveCssColor(outVars["--button-color"], colors);
    const outBd = resolveCssColor(outVars["--button-bd"], colors);
    assert.ok(outBg && contrast(outBg, panel) >= minSubtleStep,
      `${theme} outline button rest fill vs --panel: ${contrast(outBg, panel).toFixed(2)}:1`);
    assert.ok(outBd && contrast(outBd, panel) >= 3 && contrast(outBd, outBg) >= 3,
      `${theme} outline button border >= 3:1 on panel and fill`);
    assert.ok(outHover && contrast(outHover, outBg) >= minHoverStep,
      `${theme} outline button hover vs rest: ${contrast(outHover, outBg).toFixed(2)}:1`);
    assert.ok(contrast(outFg, outBg) >= 4.5 && contrast(outFg, outHover) >= 4.5,
      `${theme} outline button text >= 4.5:1 on rest and hover`);

    // Subtle button (Sign out, Cancel request, row ActionIcons): resting fill + >=3:1 border + strong hover.
    const subVars = emittedControlVars(Button, { variant: "subtle" }, "button");
    const subBg = resolveCssColor(subVars["--button-bg"], colors);
    const subHover = resolveCssColor(subVars["--button-hover"], colors);
    const subFg = resolveCssColor(subVars["--button-color"], colors);
    const subBd = resolveCssColor(subVars["--button-bd"], colors);
    assert.ok(subBg && contrast(subBg, panel) >= minSubtleStep,
      `${theme} subtle button rest fill vs --panel: ${contrast(subBg, panel).toFixed(2)}:1`);
    assert.ok(subBd && contrast(subBd, panel) >= 3 && contrast(subBd, subBg) >= 3,
      `${theme} subtle button border >= 3:1 on panel and fill`);
    assert.ok(subHover && contrast(subHover, subBg) >= minHoverStep,
      `${theme} subtle button hover vs rest: ${contrast(subHover, subBg).toFixed(2)}:1`);
    assert.ok(contrast(subFg, subBg) >= 4.5 && contrast(subFg, subHover) >= 4.5,
      `${theme} subtle button text >= 4.5:1 on rest and hover`);

    // Primary filled button: bold accent fill vs --panel and >=4.5:1 text on rest & hover.
    const priVars = emittedControlVars(Button, { variant: "filled" }, "button");
    const priBg = resolveCssColor(priVars["--button-bg"], colors);
    const priHover = resolveCssColor(priVars["--button-hover"], colors);
    const priFg = resolveCssColor(priVars["--button-color"], colors);
    assert.ok(contrast(priBg, panel) >= 4.5, `${theme} primary button fill vs --panel: ${contrast(priBg, panel).toFixed(2)}:1`);
    assert.ok(contrast(priFg, priBg) >= 4.5, `${theme} primary button text on rest: ${contrast(priFg, priBg).toFixed(2)}:1`);
    assert.ok(contrast(priFg, priHover) >= 4.5, `${theme} primary button text on hover: ${contrast(priFg, priHover).toFixed(2)}:1`);

    // Destructive filled & outline buttons.
    const redFill = emittedControlVars(Button, { variant: "filled", color: "red" }, "button");
    const redFillBg = resolveCssColor(redFill["--button-bg"], colors);
    const redFillHover = resolveCssColor(redFill["--button-hover"], colors);
    const redFillFg = resolveCssColor(redFill["--button-color"], colors);
    assert.ok(contrast(redFillBg, panel) >= 4.5, `${theme} destructive filled vs --panel: ${contrast(redFillBg, panel).toFixed(2)}:1`);
    assert.ok(contrast(redFillFg, redFillBg) >= 4.5, `${theme} destructive filled text: ${contrast(redFillFg, redFillBg).toFixed(2)}:1`);
    assert.ok(contrast(redFillFg, redFillHover) >= 4.5, `${theme} destructive filled hover text: ${contrast(redFillFg, redFillHover).toFixed(2)}:1`);

    const redOut = emittedControlVars(Button, { variant: "outline", color: "red" }, "button");
    const redOutBg = resolveCssColor(redOut["--button-bg"], colors);
    const redOutHover = resolveCssColor(redOut["--button-hover"], colors);
    const redOutFg = resolveCssColor(redOut["--button-color"], colors);
    const redOutBd = resolveCssColor(redOut["--button-bd"], colors);
    assert.ok(redOutBg && redOutBg !== panel, `${theme} destructive outline has non-transparent resting tint`);
    assert.ok(redOutHover && redOutHover !== redOutBg && contrast(redOutHover, panel) > contrast(redOutBg, panel),
      `${theme} destructive outline hover intensifies resting fill`);
    assert.ok(redOutBd && contrast(redOutBd, panel) >= 4.5, `${theme} destructive outline border vs --panel`);
    assert.ok(contrast(redOutFg, redOutBg) >= 4.5, `${theme} destructive outline text: ${contrast(redOutFg, redOutBg).toFixed(2)}:1`);
    assert.ok(contrast(redOutFg, redOutHover) >= 4.5, `${theme} destructive outline hover text: ${contrast(redOutFg, redOutHover).toFixed(2)}:1`);

    for (const color of ["red", "green", "yellow"]) {
      const vars = emittedControlVars(Button, { variant: "outline", color }, "button");
      const border = resolveCssColor(vars["--button-bd"], colors);
      for (const surface of [panel, colors["--panel2"], resolveCssColor(vars["--button-bg"], colors)]) {
        assert.ok(contrast(border, surface) >= 3, `${theme} ${color} outline on ${surface}`);
      }
    }

    // Transparent link button stays underlined accent text.
    const linkVars = emittedControlVars(Button, { variant: "transparent" }, "button");
    assert.equal(linkVars["--button-bg"], "transparent");
    assert.equal(declaration(rule('.mantine-Button-root[data-variant="transparent"]', controls), "text-decoration"), "underline");
    assert.ok(contrast(resolveCssColor(linkVars["--button-color"], colors), panel) >= 4.5,
      `${theme} link button text >= 4.5:1`);

    // ActionIcon shares the same default/subtle button tokens and applies --ai-bg / --ai-hover in CSS.
    assert.equal(declaration(rule(".mantine-ActionIcon-root"), "background-color"), "var(--ai-bg, var(--btn-bg))");
    assert.equal(declaration(rule(".mantine-ActionIcon-root:hover:not(:disabled)"), "background-color"), "var(--ai-hover, var(--btn-hover))");
    const aiDef = emittedControlVars(ActionIcon, { variant: "default", "aria-label": "Edit" }, "ai");
    assert.equal(aiDef["--ai-bg"], defVars["--button-bg"]);
    assert.equal(aiDef["--ai-hover"], defVars["--button-hover"]);
    assert.equal(aiDef["--ai-bd"], defVars["--button-bd"]);
    const aiSub = emittedControlVars(ActionIcon, { variant: "subtle", "aria-label": "Copy" }, "ai");
    assert.equal(aiSub["--ai-bg"], subVars["--button-bg"]);
    assert.equal(aiSub["--ai-hover"], subVars["--button-hover"]);
    assert.equal(aiSub["--ai-bd"], subVars["--button-bd"]);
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
function rootScalePercent() {
  const htmlRule = rule("html", controls);
  const raw = declaration(htmlRule, "font-size");
  const match = raw?.match(/^([\d.]+)%$/);
  assert.ok(match, `expected html { font-size: <percent>%; } in controls.css, got ${raw}`);
  return Number(match[1]);
}
function px(value) {
  const match = String(value).match(/^([\d.]+)(rem|px)$/);
  assert.ok(match, `expected a rem/px length, got ${value}`);
  const rootPx = 16 * (rootScalePercent() / 100);
  return Number(match[1]) * (match[2] === "rem" ? rootPx : 1);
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
function mediaBlocks(query, source = css) {
  const prefix = `@media ${query} {`;
  const blocks = [];
  let offset = 0;
  while (true) {
    const start = source.indexOf(prefix, offset);
    if (start < 0) break;
    let depth = 0;
    let end = -1;
    for (let index = source.indexOf("{", start); index < source.length; index++) {
      if (source[index] === "{") depth++;
      if (source[index] === "}" && --depth === 0) {
        end = index;
        break;
      }
    }
    assert.ok(end >= 0, `unterminated @media ${query}`);
    blocks.push(source.slice(source.indexOf("{", start) + 1, end));
    offset = end + 1;
  }
  assert.ok(blocks.length > 0, `missing @media ${query}`);
  return blocks.join("\n");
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
  const percent = rootScalePercent();
  assert.ok(percent > 100 && percent <= 112.5, `root percentage scale ${percent}% stays slightly above 100%`);
  const shared = rule(":root", controls);
  const value = (name) => px(declaration(shared, name));
  assert.ok(value("--ui-font-size") > 14 && value("--ui-font-size") <= 16);
  assert.ok(value("--ui-font-size-sm") >= 13 && value("--ui-font-size-sm") <= 15);
  assert.ok(value("--control-height") > 30 && value("--control-height") <= 34);
  assert.ok(value("--compact-height") >= 24 && value("--compact-height") <= 28);
  assert.ok(value("--target-min") >= 24);
  assert.ok(value("--card-p") > 16 && value("--card-p") <= 18);
  assert.ok(value("--ui-gap") > 12 && value("--ui-gap") <= 14);
  assert.ok(value("--stat-value-size") > 20 && value("--stat-value-size") <= 23);
  assert.equal(declaration(rule("#content"), "gap"), "var(--ui-gap)");
  const heading = declaration(rule("#content h2"), "font-size");
  assert.ok(px(heading) <= 20, `page heading ${heading}`);
  assert.match(declaration(shared, "--dialog-gutter"), /^[\d.]+rem$/);
  const narrow = mediaBlock("(max-width: 720px), (pointer: coarse)", controls);
  assert.match(declaration(narrow, "--dialog-gutter"), /^(?:min\([\d.]+rem,\s*\d+px\)|[\d.]+rem)$/);
});

test("global UI scale uses percentage root sizing and rem typography without hard-coded px font sizes", () => {
  // Never pin html or :root font-size in px so browser default font size and zoom still scale proportionally.
  for (const [label, source] of [["controls.css", controls], ["style.css", css]]) {
    for (const [, selectors, body] of source.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
      if (/\b(?:html|:root)\b/.test(selectors)) {
        assert.doesNotMatch(body, /font-size:\s*[^;]*px\b/i, `${label} ${selectors.trim()} must not fix root font-size in px`);
      }
    }
    assert.doesNotMatch(source, /font-size:\s*[^;]*\b\d+(?:\.\d+)?px\b/i, `${label} must use rem/tokens for font-size`);
  }
  for (const script of ["app.js", "administration.js", "appearance.js", "charts.js", "list-controls.js"]) {
    const source = readFileSync(new URL(`../frontend/${script}`, import.meta.url), "utf8");
    assert.doesNotMatch(source, /fontSize:\s*["'][^"']*px["']/, `${script} must not hard-code px fontSize`);
  }
  assert.match(declaration(rule(".server-icon"), "width"), /^[\d.]+rem$/);
  assert.match(declaration(rule(".brand-mark"), "width"), /^[\d.]+rem$/);
  // Layout content cap stays intact; server rail geometry is tested by the #1122 rail test below.
  assert.equal(declaration(rule("#content"), "max-width"), "1440px");
});

test("compact controls keep a visible focus ring with 3:1 contrast on every surface", () => {
  const focus = css.match(/^:is\(([^)]*)\):focus-visible\s*\{([^}]*)\}/m);
  assert.ok(focus, "missing the shared :focus-visible rule");
  for (const control of [".mantine-Button-root", ".mantine-ActionIcon-root", ".mantine-Input-input", ".mantine-Checkbox-input", ".server-picker-trigger", ".menu button", ".tooltip-trigger", ".mantine-Notification-closeButton", ".table-scroll", "a", "summary"])
    assert.ok(focus[1].split(/,\s*/).includes(control), `focus ring must cover ${control}`);
  assert.match(focus[2], /outline:\s*2px solid var\(--accent\)/);
  assert.match(focus[2], /outline-offset:\s*2px/);
  const switchFocus = rule(".mantine-Switch-input:focus-visible + .mantine-Switch-track");
  assert.match(switchFocus, /outline:\s*2px solid var\(--accent\)/);
  assert.match(switchFocus, /outline-offset:\s*2px/);
  // No first-party rule removes the outline from a focused control.
  for (const [, selectors, body] of (css + controls).matchAll(/([^{}]*:focus(?:-visible|-within)?[^{}]*)\{([^}]*)\}/g))
    assert.doesNotMatch(body, /outline(?:-style)?:\s*(?:none|0)\b/, selectors.trim());
  for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
    const colors = tokens(selector);
    for (const surface of ["--bg", "--panel", "--panel2", "--input", "--hero", "--sidebar", "--side-panel", "--side-hover", "--selected", "--btn-bg", "--btn-hover", "--btn-subtle-bg"]) {
      const ratio = contrast(colors["--accent"], colors[surface]);
      assert.ok(ratio >= 3, `${theme} focus ring on ${surface}: ${ratio.toFixed(2)}:1`);
    }
  }
});

test("the smallest interactive controls keep 24px targets", () => {
  assert.equal(declaration(rule('.mantine-Button-root[data-size="xs"]', controls), "min-height"), "var(--target-min)");
  assert.equal(declaration(rule('.mantine-Button-root[data-size="sm"]', controls), "min-height"), "var(--compact-height)");
  assert.equal(declaration(rule(".mantine-Input-input", controls), "min-height"), "var(--input-height, var(--control-height))");
  assert.equal(declaration(rule(".mantine-Checkbox-input", controls), "width"), "var(--checkbox-size, var(--target-min))");
  assert.equal(declaration(rule(".mantine-Checkbox-input", controls), "height"), "var(--checkbox-size, var(--target-min))");
  assert.equal(declaration(rule(".mantine-Switch-track", controls), "min-height"), "var(--switch-height, var(--target-min))");
  assert.equal(declaration(rule(".server-picker-trigger"), "min-height"), "var(--compact-height)");
  assert.match(rule(".tooltip-trigger"), /min-height:\s*var\(--target-min\)/);
  assert.match(rule(".mantine-ActionIcon-root, .tooltip-trigger"), /min-width:\s*var\(--target-min\)/);
  assert.match(rule("#tabs button"), /min-height:\s*var\(--target-min\)/);
  assert.match(rule(".administration-badge"), /min-height:\s*var\(--target-min\)/);
  // No first-party rule pins a control below 24px.
  for (const [, selectors, body] of (css + controls).matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
    // Only rules whose subject (the last compound selector) is the control itself.
    const subjects = selectors.split(",").map((part) => part.trim().split(/\s+|>/).filter(Boolean).at(-1) ?? "");
    if (!subjects.some((subject) => !subject.includes("::") && /^(?:\.(?:mantine-Button-root|mantine-ActionIcon-root|mantine-Input-input|mantine-Checkbox-input|mantine-Switch-track|server-picker-trigger|tooltip-trigger)\b|button$)/.test(subject.replace(/^[^.]*(?=\.)/, "")))) continue;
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
      panel: colors["--panel"], "panel2 (zebra rows)": colors["--panel2"],
      "btn-bg (default button)": colors["--btn-bg"], "btn-hover (button hover)": colors["--btn-hover"],
      "btn-subtle-bg (subtle button)": colors["--btn-subtle-bg"],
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
    for (const [token, floor] of [["--accent", 3], ["--btn-hover-border", 3]])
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
  assert.match(iconCssRule(".mantine-ActionIcon-root:hover:not(:disabled)"), /background-color:\s*var\(--ai-hover,\s*var\(--btn-hover\)\)/);
  assert.match(iconCssRule(".mantine-ActionIcon-root:hover:not(:disabled)"), /border-color:\s*var\(--btn-hover-border\)/);
  assert.match(iconCssRule('[data-theme="dark"] :is(.mantine-Button-root, .mantine-ActionIcon-root)[data-variant="filled"] svg.icon'), /color:\s*inherit/);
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
const SETUP_LINK_TABS = ["server-enrollment", "rules", "commands", "logchannels"];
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

// Analytics dashboard (#587): series colors readable in both themes,
// no wrapping numbers and a one-column narrow layout.
for (const [theme, rootSelector, analyticsSelector] of [
  ["light", ":root", ".analytics-page"],
  ["dark", ':root[data-theme="dark"]', '[data-theme="dark"] .analytics-page'],
]) {
  test(`${theme} analytics series and secondary text stay readable on panels`, () => {
    const shell = tokens(rootSelector);
    const series = tokens(analyticsSelector);
    assert.equal(declaration(rule(".an-baseline, .an-gridline line"), "stroke"), "var(--shell-border)");
    const names = ["--an-warns", "--an-bans", "--an-spam", "--an-mod", "--an-timeouts", "--an-joins", "--an-leaves"];
    for (const name of names) {
      assert.ok(series[name], `${theme} defines ${name}`);
      // WCAG 1.4.11: chart marks need 3:1 against the panel they sit on.
      const ratio = contrast(series[name], shell["--panel"]);
      assert.ok(ratio >= 3, `${theme} ${name} on panel: ${ratio.toFixed(2)}:1`);
      assert.ok(contrast(series[name], shell["--panel2"]) >= 3, `${theme} ${name} on ranking track`);
    }
    assert.equal(new Set(names.map((name) => series[name].toLowerCase())).size, names.length, `${theme} series colors are distinct`);
    for (const selector of [".an-kpi-label", ".an-delta"])
      assert.match(rule(selector, css), /color:\s*var\(--muted\)/, selector);
    assert.ok(contrast(shell["--muted"], shell["--panel"]) >= 4.5, `${theme} muted labels`);
    assert.ok(contrast(shell["--warn"], shell["--panel"]) >= 4.5, `${theme} coverage badge`);
    assert.ok(contrast(shell["--accent-text"], shell["--accent"]) >= 4.5, `${theme} selected range`);
  });
}

test("analytics numbers never wrap and the grid collapses on narrow screens", () => {
  for (const selector of [".an-kpi-value", ".an-delta", ".an-rank-count", ".an-badge"])
    assert.match(rule(selector, css), /white-space:\s*nowrap/, selector);
  assert.match(rule(".an-kpi-body", css), /white-space:\s*nowrap/);
  assert.match(rule(".an-kpi-value", css), /font-variant-numeric:\s*tabular-nums/);
  // Headline numerals stay below the shared stat scale (no oversized numbers).
  assert.ok(px(declaration(rule(".an-kpi-value", css), "font-size")) <= 20);
  assert.match(rule(".an-kpis", css), /grid-template-columns:\s*repeat\(auto-fit,\s*minmax\(/);
  const narrow = mediaBlocks("(max-width: 720px)", css);
  assert.match(narrow, /\.an-grid\s*\{\s*grid-template-columns:\s*minmax\(0,\s*1fr\);/);
  assert.match(narrow, /\.an-span-4, \.an-span-5, \.an-span-7, \.an-span-12\s*\{\s*grid-column:\s*auto;/);
  const medium = mediaBlocks("(max-width: 1100px)", css);
  assert.match(medium, /\.an-span-5, \.an-span-7\s*\{\s*grid-column:\s*span 12;/);
});

// Database usage (#613): gauge fills and threshold marks keep 3:1 against their track,
// and captions stay readable.
for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
  test(`${theme} database usage fills, marks and captions stay readable`, () => {
    const colors = tokens(selector);
    const tones = Object.fromEntries([...css.matchAll(/\.du-tone-(\w+)\s*\{\s*--du-tone:\s*var\((--[\w-]+)\)/g)].map(([, tone, token]) => [tone, token]));
    assert.deepEqual(Object.keys(tones).sort(), ["accent", "bad", "muted", "ok", "warn"]);
    for (const [tone, token] of Object.entries(tones)) {
      // WCAG 1.4.11: a fill must stand out from the track it is drawn on.
      const ratio = contrast(colors[token], colors["--panel2"]);
      assert.ok(ratio >= 3, `${theme} ${tone} fill on track: ${ratio.toFixed(2)}:1`);
    }
    assert.match(rule(".du-gauge-mark", css), /background:\s*var\(--text\)/);
    assert.ok(contrast(colors["--text"], colors["--panel2"]) >= 3, `${theme} threshold marks`);
    // The empty track keeps a visible boundary on the card.
    assert.match(rule(".du-gauge-track, .du-share", css), /border:\s*1px solid var\(--input-border\)/);
    assert.ok(contrast(colors["--input-border"], colors["--panel"]) >= 3, `${theme} track boundary`);
    for (const caption of [".du-chip", ".du-metric-caption", ".du-facts dt", ".du-unknown"])
      assert.match(rule(caption, css), /color:\s*var\(--muted\)/, caption);
    assert.ok(contrast(colors["--muted"], colors["--panel"]) >= 4.5, `${theme} muted captions`);
    assert.match(rule(".du-stale", css), /color:\s*var\(--warn\)/);
    assert.ok(contrast(colors["--warn"], colors["--panel"]) >= 4.5, `${theme} stale warning`);
  });
}

test("Mantine CSS variables resolve to the single first-party token source of truth", () => {
  assert.doesNotMatch(appearanceSource, /#[\da-f]{3,8}\b/i, "appearance.js must not duplicate hex palette literals");
  assert.doesNotMatch(appearanceSource, /Inter,/, "appearance.js must reference --font-sans instead of duplicating the font stack");

  const emitted = emittedMantineVariables();
  const expected = {
    "--mantine-font-family": "var(--font-sans)",
    "--mantine-font-family-monospace": "var(--font-mono)",
    "--mantine-font-family-headings": "var(--font-sans)",
    "--mantine-font-size-xs": "calc(var(--ui-font-size-sm) * 12 / 13)",
    "--mantine-font-size-sm": "var(--ui-font-size-sm)",
    "--mantine-font-size-md": "var(--ui-font-size)",
    "--mantine-font-size-lg": "calc(var(--ui-font-size) * 18 / 14)",
    "--mantine-font-size-xl": "var(--stat-value-size)",
    "--mantine-line-height": "1.5",
    "--mantine-radius-default": "var(--radius-field)",
    "--mantine-radius-xs": "calc(var(--radius-field) * 0.5)",
    "--mantine-radius-sm": "var(--radius-field)",
    "--mantine-radius-md": "var(--radius-box)",
    "--mantine-radius-lg": "var(--radius-box)",
    "--mantine-radius-xl": "var(--radius-box)",
    "--mantine-spacing-xs": "calc(var(--ui-gap) * 0.5)",
    "--mantine-spacing-sm": "var(--ui-gap)",
    "--mantine-spacing-md": "var(--card-p)",
    "--mantine-spacing-lg": "calc(var(--card-p) * 1.25)",
    "--mantine-spacing-xl": "calc(var(--card-p) * 1.5)",
    "--mantine-color-body": "var(--panel)",
    "--mantine-color-text": "var(--text)",
    "--mantine-color-bright": "var(--text)",
    "--mantine-color-dimmed": "var(--muted)",
    "--mantine-color-placeholder": "var(--muted)",
    "--mantine-color-anchor": "var(--accent)",
    "--mantine-color-default": "var(--btn-bg)",
    "--mantine-color-default-hover": "var(--btn-hover)",
    "--mantine-color-default-color": "var(--text)",
    "--mantine-color-default-border": "var(--input-border)",
    "--mantine-color-disabled": "var(--panel2)",
    "--mantine-color-disabled-color": "var(--muted)",
    "--mantine-color-disabled-border": "var(--shell-border)",
    "--mantine-color-error": "var(--bad)",
    "--mantine-color-success": "var(--good)",
    "--mantine-primary-color-filled": "var(--accent)",
    "--mantine-primary-color-filled-hover": "var(--accent-hover)",
    "--mantine-primary-color-contrast": "var(--accent-text)",
    "--mantine-primary-color-light": "var(--selected)",
    "--mantine-primary-color-light-hover": "var(--side-hover)",
    "--mantine-primary-color-light-color": "var(--selected-text)",
    "--mantine-color-blue-filled": "var(--accent)",
    "--mantine-color-blue-filled-hover": "var(--accent-hover)",
    "--mantine-color-red-filled": "var(--bad)",
    "--mantine-color-red-filled-hover": "color-mix(in oklab, var(--bad) 90%, var(--panel))",
    "--mantine-color-green-filled": "var(--good)",
    "--mantine-color-green-filled-hover": "color-mix(in oklab, var(--good) 90%, var(--panel))",
    "--mantine-color-yellow-filled": "var(--warn)",
    "--mantine-color-yellow-filled-hover": "color-mix(in oklab, var(--warn) 90%, var(--panel))",
    "--mantine-color-gray-3": "var(--shell-border)",
    "--mantine-color-gray-4": "var(--input-border)",
    "--mantine-color-dark-4": "var(--shell-border)",
  };
  for (const [name, value] of Object.entries(expected)) {
    assert.equal(emitted[name], value, `Mantine variable ${name}`);
  }

  for (let i = 0; i <= 9; i++) {
    assert.ok(emitted[`--mantine-color-gray-${i}`], `missing --mantine-color-gray-${i}`);
    assert.ok(emitted[`--mantine-color-dark-${i}`], `missing --mantine-color-dark-${i}`);
  }

  // Every first-party custom property referenced by Mantine must exist in :root (and color tokens in both themes).
  const rootNames = new Set([
    ...[...rule(":root", css).matchAll(/(--[\w-]+):/g)].map(([, name]) => name),
    ...[...rule(":root", controls).matchAll(/(--[\w-]+):/g)].map(([, name]) => name),
  ]);
  const lightPalette = tokens(":root");
  const darkPalette = tokens(':root[data-theme="dark"]');
  for (const [name, value] of Object.entries(emitted)) {
    assert.doesNotMatch(value, /#[\da-f]{3,8}\b/i, `${name} must not hardcode hex values`);
    for (const [, ref] of value.matchAll(/var\((--[\w-]+)\)/g)) {
      assert.ok(rootNames.has(ref), `${name} references unknown token ${ref}`);
      if (ref in lightPalette) {
        assert.ok(ref in darkPalette, `${name} references ${ref}, which is missing from dark theme`);
      }
    }
  }
});

test("duplicate CSS resets are delegated to Mantine baseline and --focus is unified onto --accent", () => {
  assert.match(webuiStyleEntry, /@import "@mantine\/core\/styles\/baseline\.layer\.css";/);
  assert.match(mantineBaseline, /\*,\s*\*::before,\s*\*::after\s*\{\s*box-sizing:\s*border-box;\s*\}/);
  assert.match(mantineBaseline, /input,\s*button,\s*textarea,\s*select\s*\{\s*font:\s*inherit;\s*\}/);
  assert.match(mantineBaseline, /body,\s*:host\s*\{[^}]*margin:\s*0;[^}]*font-family:\s*var\(--mantine-font-family\);[^}]*font-size:\s*var\(--mantine-font-size-md\);[^}]*line-height:\s*var\(--mantine-line-height\);[^}]*color:\s*var\(--mantine-color-text\);/);

  assert.doesNotMatch(css, /^\*\s*\{\s*box-sizing:\s*border-box;\s*\}/m, "style.css must not duplicate box-sizing reset");
  assert.doesNotMatch(rule("html, body"), /(?:^|[;\s])margin\s*:/, "style.css must not duplicate body margin reset");
  assert.equal(rule("body").trim(), "background: var(--bg);", "body rule keeps only app-specific canvas background");
  assert.match(rule("html, body"), /min-height:\s*100dvh;/);
  assert.doesNotMatch(controls, /:where\(button, input, select, textarea\)\s*\{\s*font:\s*inherit;\s*\}/,
    "controls.css must not duplicate form font: inherit reset");

  assert.doesNotMatch(css + controls, /--focus\b|#4389e5/i, "stale --focus token must be consolidated onto --accent");
  assert.match(rule(".an-figure svg:focus-visible"), /outline:\s*2px solid var\(--accent\)/);
  assert.match(rule(".pa-sort:focus-visible"), /outline:\s*2px solid var\(--accent\)/);
});

test("pre-paint scripts sync both theme attributes and theme-color derives from --sidebar", async () => {
  for (const page of ["../frontend/index.html", "../frontend/administration/index.html"]) {
    const html = readFileSync(new URL(page, import.meta.url), "utf8");
    const pageDom = new JSDOM(html);
    const scriptEl = pageDom.window.document.querySelector("head > script");
    const styleEl = pageDom.window.document.querySelector('head > link[rel="stylesheet"]');
    assert.ok(scriptEl && styleEl, `${page} must include inline pre-paint script and stylesheet link`);
    assert.ok(
      (scriptEl.compareDocumentPosition(styleEl) & pageDom.window.Node.DOCUMENT_POSITION_FOLLOWING) !== 0,
      `${page} pre-paint script must run before stylesheet link`,
    );
    const scriptCode = scriptEl.textContent;
    pageDom.window.close();
    for (const [saved, systemDark, expected] of [
      ["light", true, "light"],
      ["dark", false, "dark"],
      [null, false, "light"],
      [null, true, "dark"],
    ]) {
      const dataset = {};
      vm.runInNewContext(scriptCode, {
        localStorage: { getItem: () => saved },
        matchMedia: () => ({ matches: systemDark }),
        document: { documentElement: { dataset } },
      });
      assert.equal(dataset.theme, expected, `${page} data-theme (${saved}, dark=${systemDark})`);
      assert.equal(dataset.mantineColorScheme, expected, `${page} data-mantine-color-scheme (${saved}, dark=${systemDark})`);
    }
  }

  const dom = new JSDOM(
    `<!doctype html><html><head><meta name="theme-color" content="#e0eeff"><style>${css}</style></head><body><div id="root"></div></body></html>`,
    { url: "https://ui.example.test", pretendToBeVisual: true },
  );
  const { window } = dom;
  const { document } = window;
  const prevWindow = globalThis.window;
  const prevDocument = globalThis.document;
  try {
    globalThis.window = window;
    globalThis.document = document;
    window.matchMedia = () => ({ matches: false, addEventListener() {}, removeEventListener() {} });
    const { createRoot } = await import("../tools/webui/node_modules/react-dom/client.js");
    const { flushSync } = await import("../tools/webui/node_modules/react-dom/index.js");
    const { useAppearance } = loadAppearance({ window, document });

    let api;
    function Probe() {
      api = useAppearance();
      return null;
    }
    const root = createRoot(document.getElementById("root"));
    flushSync(() => root.render(React.createElement(Probe)));
    assert.equal(document.documentElement.dataset.theme, "light");
    assert.equal(document.documentElement.dataset.mantineColorScheme, "light");
    assert.equal(document.querySelector('meta[name="theme-color"]').content, tokens(":root")["--sidebar"]);

    flushSync(() => api.setPreference("dark"));
    assert.equal(document.documentElement.dataset.theme, "dark");
    assert.equal(document.documentElement.dataset.mantineColorScheme, "dark");
    assert.equal(document.querySelector('meta[name="theme-color"]').content, tokens(':root[data-theme="dark"]')["--sidebar"]);

    flushSync(() => root.unmount());
    await new Promise((resolve) => setImmediate(resolve));
  } finally {
    globalThis.window = prevWindow;
    globalThis.document = prevDocument;
    dom.window.close();
  }
});

test("server rail enlarges icons in rem units while preserving compact picker icons and toggle contrast", () => {
  const railIcon = rule(".sf-srv-btn .server-icon");
  const railIconW = declaration(railIcon, "width");
  const railIconH = declaration(railIcon, "height");
  assert.match(railIconW, /rem$/, "rail server icon width uses rem");
  assert.match(railIconH, /rem$/, "rail server icon height uses rem");
  assert.ok(px(railIconW) > 24 && px(railIconH) > 24, `rail server icon enlarged above 24px (got ${railIconW} x ${railIconH})`);
  assert.equal(declaration(rule(".server-icon"), "width"), "1.25rem", "header server picker icon stays compact (1.25rem)");

  const railBtn = rule(".sf-srv-btn");
  assert.match(declaration(railBtn, "width"), /rem$/, "rail server button width uses rem");
  assert.ok(px(declaration(railBtn, "width")) >= 44, "rail server button accommodates larger icon");

  const toggle = rule(".sf-rail-toggle");
  assert.ok(px(declaration(toggle, "width")) >= 24 && px(declaration(toggle, "height")) >= 24, "rail toggle keeps >= 24px target");
  const focus = css.match(/^:is\(([^)]*)\):focus-visible\s*\{([^}]*)\}/m);
  assert.ok(focus[1].split(/,\s*/).includes(".sf-rail-toggle"), "shared :focus-visible ring covers .sf-rail-toggle");
  assert.match(rule(".sf-srv-name"), /text-overflow:\s*ellipsis/);

  for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
    const colors = tokens(selector);
    const pairs = [
      ["rail toggle icon/text on rest", colors["--side-text"], colors["--side-panel"], 4.5],
      ["rail toggle icon/text on hover", colors["--side-text"], colors["--side-hover"], 4.5],
      ["rail toggle border on sidebar", colors["--rail-border"], colors["--sidebar"], 3],
      ["rail brand name on sidebar", colors["--side-text"], colors["--sidebar"], 4.5],
      ["expanded server name on rest", colors["--text"], colors["--panel"], 4.5],
      ["expanded server name on hover", colors["--text"], colors["--side-hover"], 4.5],
      ["expanded set-up status on rest", colors["--good"], colors["--panel"], 4.5],
      ["expanded set-up status on hover", colors["--good"], colors["--side-hover"], 4.5],
      ["expanded pending status on rest", colors["--warn"], colors["--panel"], 4.5],
      ["expanded pending status on hover", colors["--warn"], colors["--side-hover"], 4.5],
      ["expanded active row text/status", colors["--accent-text"], colors["--accent"], 4.5],
      ["expanded active row hover text/status", colors["--accent-text"], colors["--accent-hover"], 4.5],
    ];
    for (const [label, fg, bg, floor] of pairs) {
      const ratio = contrast(fg, bg);
      assert.ok(ratio >= floor, `${theme} ${label}: ${ratio.toFixed(2)}:1 (need >= ${floor}:1)`);
    }
  }
});

test("frontend uses in-app confirmation modals instead of native browser dialogs", () => {
  for (const file of ["app.js", "administration.js", "appearance.js", "charts.js", "list-controls.js", "icons.js", "state.js"]) {
    const source = readFileSync(new URL(`../frontend/${file}`, import.meta.url), "utf8");
    assert.doesNotMatch(source, /\b(?:window\.)?(?:confirm|alert|prompt)\s*\(/, `${file} must not call native browser dialogs`);
  }
  const focus = css.match(/^:is\(([^)]*)\):focus-visible\s*\{([^}]*)\}/m);
  assert.ok(focus[1].split(/,\s*/).includes(".mantine-CloseButton-root"), "shared :focus-visible ring covers .mantine-CloseButton-root");
  assert.equal(declaration(rule(".sf-confirm-dialog"), "background"), "var(--panel)");
  assert.equal(declaration(rule(".sf-confirm-dialog"), "border"), "1px solid var(--shell-border)");
  assert.equal(declaration(rule(".sf-confirm-title"), "color"), "var(--text)");
  assert.equal(declaration(rule(".sf-confirm-message"), "color"), "var(--text)");
  for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
    const colors = tokens(selector);
    assert.ok(contrast(colors["--text"], colors["--panel"]) >= 4.5, `${theme} confirm dialog text on --panel`);
    assert.ok(contrast(colors["--text"], colors["--panel2"]) >= 4.5, `${theme} Sentinel list alternating row text`);
  }
});

test("every static class token in frontend markup has a CSS rule", () => {
  const defined = new Set();
  for (const [, cls] of (css + "\n" + controls).matchAll(/\.([a-zA-Z_-][a-zA-Z0-9_-]*)/g)) defined.add(cls);
  const stripTemplates = (text) => {
    let out = "";
    let depth = 0;
    for (let i = 0; i < text.length; i++) {
      if (text[i] === "$" && text[i + 1] === "{") {
        depth++;
        out += " ";
        i++;
      } else if (depth > 0 && text[i] === "{") {
        depth++;
      } else if (depth > 0 && text[i] === "}") {
        depth--;
      } else if (depth === 0) {
        out += text[i];
      }
    }
    return out;
  };
  const files = [
    "app.js", "administration.js", "charts.js", "list-controls.js", "appearance.js", "icons.js",
    "index.html", "administration/index.html",
  ];
  const undefinedTokens = [];
  for (const file of files) {
    const source = readFileSync(new URL(`../frontend/${file}`, import.meta.url), "utf8");
    const lines = source.split("\n");
    for (let i = 0; i < lines.length; i++) {
      const line = lines[i];
      const matches = [
        ...line.matchAll(/className:\s*(?:"([^"]*)"|`([^`]*)`|'([^']*)')/g),
        ...line.matchAll(/class="([^"]*)"/g),
      ];
      for (const m of matches) {
        const raw = stripTemplates(m[1] ?? m[2] ?? m[3]);
        for (const tok of raw.split(/\s+/).filter(Boolean)) {
          if (tok.endsWith("-")) continue;
          if (!defined.has(tok)) {
            undefinedTokens.push(`${file}:${i + 1} .${tok}`);
          }
        }
      }
    }
  }
  assert.deepEqual(undefinedTokens, [], `undefined frontend CSS classes: ${undefinedTokens.join(", ")}`);
});

test("Your servers enrollment rows and notices keep WCAG contrast in both themes", () => {
  assert.equal(declaration(rule(".sf-enrollment-name"), "color"), "var(--text)");
  assert.equal(declaration(rule(".sf-enrollment-meta"), "color"), "var(--muted)");
  assert.equal(declaration(rule(".sf-enrollment-detail.err"), "color"), "var(--bad)");
  assert.equal(declaration(rule(".sf-enrollment-filtered-empty"), "background"), "var(--panel2)");
  for (const [theme, selector] of [["light", ":root"], ["dark", ':root[data-theme="dark"]']]) {
    const colors = tokens(selector);
    assert.ok(contrast(colors["--muted"], colors["--panel"]) >= 4.5, `${theme} enrollment metadata on --panel`);
    assert.ok(contrast(colors["--muted"], colors["--panel2"]) >= 4.5, `${theme} enrollment metadata on --panel2`);
    assert.ok(contrast(colors["--bad"], colors["--panel"]) >= 4.5, `${theme} denied detail text on --panel`);
    assert.ok(contrast(colors["--bad"], colors["--panel2"]) >= 4.5, `${theme} denied detail text on --panel2`);
  }
});
