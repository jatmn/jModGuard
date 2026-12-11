import assert from './frontend-test-assert.mjs';
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { test as nodeTest, afterEach, after } from 'node:test';
import { fileURLToPath } from 'node:url';
import { renderToStaticMarkup } from '../tools/webui/node_modules/react-dom/server.node.js';
import { JSDOM } from '../tools/webui/node_modules/jsdom/lib/api.js';
import React from '../tools/webui/node_modules/react/index.js';
import { bundleFrontendEntry, bundleFrontendExports } from './frontend-test-loader.mjs';

const shardSpec = process.env.JMODGUARD_TEST_SHARD ?? '';
let shardIndex = 1;
let shardTotal = 1;
if (shardSpec !== '') {
  const shardMatch = /^([1-9]\d*)\/([1-9]\d*)$/.exec(shardSpec);
  if (!shardMatch) {
    throw new Error(`invalid JMODGUARD_TEST_SHARD=${shardSpec}`);
  }
  shardIndex = Number(shardMatch[1]);
  shardTotal = Number(shardMatch[2]);
  if (shardIndex > shardTotal) {
    throw new Error(`invalid JMODGUARD_TEST_SHARD=${shardSpec}`);
  }
}
let registeredTestIndex = 0;
export function test(name, ...rest) {
  const idx = registeredTestIndex++;
  if (shardTotal > 1 && idx % shardTotal !== shardIndex - 1) return;
  return nodeTest(name, ...rest);
}
test.skip = nodeTest.skip;
test.only = nodeTest.only;
test.todo = nodeTest.todo;

// Keep the host implementations before the harness installs jsdom globals and its fixture clock.
export const { WebSocket: NodeWebSocket, Event: NodeEvent, AbortSignal: NodeAbortSignal } = globalThis;
const bootDom = new JSDOM('<html><body></body></html>', { pretendToBeVisual: true });
activate(bootDom.window);
const { createRoot: reactRoot } = await import('../tools/webui/node_modules/react-dom/client.js');
const { flushSync } = await import('../tools/webui/node_modules/react-dom/index.js');
const { config: transitionConfig } = (await import('../tools/webui/node_modules/react-transition-group/cjs/index.js')).default;
transitionConfig.disabled = true;
export const mantine = await import('../tools/webui/mantine.js');
export { React, renderToStaticMarkup };
const baseRuntime = { React, mantine };

