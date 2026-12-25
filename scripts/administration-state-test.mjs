#!/usr/bin/env node
import assert from "./frontend-test-assert.mjs";
import path from "node:path";
import test from "node:test";
import vm from "node:vm";

import { JSDOM } from "../tools/webui/node_modules/jsdom/lib/api.js";
import React from "../tools/webui/node_modules/react/index.js";
import { createRoot as reactRoot } from "../tools/webui/node_modules/react-dom/client.js";
import { flushSync } from "../tools/webui/node_modules/react-dom/index.js";
import { afterEach } from "node:test";
import * as mantine from "../tools/webui/mantine.js";
import { bundleFrontendEntry } from "./frontend-test-loader.mjs";

const adminBundle = await bundleFrontendEntry({
  entryPath: path.resolve(import.meta.dirname, "../frontend/administration.js"),
  runtime: { React, mantine },
  footer: "Object.assign(globalThis, { ui, refresh, request });",
});
const NOW_SECONDS = 1800000000;
const pages = [];
afterEach(() => {
  mantine.notifications.clean();
  for (const { dom, roots } of pages.splice(0)) {
    globalThis.window = dom.window; globalThis.document = dom.window.document;
    globalThis.AbortController = dom.window.AbortController; globalThis.AbortSignal = dom.window.AbortSignal;
    for (const root of roots) flushSync(() => root.unmount());
    dom.window.close();
  }
});

function page(fetchImpl = () => new Promise(() => {}), { apiBase = "", origin = "https://ui.example.test", preview } = {}) {
  const dom = new JSDOM('<!doctype html><html><head><meta name="theme-color"></head><body><main id="content"></main></body></html>', { url: origin });
  const { window } = dom, { document } = window;
  Object.defineProperty(document, "visibilityState", { value: "visible", writable: true });
  Object.defineProperty(window, "localStorage", { get() { throw new Error("storage disabled"); } });
  if (preview) window.sessionStorage.setItem("jmodguard_preview", preview);
  window.JMODGUARD_WEBUI_SHA = "a".repeat(40);
  window.JMODGUARD_API_BASE = apiBase;
  window.matchMedia = () => ({ matches: false, addEventListener() {}, removeEventListener() {} });
  const roots = [];
  const timers = new Map();
  let nextTimer = 0;
  const createRoot = (container) => {
    globalThis.window = window; globalThis.document = document;
    const root = reactRoot(container); roots.push(root);
    return { render(element) {
      globalThis.window = window; globalThis.document = document;
      flushSync(() => root.render(element));
    } };
  };
  const context = vm.createContext({
    document, window,
    __jmgRuntime: { React, createRoot, flushSync, mantine },
    fetch: fetchImpl,
    setTimeout(callback, delay) { timers.set(++nextTimer, { callback, delay }); return nextTimer; },
    clearTimeout(id) { timers.delete(id); },
    Date: { now: () => NOW_SECONDS * 1000 },
  });
  pages.push({ dom, roots });
  vm.runInContext(adminBundle, context);
  return { context, elements: { get: id => document.getElementById(id) }, timers };
}

function run(script, context) {
  let result;
  flushSync(() => { result = vm.runInContext(script, context); });
  return result;
}

function fire(element, type) {
  globalThis.window = element.ownerDocument.defaultView;
  globalThis.document = element.ownerDocument;
  flushSync(() => element.dispatchEvent(new window.Event(type, { bubbles: true })));
  return new Promise(resolve => setImmediate(resolve));
}

function find(element, predicate) {
  if (predicate(element)) return element;
  for (const child of element.children) {
    const result = find(child, predicate);
    if (result) return result;
  }
  return null;
}

function textOf(element) {
  return element.textContent;
}

