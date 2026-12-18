#!/usr/bin/env node
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { init, parse } from "../tools/webui/node_modules/es-module-lexer/dist/lexer.js";
import { packageWebui } from "./package-webui.mjs";

await init;

const repo = path.resolve(import.meta.dirname, "..");
const sha = "a".repeat(40);

test("WebUI package has immutable references and both entry pages", () => {
  const scratch = fs.mkdtempSync(path.join(process.env.TMPDIR || os.tmpdir(), "jmodguard-webui-package-"));
  try {
    fs.cpSync(path.join(repo, "dist", "frontend"), path.join(scratch, "dist", "frontend"), { recursive: true });
    packageWebui(scratch, sha);
    const out = path.join(scratch, "dist", "webui");
    const assets = path.join(out, "assets", "releases", sha);
    const root = fs.readFileSync(path.join(out, "index.html"), "utf8");
    const admin = fs.readFileSync(path.join(out, "administration/index.html"), "utf8");
    const prefix = `/assets/releases/${sha}`;
    assert.deepEqual(fs.readdirSync(assets).sort(), ["administration.js", "style.css", "webui-runtime.js", "workspace.js"]);
    for (const [html, entry] of [[root, "workspace.js"], [admin, "administration.js"]]) {
      assert.doesNotMatch(html, /https?:\/\/|type=["']importmap["']|\bimport\s*\(/);
      assert.ok(html.includes(`<script type="module" src="${prefix}/${entry}">`));
      assert.ok(html.includes(`<link rel="stylesheet" href="${prefix}/style.css">`));
      assert.ok(html.split("</head>")[0].includes(`<link rel="modulepreload" href="${prefix}/webui-runtime.js">`));
      for (const match of html.matchAll(/(?:src|href)=["']([^"']+)["']/g)) {
        const url = match[1];
        if (!/\.(?:js|css)$/.test(url)) continue;
        assert.ok(url.startsWith(prefix + "/"), url);
        assert.ok(fs.statSync(path.join(out, url)).isFile(), url);
      }
    }
    for (const name of ["workspace.js", "administration.js", "webui-runtime.js"]) {
      const js = fs.readFileSync(path.join(assets, name), "utf8");
      const dependencies = parse(js)[0];
      if (name === "webui-runtime.js") assert.deepEqual(dependencies, []);
      else {
        assert.match(js, new RegExp(sha));
        assert.deepEqual(dependencies.map(({ type, specifier }) => [type, specifier]), [["static", "./webui-runtime.js"]]);
      }
      assert.doesNotMatch(js, /https?:\/\/(?:esm\.sh|cdn\.jsdelivr\.net)/);
    }
    const css = fs.readFileSync(path.join(assets, "style.css"), "utf8");
    assert.doesNotMatch(css, /@import\b/);
    const mantineLicense = fs.readFileSync(path.join(repo, "tools/webui/node_modules/@mantine/core/LICENSE"), "utf8");
    assert.ok(css.includes(mantineLicense));
    assert.ok(fs.readFileSync(path.join(assets, "webui-runtime.js"), "utf8").includes(mantineLicense));
    const projectLicense = fs.readFileSync(path.join(repo, "LICENSE.md"), "utf8");
    for (const name of ["workspace.js", "administration.js", "webui-runtime.js", "style.css"]) {
      const asset = fs.readFileSync(path.join(assets, name), "utf8");
      assert.ok(asset.includes(projectLicense), name + " must include the complete project license");
    }
    assert.throws(() => packageWebui(scratch, "bad"));
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true });
  }
});

test("both entries share React DOM without pulling workspace features into Administration", () => {
  const { js } = JSON.parse(fs.readFileSync(path.join(repo, "dist/webui-metafile.json"), "utf8"));
  const runtime = js.outputs["dist/frontend/webui-runtime.js"];
  const contributions = output => Object.keys(output.inputs).filter(input => output.inputs[input].bytesInOutput > 0);
  assert.ok(contributions(runtime).some(input => /react-dom\/cjs\/react-dom-client\.production\.js$/.test(input)));
  assert.ok(contributions(runtime).some(input => /@mantine\/core\/esm\/core\/MantineProvider\/MantineProvider\.mjs$/.test(input)));
  const runtimeJs = fs.readFileSync(path.join(repo, "dist/frontend/webui-runtime.js"), "utf8");
  const reactDomLicense = fs.readFileSync(path.join(repo, "tools/webui/node_modules/react-dom/LICENSE"), "utf8");
  assert.ok(runtimeJs.includes(reactDomLicense));
  for (const name of ["app.js", "administration.js"]) {
    const output = js.outputs[`dist/frontend/${name}`];
    assert.deepEqual(output.imports.map(({ path }) => path), ["dist/frontend/webui-runtime.js"]);
    assert.ok(contributions(output).every(input => !input.includes("/react-dom/")));
  }
  const workspaceOnly = contributions(js.outputs["dist/frontend/app.js"]);
  const directAdmin = [...contributions(runtime), ...contributions(js.outputs["dist/frontend/administration.js"])];
  for (const input of ["frontend/app.js", "frontend/charts.js"]) {
    assert.ok(workspaceOnly.includes(input), input);
    assert.ok(!directAdmin.includes(input), input);
  }
});