const appBundle = await bundleFrontendEntry({
  entryPath: fileURLToPath(new URL('../frontend/app.js', import.meta.url)),
  runtime: baseRuntime,
  stripExact: '\ncapturePreviewToken();\nroot.render(h(App));\ninit();\n',
  testHooks: [
    { fileSuffix: 'frontend/enrollment-model.js', exportName: 'rankedManagedServerPage', hookName: 'onManagedServerRanking' },
    { fileSuffix: 'frontend/charts.js', exportName: 'ResourceChart', hookName: 'onResourceChartRender' },
    { fileSuffix: 'frontend/ui-primitives.js', exportName: 'PagedTable', hookName: 'wrapPagedTable', mode: 'wrap' },
  ],
  footer: `
import {
  COMMAND_BEHAVIORS as __jmgCommandBehaviors,
  PLAN_STEP_LABELS as __jmgPlanStepLabels,
  planStepFor as __jmgPlanStepFor,
} from "./command-model.js";
import {
  buildCustomRuleSaveBody as __jmgBuildCustomRuleSaveBody,
  isCustomRuleId as __jmgIsCustomRuleId,
  newCustomRuleDraft as __jmgNewCustomRuleDraft,
  spamConfigured as __jmgSpamConfigured,
} from "./rule-model.js";
import {
  ListControls as __jmgListControls,
  ListEmptyRow as __jmgListEmptyRow,
  ListSortHeading as __jmgListSortHeading,
  useListControls as __jmgUseListControls,
} from "./list-controls.js";
import { parseSnowflake as __jmgParseSnowflake, splitIds as __jmgSplitIds } from "./snowflake.js";
__jmgOut.value = {
  app: {confirmUi, ListControls: __jmgListControls, ListSortHeading: __jmgListSortHeading, ListEmptyRow: __jmgListEmptyRow, useListControls: __jmgUseListControls, state, api, init, logout, toast, downloadPrivate, submitBotAction, applyQueuedLogChannel, reconcileQueuedLogChannel, scheduleLogChannelReconcile, actionReconcileDelays, tabActions, tabBans, tabKnownBadImages, tabKnownSpam, tabMembers, tabCases, tabTemplates, tabLogChannels, tabAnalytics, restoreWorkspace, persistWorkspace, workspaceKey, loadConfig, applyConfigPatch, handleEvent, tabDashboard, tabSettings, renderTab, ruleCard: rulesUi.ruleCard, spamConfigured: __jmgSpamConfigured, editRule, editCommand, currentDrafts, navigate, capturePreviewToken, currentPreviewToken, returnFromPreview, parseSnowflake: __jmgParseSnowflake, splitIds: __jmgSplitIds, handleAuthLoss, markDirty, isDirty: () => (ui.getSnapshot().edits === "dirty"), resetDirty: () => { ui.set({ edits: "clean" }); }, isBusy: () => (ui.getSnapshot().activity === "busy"), OwnerTools, TabOwnerServers, TabDeletions, TabOwnerDeletions, buildCustomRuleSaveBody: __jmgBuildCustomRuleSaveBody, newCustomRuleDraft: __jmgNewCustomRuleDraft, isCustomRuleId: __jmgIsCustomRuleId, COMMAND_BEHAVIORS: __jmgCommandBehaviors, PLAN_STEP_LABELS: __jmgPlanStepLabels, planStepFor: __jmgPlanStepFor},
  WebuiTheme,
  setMainView: () => ui.set({ view: "main-view" }),
  renderRoot: () => root.render(h(App)),
  instrumentDraftRenders: (count) => {
    const originalTextarea = FieldTextarea, originalSelect = FieldSelect, originalServerPicker = ServerPicker;
    FieldTextarea = (props) => { count(props.draftKey); return originalTextarea(props); };
    FieldSelect = (props) => { count(props.draftKey); return originalSelect(props); };
    ServerPicker = (props) => { count('sidebar'); return originalServerPicker(props); };
  },
  instrumentMemberRowRenders: (count) => {
    __jmgTestHooks.wrapPagedTable = (original, { renderRow, ...props }) => h(original, {
      ...props, renderRow: renderRow && ((...args) => { count(); return renderRow(...args); }),
    });
  },
  instrumentManagedServerRankings: (observe) => {
    __jmgTestHooks.onManagedServerRanking = observe;
  },
  instrumentResourceChartRenders: (count) => {
    __jmgTestHooks.onResourceChartRender = count;
  },
};`,
});

const createFrontendApp = new Function(
  'document', 'window', 'location', 'history',
  '__jmgRuntime', '__jmgTestHooks',
  'fetch', 'console', 'AbortController', 'URLSearchParams', 'URL', 'Blob', 'Event', 'Date', 'JSON',
  'setTimeout', 'clearTimeout', 'setInterval', 'clearInterval',
  'confirm', 'alert', 'prompt', 'crypto', 'navigator',
  `const __jmgOut = { value: null };\n${appBundle}\nreturn __jmgOut.value;`,
);

const chartHelpersBundle = await bundleFrontendExports(
  fileURLToPath(new URL('../frontend/charts.js', import.meta.url)),
  ['formatCount', 'formatExact', 'formatDelta', 'niceTicks', 'dayTickIndices', 'heatLevel', 'layoutTicks', 'horizontalTicks', 'KpiTile', 'RangeSelector'],
  baseRuntime,
);
export const createChartHelpers = new Function(
  '__jmgRuntime',
  `const __jmgExports = {};\n${chartHelpersBundle}\nreturn __jmgExports;`,
);

const iconSetBundle = await bundleFrontendExports(
  fileURLToPath(new URL('../frontend/icons.js', import.meta.url)),
  ['ICON_PATHS', 'ICON_INTENTS', 'ACTION_ICONS', 'NAV_ICONS', 'DASHBOARD_ICONS'],
  baseRuntime,
);
export const createIconSet = new Function(
  '__jmgRuntime',
  `const __jmgExports = {};\n${iconSetBundle}\nreturn __jmgExports;`,
);