function record(component = "api") {
  const sha = "a".repeat(40);
  return {
    component, channel: "latest", cadence: "off",
    candidate: { component, channel: "latest", source_sha: "b".repeat(40),
      digest: "sha256:" + "b".repeat(64), release_id: "v1", published_at: "2026-09-23T00:00:00Z" },
    installed: null, checked_at: NOW_SECONDS, check_error: null,
    observed_at: NOW_SECONDS, state: "running", last_error: null,
    observed: { source_sha: sha, base_image_sha: sha, executable_sha256: "c".repeat(64),
      started_at: NOW_SECONDS, self_update_enabled: true },
  };
}

function componentCard(pageState, component) {
  const cards = pageState.elements.get("update-cards");
  const card = Array.from(cards.children).find((item) =>
    find(item, (child) => child.localName === "h2")?.textContent === component.toUpperCase());
  assert.ok(card);
  return card;
}

function updateButton(pageState, component, launcher = false) {
  const card = componentCard(pageState, component);
  return find(card, (item) => item.localName === "button" && item.textContent === (launcher ? "Update launcher" : component === "webui" ? "Update WebUI" : "Update"));
}

// The card's status badge (its SVG icon name, then its text), primary information, and technical details.
function badgeParts(badge) {
  const icon = find(badge, (item) => item.localName === "svg");
  assert.equal(icon?.getAttribute("aria-hidden"), "true", "status badge icons are decorative SVGs");
  return `${icon.getAttribute("data-icon")} ${textOf(badge)}`;
}
function cardParts(pageState, component) {
  const card = componentCard(pageState, component);
  return {
    badge: badgeParts(find(card, (item) => item.classList?.contains("administration-badge"))),
    content: textOf(find(card, (item) => item.classList?.contains("administration-info"))),
    details: textOf(find(card, (item) => item.localName === "details")),
  };
}

function render(pageState, item) {
  const snapshot = {
    launchers: { [item.component]: { state: "optional", installable: true, reason: "Optional launcher update" } },
    components: [item], compatibility: { [item.component]: { installable: true } },
    apply_enabled: true, unattended_enabled: false, webui_storage_configured: true,
  };
  run("ui.set({ snapshot: " + JSON.stringify(snapshot) + ", freshness: 'fresh', access: 'allowed' });", pageState.context);
}

test("owner update controls require a current installable candidate", () => {
  const view = page();
  const api = record();
  render(view, api);
  assert.equal(updateButton(view, "api").disabled, false);

  api.check_error = "registry unavailable";
  render(view, api);
  assert.equal(updateButton(view, "api").disabled, true);

  api.check_error = null;
  api.channel = "nightly";
  render(view, api);
  assert.equal(updateButton(view, "api").disabled, true);

  api.channel = "latest";
  api.checked_at = NOW_SECONDS - 7201;
  render(view, api);
  assert.equal(updateButton(view, "api").disabled, true);

  const webui = record("webui");
  webui.installed = { source_sha: webui.candidate.source_sha, digest: "sha256:" + "d".repeat(64) };
  render(view, webui);
  assert.equal(updateButton(view, "webui").disabled, true);
  const warning = textOf(view.elements.get("update-cards"));
  assert.match(warning, /different image digest/);
  assert.doesNotMatch(warning, /has different bytes/);
  webui.installed = { source_sha: "d".repeat(40), digest: "sha256:" + "d".repeat(64) };
  webui.previous = { source_sha: webui.candidate.source_sha, digest: "sha256:" + "e".repeat(64) };
  render(view, webui);
  assert.equal(updateButton(view, "webui").disabled, true);
  webui.state = "drift";
  webui.last_error = "Storage files differ";
  render(view, webui);
  assert.match(textOf(view.elements.get("update-cards")), /Storage drift: Storage files differ/);
});