// Inspect emitted contributions, not just named imports in the source adapter.
test("WebUI ships Mantine components without the retired UI libraries", () => {
  const { js, css } = JSON.parse(fs.readFileSync(path.join(repo, "dist/webui-metafile.json"), "utf8"));
  // Keep the Node suite's isolation and timeout contract. Parse Bun's JSONC
  // lock with the package manager and check nested resolutions as well.
  const locked = JSON.parse(execFileSync("bun", [
    "-e", 'console.log(JSON.stringify(Object.keys(Bun.JSONC.parse(await Bun.file("bun.lock").text()).packages)))',
  ], { cwd: path.join(repo, "tools/webui"), encoding: "utf8" }));
  const retired = /node_modules\/(?:daisyui|@headlessui\/react|@tanstack)(?:\/|$)/;
  for (const name of locked) assert.doesNotMatch(name, /(?:^|\/)(?:daisyui|@headlessui\/react|@tanstack)(?:\/|$)/);
  for (const name of Object.keys(css.inputs)) assert.doesNotMatch(name, retired);
  for (const input of Object.keys(js.inputs)) assert.doesNotMatch(input, retired);
  const emitted = new Set();
  for (const output of Object.values(js.outputs)) {
    for (const [input, { bytesInOutput }] of Object.entries(output.inputs)) {
      if (!bytesInOutput) continue;
      emitted.add(input);
    }
  }
  for (const name of ["ActionIcon", "Badge", "Button", "Checkbox", "Input", "Modal", "NativeSelect", "Notification", "Paper", "Progress", "Switch", "Table", "TextInput", "Textarea", "Tooltip", "UnstyledButton"]) {
    assert.ok([...emitted].some((file) => file.includes(`/@mantine/core/esm/components/${name}/`)), name);
  }
  assert.ok([...emitted].some((file) => file.includes("/@mantine/notifications/esm/Notifications.mjs")), "Notifications");
});

test("WebUI CSS retains used widgets and excludes unused component families", () => {
  const css = fs.readFileSync(path.join(repo, "dist/frontend/style.css"), "utf8");
  for (const name of ["alert", "badge", "menu", "sf-card", "sf-card-body", "sf-empty-panel", "sf-modal-footer", "an-kpis"]) {
    assert.ok(new RegExp("\\." + name + "(?=[^a-zA-Z0-9_-])").test(css), "missing " + name);
  }
  for (const name of ["alert-info", "btn", "card", "card-actions", "card-body", "card-border", "card-title", "checkbox", "grid", "hero", "hero-content", "hero-copy", "input", "list", "list-col-grow", "list-row", "modal", "modal-action", "modal-box", "modal-overlay", "ok", "select", "standalone-action", "stat", "stats", "table", "table-zebra", "textarea", "toggle"]) {
    assert.ok(!new RegExp("\\." + name + "(?=[^a-zA-Z0-9_-])").test(css), `retired/unused .${name} must not be emitted`);
  }
  assert.ok(css.includes(".table-scroll{"), "horizontal table scroll wrapper must stay emitted");
  for (const name of ["carousel", "chat", "countdown", "dock", "drawer", "rating", "timeline"]) {
    assert.ok(!new RegExp("\\." + name + "(?=[^a-zA-Z0-9_-])").test(css), "unused " + name);
  }
  // Selective imports keep unused Mantine component styles out of the release.
  const { css: metadata } = JSON.parse(fs.readFileSync(path.join(repo, "dist/webui-metafile.json"), "utf8"));
  assert.ok(!Object.keys(metadata.inputs).some((name) => /@mantine\/core\/styles(?:\.layer)?\.css$/.test(name)));
  assert.ok(!Object.keys(metadata.inputs).some((file) => file.endsWith("/@mantine/core/styles/Combobox.layer.css")), "unused Mantine CSS Combobox must not be emitted");
  for (const name of ["ActionIcon", "Button", "Checkbox", "CloseButton", "InlineInput", "Input", "Modal", "ModalBase", "Overlay", "Paper", "Switch", "Table"]) {
    assert.ok(Object.keys(metadata.inputs).some((file) => file.endsWith(`/@mantine/core/styles/${name}.layer.css`)), "missing Mantine CSS " + name);
  }
  for (const name of ["bg-base-100", "bg-base-200", "bg-base-300", "rounded-box", "rounded-t-box", "rounded-selector", "text-secondary", "text-warning"]) {
    assert.ok(!css.includes("." + name), "unused theme utility " + name);
  }
});