const pages = [];
after(() => bootDom.window.close());

export function activate(window) {
  globalThis.window = window;
  globalThis.document = window.document;
  for (const name of ['AbortController', 'AbortSignal', 'HTMLElement', 'HTMLAnchorElement', 'HTMLButtonElement', 'HTMLInputElement', 'HTMLSelectElement', 'HTMLTextAreaElement', 'Element', 'Node', 'NodeFilter', 'MutationObserver', 'Event', 'MouseEvent', 'KeyboardEvent']) globalThis[name] = window[name];
  Object.defineProperty(globalThis, 'navigator', { value: window.navigator, configurable: true });
  globalThis.ResizeObserver = class { observe() {} unobserve() {} disconnect() {} };
  globalThis.getComputedStyle = window.getComputedStyle.bind(window);
  globalThis.requestAnimationFrame = window.requestAnimationFrame.bind(window);
  globalThis.cancelAnimationFrame = window.cancelAnimationFrame.bind(window);
}

afterEach(async () => {
  mantine.notifications.clean();
  for (const { dom, roots } of pages.splice(0)) {
    activate(dom.window);
    for (const root of roots) flushSync(() => root.unmount());
    dom.window.close();
  }
});

export async function settle() {
  for (let i = 0; i < 3; i++) {
    await new Promise(resolve => setImmediate(resolve));
    flushSync(() => {});
  }
}

export function dispatch(element, type, props = {}) {
  assert.ok(element, `event ${type} needs a mounted element`);
  activate(element.ownerDocument.defaultView);
  // React's value tracker must observe a browser edit, not a scripted setter.
  if (['input', 'change'].includes(type) && element._valueTracker) element._valueTracker.setValue('previous browser value');
  if (type === 'change' && element.type === 'checkbox') {
    const desired = props.target?.checked ?? element.checked;
    element.checked = !desired;
    type = 'click';
  }
  const EventType = type === 'click' || type.startsWith('mouse') ? window.MouseEvent : type.startsWith('key') ? window.KeyboardEvent : window.Event;
  const bubbles = !['mouseenter', 'mouseleave'].includes(type);
  flushSync(() => element.dispatchEvent(new EventType(type, { bubbles, cancelable: true, ...props })));
}

export function fire(element, type, props) {
  dispatch(element, type, props);
  return settle();
}

export async function openTooltip(trigger) {
  await fire(trigger, 'focusin');
  const id = trigger.getAttribute('aria-describedby');
  assert.ok(id, 'focused tooltip trigger must set aria-describedby');
  const tip = trigger.ownerDocument.getElementById(id);
  assert.ok(tip, 'aria-describedby must reference the mounted tooltip');
  return tip;
}

export function fixtureClockEpoch() {
  return Date.UTC(2026, 10, 18, 12);
}