test("Administration carries the configured API origin through reads, controls, and sign-in", () => {
  const calls = [];
  const fetchImpl = (url, options) => {
    calls.push({ url, method: options.method, credentials: options.credentials });
    return new Promise(() => {});
  };
  const remote = page(fetchImpl, { apiBase: "https://api.example.test/" });
  for (const path of ["/api/updates", "/api/updates/check", "/api/updates/install", "/api/updates/policy"]) {
    run(`request(${JSON.stringify(path)}, {})`, remote.context);
  }
  assert.deepEqual(calls, ["/api/updates", "/api/updates", "/api/updates/check", "/api/updates/install", "/api/updates/policy"].map((path) => ({
    url: `https://api.example.test${path}`, method: "POST", credentials: "include",
  })));
  assert.equal(remote.elements.get("sign-in-link").href,
    "https://api.example.test/login?return_to=https%3A%2F%2Fui.example.test");

  const localCalls = [];
  const local = page((url, options) => {
    localCalls.push({ url, credentials: options.credentials });
    return new Promise(() => {});
  });
  assert.deepEqual(localCalls, [{ url: "/api/updates", credentials: "include" }]);
  assert.equal(local.elements.get("sign-in-link").href, "https://ui.example.test/login?return_to=%2Fadministration%2Findex.html");
  assert.ok(local.elements.get("sign-in-link"));
});

test("owner cannot queue an already installed service release", () => {
  const view = page();
  const api = record();
  api.installed = { ...api.candidate };
  api.installed_launcher = { ...api.candidate };
  render(view, api);
  assert.equal(updateButton(view, "api").disabled, true);
  assert.equal(updateButton(view, "api", true).disabled, true);

  // A baked process with the same source SHA has no verified install digest,
  // but it already runs the available source; only the optional launcher remains.
  api.installed = null;
  api.installed_launcher = null;
  api.candidate.source_sha = api.observed.source_sha;
  render(view, api);
  assert.equal(updateButton(view, "api").disabled, true);
  assert.equal(updateButton(view, "api", true).disabled, false);

  // A WebUI owner can retry a same-digest publication to repair Storage.
  const webui = record("webui");
  webui.installed = { ...webui.candidate };
  render(view, webui);
  assert.equal(updateButton(view, "webui").disabled, false);
});

test("a directly deployed bot or API on the available source is up to date and cannot be updated again", () => {
  for (const component of ["bot", "api"]) {
    const view = page();
    const item = record(component);
    // A direct image deploy runs the base image's baked build and records no managed install.
    item.candidate.source_sha = item.observed.source_sha;
    render(view, item);
    const { badge, content, details } = cardParts(view, component);
    assert.equal(badge, "check-circle Up to date", component);
    assert.match(content, /Availability: up to date/, component);
    assert.doesNotMatch(content, /unverified/, component);
    assert.match(details, /Image digest: unverified/, component);
    assert.equal(updateButton(view, component).disabled, true, component);
  }
});

test("Update WebUI is disabled only while the WebUI card is up to date", () => {
  const view = page();
  const webui = record("webui");
  webui.installed = { ...webui.candidate };
  webui.observed.source_sha = webui.candidate.source_sha;
  render(view, webui);
  assert.equal(cardParts(view, "webui").badge, "check-circle Up to date");
  assert.equal(updateButton(view, "webui").disabled, true);

  // #578: Storage still serves an older release than the candidate.
  const stale = record("webui");
  stale.installed = { source_sha: stale.observed.source_sha, digest: "sha256:" + "d".repeat(64) };
  render(view, stale);
  assert.equal(cardParts(view, "webui").badge, "arrow-up-circle Update available");
  assert.equal(updateButton(view, "webui").disabled, false);
});

function response(value, status = 200) {
  return { status, ok: status === 200, json: async () => value };
}
function state(items) {
  return { launchers: Object.fromEntries(items.map((item) => [item.component, { state: "optional", installable: true, reason: "Optional launcher update" }])), components: items, compatibility: Object.fromEntries(items.map((item) => [item.component, { installable: true }])),
    apply_enabled: true, unattended_enabled: true, webui_storage_configured: true };
}

async function ready(fetchImpl, options) {
  const view = page(fetchImpl, options);
  await run("refresh()", view.context);
  return view;
}

