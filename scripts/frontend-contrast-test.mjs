import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";
import React, { useEffect, useState } from "../tools/webui/node_modules/react/index.js";
import { renderToStaticMarkup } from "../tools/webui/node_modules/react-dom/server.node.js";
import { MantineProvider, NativeSelect, Notifications } from "../tools/webui/mantine.js";

const controls = readFileSync(new URL("../frontend/controls.css", import.meta.url), "utf8");
const css = readFileSync(new URL("../frontend/style.css", import.meta.url), "utf8");
const appearanceSource = readFileSync(new URL("../frontend/appearance.js", import.meta.url), "utf8");

function loadAppearance() {
  const runnable = appearanceSource.replace(/^import .*;$/gm, "").replaceAll("export function", "function");
  return vm.runInNewContext(`${runnable}\n({ WebuiTheme })`, {
    React, useEffect, useState, MantineProvider, NativeSelect, Notifications,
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

test("dark command selection stays visible when keyboard focus moves", () => {
  const dark = tokens(':root[data-theme="dark"]');
  const selectedRow = resolveCssColor(declaration(rule(".sf-cmd-row-selected td"), "background"), dark);
  assert.equal(declaration(rule('[data-theme="dark"] .sf-cmd-row-selected td:first-child'), "box-shadow"), "inset 3px 0 var(--accent)");
  assert.ok(contrast(dark["--accent"], selectedRow) >= 3);
});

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

function statusColor(name) {
  const group = name === "info" ? ".badge-primary, .badge-info" : `.badge-${name}, .alert-${name}`;
  const body = rule(group, controls);
  const token = declaration(body, "--status-tone")?.match(/^var\((--[\w-]+)\)$/)?.[1];
  assert.ok(token, `missing color token for ${name}`);
  return token;
}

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