export function harness(fetchImpl = async () => {}, storage = new Map(), session = new Map(), confirm = () => true, timerImpl = null, asyncRoot = false) {
  mantine.notifications.clean();
  const dom = new JSDOM('<!doctype html><html><head><meta name="theme-color"></head><body><div id="app"></div><main id="content"></main></body></html>', { url: 'https://ui.example.test', pretendToBeVisual: true });
  const win = dom.window, document = win.document;
  activate(win);
  Object.defineProperty(document, 'visibilityState', { value: 'visible', writable: true });
  Object.defineProperty(win, 'localStorage', { value: { getItem: k => storage.get(k) ?? null, setItem: (k, v) => storage.set(k, v) }, configurable: true });
  if (session) Object.defineProperty(win, 'sessionStorage', {
    value: {
      getItem: k => session.get(k) ?? null, setItem: (k, v) => session.set(k, v), removeItem: k => session.delete(k),
      key: i => [...session.keys()][i] ?? null, get length() { return session.size; },
    },
    configurable: true,
  });
  win.matchMedia = () => ({ matches: false, addEventListener() {}, removeEventListener() {} });
  const roots = [], timers = new Map(), documentListeners = new Map(), opened = [], historyUrls = [];
  let nextTimer = 1, clockOffsetMs = 0, rendering = false;
  const clockStartedAt = fixtureClockEpoch();
  class TestDate extends Date { static now() { return clockStartedAt + clockOffsetMs; } }
  const location = { search: '', pathname: '/', hash: '', replaced: null, replace(value) { this.replaced = value; } };
  win.open = (...args) => opened.push(args);
  const addEventListener = document.addEventListener.bind(document), removeEventListener = document.removeEventListener.bind(document);
  document.addEventListener = (name, fn, ...args) => { documentListeners.set(name, fn); addEventListener(name, fn, ...args); };
  document.removeEventListener = (name, fn, ...args) => { if (documentListeners.get(name) === fn) documentListeners.delete(name); removeEventListener(name, fn, ...args); };
  const timerApi = timerImpl ?? {
    setTimeout(fn, delay) {
      const id = nextTimer++;
      timers.set(id, { fn: (...args) => { let result; flushSync(() => { result = fn(...args); }); return Promise.resolve(result).then(settle); }, delay });
      return id;
    },
    clearTimeout(id) { timers.delete(id); },
    setInterval(fn, delay) {
      const id = nextTimer++;
      timers.set(id, {
        repeating: true,
        delay,
        fn: (...args) => {
          let result;
          flushSync(() => { result = fn(...args); });
          return Promise.resolve(result).then(settle);
        },
      });
      return id;
    },
    clearInterval(id) { timers.delete(id); },
  };
  win.setTimeout = (...args) => timerApi.setTimeout(...args);
  win.clearTimeout = (...args) => timerApi.clearTimeout(...args);
  win.setInterval = (...args) => timerApi.setInterval(...args);
  win.clearInterval = (...args) => timerApi.clearInterval(...args);
  function createRoot(container) {
    const root = reactRoot(container); roots.push(root);
    return {
      render(element) {
        activate(win);
        if (rendering || asyncRoot) { root.render(element); return; }
        rendering = true;
        try { flushSync(() => root.render(element)); } finally { rendering = false; }
      },
    };
  }
  const appWindow = new Proxy(win, {
    get(target, key) {
      if (key === 'location') return location;
      // jsdom requires the real Window receiver for EventTarget methods.
      if (key === 'addEventListener' || key === 'removeEventListener') return target[key].bind(target);
      return Reflect.get(target, key);
    },
    set(target, key, value) { if (key === 'location') { location.href = value; return true; } return Reflect.set(target, key, value); },
  });
  const writeHistory = (state, _unused, url) => {
    history.state = state;
    historyUrls.push(url);
    const next = new URL(url, win.location.origin);
    Object.assign(location, { pathname: next.pathname, search: next.search, hash: next.hash });
  };
  const history = { state: null, pushState: writeHistory, replaceState: writeHistory };
  const json = { parse: JSON.parse, stringify: JSON.stringify };
  const runtime = { React, createRoot, flushSync, mantine };
  const testHooks = {};
  const instance = createFrontendApp(
    document, appWindow, location, history,
    runtime, testHooks,
    fetchImpl, console, AbortController, URLSearchParams, win.URL, win.Blob, win.Event, TestDate, json,
    timerApi.setTimeout, timerApi.clearTimeout, timerApi.setInterval, timerApi.clearInterval,
    () => { throw new Error('native confirm() must not be called'); },
    () => { throw new Error('native alert() must not be called'); },
    () => { throw new Error('native prompt() must not be called'); },
    win.crypto, win.navigator,
  );
  const { app, WebuiTheme: Theme, setMainView, renderRoot } = instance;
  let handlingConfirm = false;
  app.confirmUi.subscribe(() => {
    if (handlingConfirm || typeof confirm !== 'function') return;
    if (!app.confirmUi.getSnapshot().dialog) return;
    handlingConfirm = true;
    setImmediate(() => {
      handlingConfirm = false;
      if (!app.confirmUi.getSnapshot().dialog) return;
      activate(win);
      flushSync(() => {});
      const modal = document.querySelector('[data-confirm-dialog]');
      assert.ok(modal, 'in-app confirmation modal must mount in DOM');
      const message = modal.querySelector('.sf-confirm-message')?.textContent ?? '';
      const accepted = Boolean(confirm(message));
      const button = modal.querySelector(accepted ? '[data-confirm-accept]' : '[data-confirm-cancel]');
      assert.ok(button, 'in-app confirmation modal button must render');
      flushSync(() => button.dispatchEvent(new win.MouseEvent('click', { bubbles: true, cancelable: true })));
    });
  });
  app.state.me = { user: { id: '123456789012345678' } };
  app.state.guilds = [{ id: '987654321098765432', name: 'First' }, { id: '987654321098765433', name: 'Second' }];
  for (const guild of app.state.guilds) Object.assign(guild, { access: 'manage', can_ban_members: true, can_delete_cases: true });
  app.state.guildId = app.state.guilds[0].id;
  const fixtureContent = document.querySelector('#content');
  function mount(Component, props) {
    const container = document.createElement('div'); container.className = 'test-panel'; fixtureContent.append(container);
    createRoot(container).render(React.createElement(Theme, { scheme: document.documentElement.dataset.theme || 'light', notifications: false },
      React.createElement(Component, props)));
    return container;
  }
  for (const name of ['tabActions', 'tabBans', 'tabKnownBadImages', 'tabKnownSpam', 'tabMembers', 'tabCases', 'tabTemplates', 'tabLogChannels', 'tabDashboard', 'tabAnalytics', 'tabSettings', 'TabOwnerServers', 'TabDeletions', 'TabOwnerDeletions']) {
    const Component = app[name];
    app[name] = () => mount(Component);
  }
  const card = app.ruleCard; app.ruleCard = record => mount(() => card(record));
  app.bindOwnerTools = () => mount(app.OwnerTools);
  for (const name of ['renderTab', 'navigate']) {
    const fn = app[name]; app[name] = (...args) => {
      fixtureContent.remove();
      flushSync(() => { setMainView(); fn(...args); });
      return document.querySelector('.mantine-Modal-content');
    };
  }
  for (const name of ['editRule', 'editCommand']) {
    const fn = app[name]; app[name] = async (...args) => {
      fixtureContent.remove();
      flushSync(() => { setMainView(); fn(...args); }); await settle();
      return document.querySelector('.mantine-Modal-content');
    };
  }
  const nodes = { get: selector => document.querySelector(selector) };
  const toastNode = () => [...document.querySelectorAll('.mantine-Notification-root')].at(-1) ?? null;
  const collect = () => Array.from(document.querySelectorAll('#content *, .mantine-Modal-content *, #owner-tools *, .test-panel *'));
  const elements = { find: predicate => collect().find(predicate), filter: predicate => collect().filter(predicate), some: predicate => collect().some(predicate), [Symbol.iterator]: function* () { yield* collect(); } };
  function measureDraftRenders() {
    const counts = new Map();
    instance.instrumentDraftRenders(key => counts.set(key, (counts.get(key) || 0) + 1));
    return counts;
  }
  function measureMemberRowRenders() {
    let renders = 0;
    instance.instrumentMemberRowRenders(() => { ++renders; });
    return () => renders;
  }
  function measureManagedServerRankings() {
    let count = 0;
    instance.instrumentManagedServerRankings(() => { count++; });
    return () => count;
  }
  function measureResourceChartRenders() {
    let renders = 0;
    instance.instrumentResourceChartRenders(() => { ++renders; });
    return () => renders;
  }
  function measureJsonPrettyPrints() {
    const stringify = json.stringify;
    let count = 0;
    json.stringify = (value, replacer, space) => {
      if (space) count++;
      return stringify(value, replacer, space);
    };
    return () => count;
  }
  function failJsonStringify(predicate) {
    const stringify = json.stringify;
    json.stringify = (value, replacer, space) => {
      if (predicate(value)) throw new RangeError('Invalid string length');
      return stringify(value, replacer, space);
    };
  }
  renderRoot();
  pages.push({ dom, roots });
  return { app, mount, elements, nodes, toast: toastNode, storage, session, location, opened, historyUrls, window: win, timers, document, documentListeners, measureDraftRenders, measureMemberRowRenders, measureManagedServerRankings, measureResourceChartRenders, measureJsonPrettyPrints, failJsonStringify, advanceTime(ms) { clockOffsetMs += ms; } };
}