test("check applies its returned snapshot and reports failures without leaving enabled stale controls", async () => {
  const api = record();
  let unavailable = false;
  const view = await ready(async (url) => {
    if (url === "/api/me") return response({ is_bot_owner: true });
    if (url === "/api/updates/check") {
      const candidate = { ...api.candidate, source_sha: "d".repeat(40), release_id: "v2" };
      return response(state([{ ...api, candidate }]));
    }
    if (unavailable) throw new Error("offline");
    return response(state([api]));
  });
  const check = find(view.elements.get("update-cards"), (item) => item.localName === "button" && item.textContent === "Check now");
  await fire(check, "click");
  assert.match(textOf(view.elements.get("update-cards")), /Available release: v2/);
  unavailable = true;
  await run("refresh()", view.context);
  assert.equal(updateButton(view, "api").disabled, true);
  assert.match(view.elements.get("update-status").textContent, /offline/);
  unavailable = false;
  await run("refresh()", view.context);
  assert.equal(updateButton(view, "api").disabled, false);
});

test("application, launcher and WebUI installs show pending and automatically reconcile completion", async () => {
  for (const [component, launcher] of [["api", false], ["bot", true], ["webui", false]]) {
    const item = record(component);
    const calls = [];
    const view = await ready(async (url, options) => {
      calls.push({ url, body: JSON.parse(options.body) });
      if (url === "/api/me") return response({ is_bot_owner: true });
      if (url === "/api/updates/install") {
        if (launcher) item.desired_launcher = item.candidate;
        else { item.state = "queued"; item.desired = item.candidate; }
        return response({ queued: true });
      }
      return response(state([item]));
    });
    await fire(updateButton(view, component, launcher), "click");
    assert.match(textOf(view.elements.get("update-cards")), /Update pending/);
    assert.equal(updateButton(view, component, launcher).disabled, true);
    assert.equal([...view.timers.values()][0].delay, 2000);
    if (launcher) item.installed_launcher = item.candidate;
    else { item.state = "running"; item.installed = item.candidate; item.observed.source_sha = item.candidate.source_sha; }
    await [...view.timers.values()][0].callback();
    assert.doesNotMatch(textOf(view.elements.get("update-cards")), /Update pending/);
    assert.doesNotMatch(view.elements.get("update-status").textContent, /Waiting for the component/);
    assert.equal([...view.timers.values()][0].delay, 30000);
    assert.equal(calls.filter((call) => call.url === "/api/me").length, 0);
    assert.equal(calls.find((call) => call.url === "/api/updates/install").body.launcher, launcher || undefined);
  }
});

test("authorization loss hides the controls and stops automatic polling", async () => {
  let lost = false;
  const view = await ready(async (url) => {
    if (url === "/api/me") return response({ is_bot_owner: true });
    return lost ? response({ error: "bot owner required" }, 403) : response(state([record()]));
  });
  lost = true;
  await run("refresh()", view.context);
  assert.equal(view.elements.get("updates"), null);
  assert.equal(view.elements.get("refresh-status"), null);
  assert.equal(view.timers.size, 0);
});

function findAll(element, predicate, found = []) {
  if (predicate(element)) found.push(element);
  for (const child of element.children || []) findAll(child, predicate, found);
  return found;
}

test("a policy save keeps the sibling field from the refresh it waits for", async () => {
  const item = record("bot");
  item.channel = "stable";
  item.cadence = "daily";
  let releaseRead;
  let block = false;
  let saved;
  const view = await ready(async (url, options) => {
    if (url === "/api/me") return response({ is_bot_owner: true });
    if (url === "/api/updates/policy") {
      saved = JSON.parse(options.body);
      Object.assign(item, saved);
      return response(state([item]));
    }
    if (block) { block = false; return new Promise((resolve) => { releaseRead = resolve; }); }
    return response(state([item]));
  });
  const [channel, cadence] = findAll(view.elements.get("update-cards"), (element) => element.localName === "select");
  block = true;
  const reading = run("refresh()", view.context);
  channel.value = "nightly";
  const savingChannel = fire(channel, "change");
  item.cadence = "weekly";
  releaseRead(response(state([item])));
  await Promise.all([reading, savingChannel]);
  assert.deepEqual(saved, { component: "bot", channel: "nightly", cadence: "weekly" });

  block = true;
  const readingAgain = run("refresh()", view.context);
  cadence.value = "monthly";
  const savingCadence = fire(cadence, "change");
  item.channel = "stable";
  releaseRead(response(state([item])));
  await Promise.all([readingAgain, savingCadence]);
  assert.deepEqual(saved, { component: "bot", channel: "stable", cadence: "monthly" });
});

