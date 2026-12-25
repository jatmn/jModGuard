#!/usr/bin/env node
import assert from "node:assert/strict";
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