export const response = (data) => ({ ok: true, text: async () => JSON.stringify(data) });

export function assertPasswordManagerHints(root, ...requiredFields) {
  for (const selector of requiredFields) {
    assert.ok(root.querySelector(selector), `expected a rendered ${selector}`);
  }
  for (const field of root.querySelectorAll('input, textarea')) {
    const label = field.getAttribute('aria-label') || field.labels?.[0]?.textContent || field.placeholder || field.localName;
    assert.equal(field.getAttribute('autocomplete'), 'off', label);
    assert.ok(field.hasAttribute('data-1p-ignore'), label);
    assert.equal(field.getAttribute('data-lpignore'), 'true', label);
    assert.ok(field.hasAttribute('data-bwignore'), label);
    assert.equal(field.getAttribute('data-form-type'), 'other', label);
  }
}

export function findNode(root, predicate) {
  if (!root) return null;
  if (predicate(root)) return root;
  for (const child of root.children || []) {
    const found = findNode(child, predicate);
    if (found) return found;
  }
  return null;
}

export function textOf(root) {
  return root.textContent;
}

// Dense analytics data for the real-browser layout check: large and sparse counts together.
export function browserAnalytics(days) {
  const series = Array.from({ length: days }, (_, i) => {
    const day = new Date(Date.UTC(2026, 10, 12 - (days - 1 - i))).toISOString().slice(0, 10);
    return { day, warns: i % 3, bans: i % 5 === 0 ? 1 : 0, automod: (i * 7) % 11, mod_actions: i % 4, timeouts: i % 6 === 0 ? 2 : 0, joins: 1234567 + i, leaves: 987654 };
  });
  return {
    window_days: days, series,
    previous: { warns: 10, bans: 1, automod: 300, mod_actions: 20, timeouts: 3, joins: 99, leaves: 12 },
    top_rules: [{ key: 'a_very_long_custom_rule_identifier_that_must_truncate', count: 123456 }, { key: 'spam', count: 2 }],
    mod_action_kinds: [{ key: 'ban', count: 9 }, { key: 'warnclear', count: 1 }],
    moderators: [{ moderator_id: '9007199254740993', count: 9876543 }],
    heatmap: [[1, 14, 5], [3, 2, 1], [6, 23, 2]],
    members: { current: 10417, banned: 1, known: 10500, coverage: 'uncertain' },
  };
}