test("an install uses the candidate from the refresh it waits for", async () => {
  let item = record("api");
  let releaseRead;
  let block = false;
  let submitted;
  const view = await ready(async (url, options) => {
    if (url === "/api/me") return response({ is_bot_owner: true });
    if (url === "/api/updates/install") {
      submitted = JSON.parse(options.body);
      return response({ queued: true });
    }
    if (block) { block = false; return new Promise((resolve) => { releaseRead = resolve; }); }
    return response(state([item]));
  });
  block = true;
  const reading = run("refresh()", view.context);
  const saving = fire(updateButton(view, "api"), "click");
  item = { ...item, candidate: { ...item.candidate, digest: "sha256:" + "f".repeat(64) } };
  releaseRead(response(state([item])));
  await Promise.all([reading, saving]);
  assert.equal(submitted.digest, item.candidate.digest);
});

test("a pending CDN purge keeps a reconciled WebUI release in Needs attention", () => {
  const view = page();
  const webui = record("webui");
  webui.installed = { ...webui.candidate };
  webui.observed = { ...webui.observed, source_sha: webui.candidate.source_sha };
  const show = (pending) => run("ui.set({ snapshot: " + JSON.stringify({
    components: [webui], compatibility: { webui: { installable: true } },
    apply_enabled: true, unattended_enabled: false, webui_storage_configured: true,
    webui_purge_pending: pending,
  }) + ", freshness: 'fresh', access: 'allowed' });", view.context);
  show(null);
  assert.match(textOf(view.elements.get("update-cards")), /Up to date/);
  assert.equal(updateButton(view, "webui").disabled, true);
  show("Bunny Pull Zone purge failed after 6 attempts");
  const text = textOf(view.elements.get("update-cards"));
  assert.match(text, /Needs attention/);
  assert.match(text, /CDN purge.*Pending: Bunny Pull Zone purge failed after 6 attempts\. Check now retries the purge\./);
  assert.equal(updateButton(view, "webui").disabled, false);
});

test("a signed-in Discord administrator sees only an access denial", async () => {
  const calls = [];
  const view = await ready(async (url, options) => {
    calls.push([url, options.method]);
    return response({ error: "only the configured owner can manage upgrades" }, 403);
  });
  assert.deepEqual(calls, [["/api/updates", "POST"]]);
  const content = view.elements.get("content");
  assert.match(content.textContent, /access required/i);
  assert.equal(content.querySelector("button, input, select, #updates"), null);
  assert.equal(content.querySelector("a").getAttribute("href"), "/");
  assert.equal(view.timers.size, 0);
});

test("an Administrator preview stays denied on the Administration page", async () => {
  const calls = [];
  const view = await ready(async (url, options) => {
    calls.push([url, options.headers["x-jmodguard-preview"]]);
    return options.headers["x-jmodguard-preview"]
      ? response({ error: "preview is read-only" }, 403)
      : response(state([record()]));
  }, { preview: "fixture-preview" });
  assert.deepEqual(calls, [["/api/updates", "fixture-preview"]]);
  assert.match(view.elements.get("content").textContent, /Owner access required/);
  assert.equal(view.elements.get("updates"), null);
});