// jsdom has no layout engine, so sidebar placement (#557) is measured in headless Firefox over
// WebDriver BiDi (no extra npm packages): the built app renders from a stub API and the test scrolls
// a tall page. CI must run it; a local host without Firefox or a WebUI build skips it.
const firefoxBinary = (process.env.PATH || '').split(path.delimiter).map(dir => path.join(dir, 'firefox'))
  .find(file => { try { fs.accessSync(file, fs.constants.X_OK); return true; } catch { return false; } });

export async function serveBuiltApp(previewMode, guilds = [{ id: '200000000000000002', name: 'Guild' }], memberSync = {}, routes = () => false) {
  const dist = new URL('../dist/frontend/', import.meta.url);
  const types = { '.html': 'text/html', '.js': 'text/javascript', '.css': 'text/css' };
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    const json = (body, status = 200) => { res.writeHead(status, { 'content-type': 'application/json' }); res.end(JSON.stringify(body)); };
    if (routes(url, json, res, req)) return;
    if (url.pathname === '/api/me') return json({
      user: { id: '100000000000000001', username: 'moderator', global_name: 'Moderator' },
      guilds: guilds.map(guild => ({ access: 'manage', ...guild })),
      is_bot_owner: !previewMode(), preview: previewMode(),
    });
    if (url.pathname.endsWith('/config')) return json({ enrollment_id: 'e1', settings: {}, rules: [], commands: [], log_channels: [], badwords: [] });
    if (url.pathname.endsWith('/analytics')) return json(browserAnalytics(Number(url.searchParams.get('days')) || 30));
    if (url.pathname.endsWith('/member-sync')) return json(memberSync);
    if (url.pathname.startsWith('/api/')) return json({});
    const file = new URL(url.pathname === '/' ? 'index.html' : url.pathname.slice(1), dist);
    if (!file.href.startsWith(dist.href) || !fs.existsSync(file)) { res.writeHead(404); return res.end(); }
    res.writeHead(200, { 'content-type': types[path.extname(file.pathname)] || 'application/octet-stream' });
    res.end(fs.readFileSync(file));
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  return server;
}