test("schema upgrades expose the paired action and active pairs block independent installs", () => {
  const view = page();
  const api = record();
  api.observed.max_schema = 16;
  api.observed.guild_schema = 14;
  api.candidate.result_schema = 17;
  api.candidate.upgrade = { guild_schema: 15 };
  render(view, api);
  run(`ui.getSnapshot().snapshot.coordinated_upgrade_path = "/api/service-upgrade/recovery";
    ui.getSnapshot().snapshot.compatibility.api = { installable: false, reason: "schema changes require pairing" }; ui.set({ ...ui.getSnapshot() });`, view.context);
  assert.equal(updateButton(view, "api").disabled, true);
  const link = find(view.elements.get("update-cards"), item => item.localName === "a" && item.textContent.includes("together"));
  assert.ok(link?.href.endsWith("/api/service-upgrade/recovery"));
  assert.ok(find(view.elements.get("update-cards"), item => item.textContent.includes("both services will briefly stop")));
  run(`ui.getSnapshot().snapshot.compatibility.api.installable = true;
    ui.getSnapshot().snapshot.service_upgrade = { phase: "preparing", error: null }; ui.set({ ...ui.getSnapshot() });`, view.context);
  assert.equal(updateButton(view, "api").disabled, true);
  assert.equal(updateButton(view, "api", true).disabled, true);
});

test("normal update explains a required launcher step and separates optional launcher updates", () => {
  const view = page();
  render(view, record());
  run(`ui.getSnapshot().snapshot.launchers = { api: { state: "required_first", installable: false,
    reason: "Update will install the required launcher first, then the application." } }; ui.set({ ...ui.getSnapshot() });`, view.context);
  const card = view.elements.get("update-cards");
  assert.match(textOf(card), /required launcher first/);
  assert.ok(find(card, (node) => node.localName === "button" && node.textContent === "Update"));
  const advanced = find(card, (node) => node.localName === "details" && textOf(node).includes("Advanced launcher controls"));
  assert.ok(advanced);
  assert.equal(find(advanced, (node) => node.localName === "button").disabled, true);
  run(`ui.getSnapshot().snapshot.launchers.api = { state: "satisfied", installable: false,
    reason: "Current launcher supports this application; no launcher update is required." }; ui.set({ ...ui.getSnapshot() });`, view.context);
  assert.match(textOf(card), /no launcher update is required/);
  assert.equal(find(advanced, (node) => node.localName === "button").disabled, true);
  run(`ui.getSnapshot().snapshot.compatibility.api.installable = false;
    ui.getSnapshot().snapshot.launchers.api = { state: "optional", installable: true,
    reason: "Current launcher supports this application. A newer launcher is optional." }; ui.set({ ...ui.getSnapshot() });`, view.context);
  assert.equal(find(advanced, (node) => node.localName === "button").disabled, false,
    "launcher-only admission is independent of the bundled application's schema");
});


test("boot mismatch shows expected and actual startup independently of installed state", () => {
  const view = page();
  render(view, record());
  run(`ui.getSnapshot().snapshot.boot_mismatches = { api: {
    component: "api", running: "", expected: { release_id: "retained-release", source_sha: "expected-sha" },
    reason: "image signature rejected"
  } }; ui.set({ ...ui.getSnapshot() });`, view.context);
  let text = textOf(view.elements.get("update-cards"));
  assert.match(text, /Boot mismatch/);
  assert.match(text, /retained-release/);
  assert.match(text, /expected-sha/);
  assert.match(text, /Application stopped/);
  assert.match(text, /image signature rejected/);
  run(`ui.getSnapshot().snapshot.boot_mismatches.api.running = "baked-sha"; ui.set({ ...ui.getSnapshot() });`, view.context);
  text = textOf(view.elements.get("update-cards"));
  assert.match(text, /baked-sha/);
  assert.doesNotMatch(text, /Application stopped/);
  run(`ui.getSnapshot().snapshot.boot_mismatches = {}; ui.set({ ...ui.getSnapshot() });`, view.context);
  assert.doesNotMatch(textOf(view.elements.get("update-cards")), /Boot mismatch/);
});