// Reuse one headless Firefox process for default-font layout tests (the common
// case) and give every test its own isolated WebDriver BiDi userContext + tab
// so localStorage, sessionStorage, cookies, and history never leak. Custom
// font-size profiles launch and tear down their own dedicated Firefox process
// so concurrent default + enlarged-font sessions never interfere and at most
// one idle browser process stays resident.
let defaultFirefoxSession = null;
after(async () => {
  const active = defaultFirefoxSession;
  defaultFirefoxSession = null;
  if (active) await active.shutdown().catch(() => {});
});

async function startFirefoxSession(defaultFontSize, firstLaunchError) {
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'jmodguard-firefox-'));
  if (defaultFontSize) fs.writeFileSync(path.join(profile, 'user.js'), `user_pref("font.size.variable.x-western", ${defaultFontSize});\n`);
  // Own process group: Firefox's content processes are stopped with it.
  const child = spawn(firefoxBinary, ['--headless', '--no-remote', '--profile', profile, '--remote-debugging-port=0'],
    { detached: true, stdio: ['ignore', 'ignore', 'pipe'] });
  const exited = new Promise(resolve => { child.once('exit', resolve); child.once('error', resolve); });
  const stop = async () => {
    try { process.kill(-child.pid, 'SIGTERM'); } catch {}
    const killDeadline = NodeAbortSignal.timeout(5000);
    const forceKill = () => { try { process.kill(-child.pid, 'SIGKILL'); } catch {} };
    killDeadline.addEventListener('abort', forceKill, { once: true });
    await exited;
    killDeadline.removeEventListener('abort', forceKill);
    fs.rmSync(profile, { recursive: true, force: true });
  };
  let endpoint;
  try {
    endpoint = await new Promise((resolve, reject) => {
      let output = '';
      // Keep the retry within the browser tests' existing timeout budgets.
      const deadline = NodeAbortSignal.timeout(firstLaunchError ? 10000 : 30000);
      const timedOut = () => reject(new Error(`Firefox did not start WebDriver BiDi:\n${output}`));
      deadline.addEventListener('abort', timedOut, { once: true });
      child.stderr.on('data', chunk => {
        output += chunk;
        const match = output.match(/WebDriver BiDi listening on (ws:\/\/\S+)/);
        if (match) { deadline.removeEventListener('abort', timedOut); resolve(match[1]); }
      });
      exited.then(code => {
        deadline.removeEventListener('abort', timedOut);
        reject(new Error(`Firefox exited (${code}):\n${output}`));
      });
    });
  } catch (error) {
    await stop();
    if (firstLaunchError) {
      throw new Error(`Firefox failed to start WebDriver BiDi twice:\nFirst launch: ${firstLaunchError.message}\nSecond launch: ${error.message}`);
    }
    // Give Firefox one fresh profile and process after a failed startup.
    return startFirefoxSession(defaultFontSize, error);
  }

  try {
    const socket = new NodeWebSocket(`${endpoint}/session`);
    await new Promise((resolve, reject) => { socket.onopen = resolve; socket.onerror = reject; });
    let nextId = 0;
    const pending = new Map();
    socket.onmessage = event => {
      const message = JSON.parse(event.data);
      const waiter = pending.get(message.id);
      if (!waiter) return;
      pending.delete(message.id);
      if (message.type === 'error') waiter.reject(new Error(`${waiter.method}: ${message.error}: ${message.message}`));
      else waiter.resolve(message.result);
    };
    socket.onclose = () => {
      for (const waiter of pending.values()) waiter.reject(new Error(`${waiter.method}: Firefox BiDi socket closed`));
      pending.clear();
    };
    const send = (method, params) => new Promise((resolve, reject) => {
      const id = ++nextId;
      pending.set(id, { method, resolve, reject });
      socket.send(JSON.stringify({ id, method, params }));
    });
    await send('session.new', { capabilities: {} });
    let closed = false;
    const shutdown = async () => {
      if (closed) return;
      closed = true;
      if (socket.readyState === NodeWebSocket.OPEN || socket.readyState === NodeWebSocket.CONNECTING) {
        await new Promise(resolve => { socket.addEventListener('close', resolve, { once: true }); socket.close(); });
      }
      await stop();
    };
    return { send, socket, shutdown };
  } catch (error) {
    await stop();
    throw error;
  }
}