test("Administration fields tell password managers to ignore them", () => {
  const view = page();
  render(view, record());
  const content = view.elements.get("content");
  assert.ok(content.querySelector("input#alert-channel-id"));
  for (const field of content.querySelectorAll("input, textarea")) {
    assert.equal(field.getAttribute("autocomplete"), "off");
    assert.ok(field.hasAttribute("data-1p-ignore"));
    assert.equal(field.getAttribute("data-lpignore"), "true");
    assert.ok(field.hasAttribute("data-bwignore"));
    assert.equal(field.getAttribute("data-form-type"), "other");
  }
});

test("owner Database backups tab creates exports, previews restore with typed confirmation, unlocks encrypted archives, and displays audit log", async () => {
  const calls = [];
  let jobPolls = 0;
  const backupOverview = {
    deployment: {
      core_schema_family: "jmodguard-core-1",
      core_schema_version: 36,
      guild_schema_family: "jmodguard-guild-1",
      guild_schema_version: 25,
      remote_database: false,
      evidence_backend: "local",
      evidence_enabled: true,
      configured_stores: [{ store_id: "0123456789abcdef0123456789abcdef", policy: { kind: "shared" }, schema_version: 25 }],
      size_cap_bytes: 4 * 1024 * 1024 * 1024,
      maintenance_active: false,
    },
    active_job: null,
    jobs: [],
    artifacts: [{
      id: "bak-1",
      kind: "export",
      filename: "jmodguard-backup-1-abcdef123456.jmgbak",
      created_at: "2026-12-03T10:00:00Z",
      created_at_unix: NOW_SECONDS - 60,
      archive_bytes: 2048,
      archive_sha256: "a".repeat(64),
      encrypted: false,
      core_schema_version: 36,
      guild_schema_versions: { "0123456789abcdef0123456789abcdef": 25 },
      evidence_included: true,
      evidence_objects: 2,
    }],
    audit: [{
      id: 1,
      created_at: NOW_SECONDS - 30,
      actor_user_id: "42",
      action: "export_created",
      core_schema_version: 36,
      guild_schema_versions: {},
      archive_checksum: "a".repeat(64),
      outcome: "success",
      detail: "size=2048 bytes",
    }],
  };

  const view = await ready(async (url, options = {}) => {
    calls.push({ url, body: options.body });
    if (url === "/api/owner/backups") return response(backupOverview);
    if (url === "/api/owner/backups/export") {
      return response({ job: { id: "job-exp-1", kind: "export", state: "running", phase: "exporting", message: "Exporting..." } });
    }
    if (url === "/api/owner/backups/jobs/job-exp-1") {
      jobPolls++;
      return response({ job: { id: "job-exp-1", kind: "export", state: "succeeded", phase: "complete", message: "Backup archive is ready to download." } });
    }
    if (url === "/api/owner/backups/restore/preview") {
      return response({ preview_id: "prev-1", encrypted: true, needs_password: true, archive_sha256: "b".repeat(64), archive_bytes: 1024 });
    }
    if (url === "/api/owner/backups/restore/unlock") {
      return response({
        preview_id: "prev-1",
        encrypted: true,
        needs_password: false,
        preview: {
          archive_sha256: "b".repeat(64),
          content_sha256: "c".repeat(64),
          archive_bytes: 1024,
          encrypted: true,
          product: "jmodguard",
          release_version: "0.2.4",
          created_at: "2026-12-03T10:00:00Z",
          created_at_unix: NOW_SECONDS - 100,
          compatible: true,
          refusal_reason: null,
          confirmation_phrase: "RESTORE BBBBBBBB",
          core: { archive_family: "jmodguard-core-1", archive_version: 35, live_version: 36, will_migrate: true, tables: 10, indexes: 10, triggers: 0, views: 0, archive_rows: 42, live_rows: 50, part_sha256: "d".repeat(64) },
          guild_stores: [{ store_id: "0123456789abcdef0123456789abcdef", policy: { kind: "shared" }, archive_family: "jmodguard-guild-1", archive_version: 25, live_version: 25, will_migrate: false, matched_live_store: true, tables: 20, indexes: 20, triggers: 40, views: 0, archive_rows: 10, live_rows: 12, part_sha256: "e".repeat(64) }],
          evidence: { included: true, object_count: 1, total_bytes: 512, live_backend: "local", part_sha256: "f".repeat(64) },
          warnings: ["Restoring this backup replaces EVERY hosted Discord server on this deployment, not just one."],
        },
      });
    }
    if (url === "/api/owner/backups/restore/apply") {
      return response({ job: { id: "job-res-1", kind: "restore", state: "running", phase: "entering_maintenance", message: "Entering maintenance..." } });
    }
    if (url === "/api/owner/backups/jobs/job-res-1") {
      return response({ job: { id: "job-res-1", kind: "restore", state: "succeeded", phase: "complete", message: "Restore completed." } });
    }
    return response(state([record()]));
  });

  const setReactProp = (element, event) =>
    flushSync(() => element[Object.keys(element).find(k => k.startsWith("__reactProps"))].onChange(event));

  // Switch to Database backups tab.
  await fire(view.elements.get("admin-tab-backups"), "click");
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(view.elements.get("admin-title").textContent, "Database backups");
  assert.ok(view.elements.get("backups"));
  assert.equal(view.elements.get("backup-include-evidence").checked, true);
  assert.match(textOf(view.elements.get("backup-audit-rows")), /export_created/);

  // Create encrypted backup and confirm password field is cleared immediately.
  const expPass = view.elements.get("backup-export-password");
  setReactProp(expPass, { target: { value: "my-archive-pass" } });
  await fire(view.elements.get("backup-create-btn"), "click");
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(view.elements.get("backup-export-password").value, "", "export password must be cleared immediately");
  const exportCall = calls.find(c => c.url === "/api/owner/backups/export");
  assert.deepEqual(JSON.parse(exportCall.body), { include_evidence: true, password: "my-archive-pass" });

  // Run scheduled backup poll timer to completion.
  const pollTimers = [...view.timers.values()].filter(t => t.delay === 500);
  assert.ok(pollTimers.length > 0);
  await pollTimers.at(-1).callback();
  assert.equal(jobPolls, 1);

  // Select file -> preview -> encrypted unlock -> typed confirmation gates Apply button!
  setReactProp(view.elements.get("backup-restore-file"), { target: { files: [new Uint8Array([1, 2, 3])] } });
  await fire(view.elements.get("backup-preview-btn"), "click");
  await new Promise(resolve => setImmediate(resolve));
  assert.ok(view.elements.get("backup-unlock-panel"), "encrypted archive must prompt for unlock password");

  setReactProp(view.elements.get("backup-unlock-password"), { target: { value: "unlock-pass" } });
  await fire(view.elements.get("backup-unlock-btn"), "click");
  await new Promise(resolve => setImmediate(resolve));
  assert.ok(view.elements.get("backup-preview-panel"), "preview panel must appear after unlock");
  assert.match(textOf(view.elements.get("backup-preview-panel")), /EVERY hosted Discord server/);
  assert.equal(view.elements.get("backup-apply-btn").disabled, true, "Apply must stay disabled until exact typed confirmation");

  // Wrong confirmation keeps Apply disabled.
  setReactProp(view.elements.get("backup-confirm-input"), { target: { value: "RESTORE WRONG" } });
  assert.equal(view.elements.get("backup-apply-btn").disabled, true);

  // Exact typed confirmation enables Apply and submits restore.
  setReactProp(view.elements.get("backup-confirm-input"), { target: { value: "RESTORE BBBBBBBB" } });
  assert.equal(view.elements.get("backup-apply-btn").disabled, false);
  await fire(view.elements.get("backup-apply-btn"), "click");
  await new Promise(resolve => setImmediate(resolve));
  const applyCall = calls.find(c => c.url === "/api/owner/backups/restore/apply");
  assert.deepEqual(JSON.parse(applyCall.body), { preview_id: "prev-1", confirmation: "RESTORE BBBBBBBB" });
});