export async function launchFirefox(defaultFontSize) {
  if (defaultFontSize != null) {
    const session = await startFirefoxSession(defaultFontSize);
    try {
      const { context } = await session.send('browsingContext.create', { type: 'tab' });
      return {
        send: session.send,
        context,
        async close() {
          await session.shutdown();
        },
      };
    } catch (error) {
      await session.shutdown();
      throw error;
    }
  }
  if (defaultFirefoxSession && defaultFirefoxSession.socket.readyState !== NodeWebSocket.OPEN) {
    const stale = defaultFirefoxSession;
    defaultFirefoxSession = null;
    await stale.shutdown().catch(() => {});
  }
  if (!defaultFirefoxSession) {
    defaultFirefoxSession = await startFirefoxSession(undefined);
  }
  const openIsolatedTab = async (activeSession) => {
    const { userContext } = await activeSession.send('browser.createUserContext', {});
    try {
      // Firefox opens on privileged about:home, which current releases do not let WebDriver
      // drive without system access; an own tab starts as an ordinary about:blank page.
      const { context } = await activeSession.send('browsingContext.create', { type: 'tab', userContext });
      const preloadScripts = new Set();
      const send = async (method, params) => {
        const result = await activeSession.send(method, params);
        if (method === 'script.addPreloadScript' && result?.script) preloadScripts.add(result.script);
        if (method === 'script.removePreloadScript' && params?.script) preloadScripts.delete(params.script);
        return result;
      };
      return {
        send, context,
        async close() {
          for (const script of preloadScripts) {
            await activeSession.send('script.removePreloadScript', { script }).catch(() => {});
          }
          preloadScripts.clear();
          await activeSession.send('browsingContext.close', { context }).catch(() => {});
          await activeSession.send('browser.removeUserContext', { userContext }).catch(() => {});
        },
      };
    } catch (error) {
      await activeSession.send('browser.removeUserContext', { userContext }).catch(() => {});
      throw error;
    }
  };
  const session = defaultFirefoxSession;
  try {
    return await openIsolatedTab(session);
  } catch {
    if (defaultFirefoxSession === session) defaultFirefoxSession = null;
    await session.shutdown().catch(() => {});
    const fresh = await startFirefoxSession(undefined);
    defaultFirefoxSession = fresh;
    return openIsolatedTab(fresh);
  }
}

// Saves the theme before each new document's own scripts read it, so one navigation renders it.
const themeSeeds = {
  light: "() => localStorage.setItem('jmodguard.theme', 'light')",
  dark: "() => localStorage.setItem('jmodguard.theme', 'dark')",
};

export async function seedTheme(browser, theme) {
  const functionDeclaration = themeSeeds[theme];
  assert.ok(functionDeclaration, `no preload seed for theme ${theme}`);
  const { script } = await browser.send('script.addPreloadScript', {
    functionDeclaration,
    contexts: [browser.context],
  });
  return script;
}

export async function withBuiltFirefox(t, startServer, { defaultFontSize } = {}) {
  const missing = !firefoxBinary ? 'Firefox is not on PATH'
    : !fs.existsSync(new URL('../dist/frontend/app.js', import.meta.url))
      ? 'dist/frontend is not built (npm run build --prefix tools/webui)'
      : null;
  if (missing) {
    assert.ok(!process.env.CI, `${missing}; CI requires this browser check`);
    t.skip(missing);
    return null;
  }
  const domEvent = globalThis.Event;
  globalThis.Event = NodeEvent;
  let server, browser;
  t.after(async () => {
    await browser?.close();
    if (server) await new Promise(resolve => server.close(resolve));
    globalThis.Event = domEvent;
  });
  server = await startServer();
  browser = await launchFirefox(defaultFontSize);
  return { server, browser, origin: `http://127.0.0.1:${server.address().port}` };
}
