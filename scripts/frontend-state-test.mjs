#!/usr/bin/env node
import assert from './frontend-test-assert.mjs';
import fs from 'node:fs';
import test, { afterEach, after } from 'node:test';
import vm from 'node:vm';
import { performance } from 'node:perf_hooks';
import { renderToStaticMarkup } from '../tools/webui/node_modules/react-dom/server.node.js';
import { randomUUID } from 'node:crypto';
import { spawn } from 'node:child_process';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';

import { JSDOM } from '../tools/webui/node_modules/jsdom/lib/api.js';
import React, { useSyncExternalStore, useState, useEffect, useLayoutEffect, useRef, createContext, useContext, useId } from '../tools/webui/node_modules/react/index.js';


// Node's WebSocket dispatches with the global Event; keep Node's before jsdom replaces it.
const { WebSocket: NodeWebSocket, Event: NodeEvent } = globalThis;
const bootDom = new JSDOM('<html><body></body></html>', {pretendToBeVisual: true});
activate(bootDom.window);
const { createRoot: reactRoot } = await import('../tools/webui/node_modules/react-dom/client.js');
const { flushSync } = await import('../tools/webui/node_modules/react-dom/index.js');
const { config: transitionConfig } = (await import('../tools/webui/node_modules/react-transition-group/cjs/index.js')).default;
transitionConfig.disabled = true;
const mantine = await import('../tools/webui/mantine.js');
const stateSource = fs.readFileSync(new URL("../frontend/state.js", import.meta.url), "utf8")
  .replace(/^import .*;$/gm, "").replaceAll("export function", "function");
const appearanceSource = fs.readFileSync(new URL('../frontend/appearance.js', import.meta.url), 'utf8')
  .replace(/^import .*;$/gm, '').replaceAll('export function', 'function');
const chartsSource = fs.readFileSync(new URL('../frontend/charts.js', import.meta.url), 'utf8')
  .replace(/^import .*;$/gm, '').replace(/^const h = React\.createElement;$/m, '')
  .replaceAll('export const', 'const').replaceAll('export function', 'function');
const iconsSource = fs.readFileSync(new URL('../frontend/icons.js', import.meta.url), 'utf8')
  .replace(/^import .*;$/gm, '').replaceAll('export const', 'const').replaceAll('export function', 'function');
const listControlsSource = fs.readFileSync(new URL('../frontend/list-controls.js', import.meta.url), 'utf8')
  .replace(/^import .*;$/gm, '').replace(/^const h = React\.createElement;$/m, '').replace(/^export /gm, '');
const noAutofillSource = fs.readFileSync(new URL('../frontend/no-autofill.js', import.meta.url), 'utf8')
  .replace('export function', 'function');
const source = fs.readFileSync(new URL('../frontend/app.js', import.meta.url), 'utf8')
  .replace(/^import[\s\S]*?;$/gm, '').replace(/\ncapturePreviewToken\(\);\nroot.render\(h\(App\)\);\ninit\(\);\n/, '\n');
const pages = [];
after(() => bootDom.window.close());
function activate(window) {
  globalThis.window = window; globalThis.document = window.document;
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
async function settle() { for (let i = 0; i < 3; i++) { await new Promise(resolve => setImmediate(resolve)); flushSync(() => {}); } }
function fire(element, type, props = {}) {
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
  return settle();
}
async function openTooltip(trigger) {
  await fire(trigger, 'focusin');
  const id = trigger.getAttribute('aria-describedby');
  assert.ok(id, 'focused tooltip trigger must set aria-describedby');
  const tip = trigger.ownerDocument.getElementById(id);
  assert.ok(tip, 'aria-describedby must reference the mounted tooltip');
  return tip;
}
function fixtureClockEpoch() { return Date.UTC(2026, 10, 18, 12); }
function harness(fetchImpl = async () => {}, storage = new Map(), session = new Map(), confirm = () => true, timerImpl = null, asyncRoot = false) {
  mantine.notifications.clean();
  const dom = new JSDOM('<!doctype html><html><head><meta name="theme-color"></head><body><div id="app"></div><main id="content"></main></body></html>', {url:'https://ui.example.test', pretendToBeVisual: true});
  const win = dom.window, document = win.document;
  activate(win);
  Object.defineProperty(document, 'visibilityState', {value: 'visible', writable: true});
  Object.defineProperty(win, 'localStorage', {value: { getItem: k => storage.get(k) ?? null, setItem: (k,v) => storage.set(k,v) }, configurable: true});
  if (session) Object.defineProperty(win, 'sessionStorage', {value: {
    getItem: k => session.get(k) ?? null, setItem: (k,v) => session.set(k,v), removeItem: k => session.delete(k),
    key: i => [...session.keys()][i] ?? null, get length() { return session.size; },
  }, configurable: true});
  win.matchMedia = () => ({matches: false, addEventListener() {}, removeEventListener() {}});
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
    return { render(element) {
      activate(win);
      if (rendering || asyncRoot) { root.render(element); return; }
      rendering = true; try { flushSync(() => root.render(element)); } finally { rendering = false; }
    } };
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
    Object.assign(location, {pathname: next.pathname, search: next.search, hash: next.hash});
  };
  const history = { state: null, pushState: writeHistory, replaceState: writeHistory };
  const context = vm.createContext({ document, window: appWindow, location, history,
    React, useSyncExternalStore, useState, useEffect, useLayoutEffect, useRef, createContext, useContext, useId, createRoot, flushSync,
    ...mantine,
    fetch: fetchImpl, console, AbortController, URLSearchParams, URL: win.URL, Blob: win.Blob, Event: win.Event, Date: TestDate,
    setTimeout: timerApi.setTimeout, clearTimeout: timerApi.clearTimeout,
    setInterval: timerApi.setInterval, clearInterval: timerApi.clearInterval,
    confirm, crypto: {randomUUID}, navigator: win.navigator,
  });
  const app = vm.runInContext(`${stateSource}\n${appearanceSource}\n${chartsSource}\n${iconsSource}\n${noAutofillSource}\n${listControlsSource}\n${source}\n({ListControls, ListSortHeading, ListEmptyRow, useListControls, state, api, init, logout, toast, downloadPrivate, submitBotAction, applyQueuedLogChannel, reconcileQueuedLogChannel, scheduleLogChannelReconcile, actionReconcileDelays, tabActions, tabBans, tabKnownBadImages, tabKnownSpam, tabMembers, tabCases, tabTemplates, tabLogChannels, tabAnalytics, restoreWorkspace, persistWorkspace, workspaceKey, loadConfig, applyConfigPatch, handleEvent, tabDashboard, tabSettings, renderTab, ruleCard, spamConfigured, editRule, editCommand, currentDrafts, navigate, capturePreviewToken, currentPreviewToken, returnFromPreview, parseSnowflake, splitIds, handleAuthLoss, markDirty, isDirty: () => (ui.getSnapshot().edits === "dirty"), resetDirty: () => { ui.set({ edits: "clean" }); }, isBusy: () => (ui.getSnapshot().activity === "busy"), OwnerTools, TabOwnerServers, TabDeletions, TabOwnerDeletions, deletionResultText, buildCustomRuleSaveBody, newCustomRuleDraft, isCustomRuleId, COMMAND_BEHAVIORS, PLAN_STEP_LABELS, planStepFor})`, context);
  app.state.me = { user: { id: '123456789012345678' } };
  app.state.guilds = [{ id: '987654321098765432', name: 'First' }, { id: '987654321098765433', name: 'Second' }];
  for (const guild of app.state.guilds) Object.assign(guild, { access: 'manage', can_ban_members: true, can_delete_cases: true });
  app.state.guildId = app.state.guilds[0].id;
  const fixtureContent = document.querySelector('#content');
  function mount(Component, props) {
    const container = document.createElement('div'); container.className = 'test-panel'; fixtureContent.append(container);
    const Theme = vm.runInContext('WebuiTheme', context);
    createRoot(container).render(React.createElement(Theme, {scheme: document.documentElement.dataset.theme || 'light', notifications: false},
      React.createElement(Component, props)));
    return container;
  }
  for (const name of ['tabActions','tabBans','tabKnownBadImages','tabKnownSpam','tabMembers','tabCases','tabTemplates','tabLogChannels','tabDashboard','tabAnalytics','tabSettings','TabOwnerServers','TabDeletions','TabOwnerDeletions']) {
    const Component = app[name];
    app[name] = () => mount(Component);
  }
  const card = app.ruleCard; app.ruleCard = record => mount(() => card(record));
  app.bindOwnerTools = () => mount(app.OwnerTools);
  for (const name of ['renderTab', 'navigate']) {
    const fn = app[name]; app[name] = (...args) => {
      fixtureContent.remove();
      flushSync(() => { vm.runInContext('ui.set({ view: "main-view" });', context); fn(...args); });
      return document.querySelector('.modal-overlay');
    };
  }
  for (const name of ['editRule', 'editCommand']) {
    const fn = app[name]; app[name] = async (...args) => {
      fixtureContent.remove();
      flushSync(() => { vm.runInContext('ui.set({ view: "main-view" });', context); fn(...args); }); await settle();
      return document.querySelector('.modal-overlay');
    };
  }
  const nodes = { get: selector => document.querySelector(selector) };
  const toastNode = () => [...document.querySelectorAll('.mantine-Notification-root')].at(-1) ?? null;
  const collect = () => Array.from(document.querySelectorAll('#content *, .modal-overlay *, #owner-tools *, .test-panel *'));
  const elements = { find: predicate => collect().find(predicate), filter: predicate => collect().filter(predicate), some: predicate => collect().some(predicate), [Symbol.iterator]: function* () { yield* collect(); } };
  function measureDraftRenders() {
    const counts = new Map();
    const instrument = vm.runInContext(`(count) => {
      const originalTextarea = FieldTextarea, originalSelect = FieldSelect, originalServerPicker = ServerPicker;
      FieldTextarea = (props) => { count(props.draftKey); return originalTextarea(props); };
      FieldSelect = (props) => { count(props.draftKey); return originalSelect(props); };
      ServerPicker = (props) => { count('sidebar'); return originalServerPicker(props); };
    }`, context);
    instrument(key => counts.set(key, (counts.get(key) || 0) + 1));
    return counts;
  }
  function measureMemberRowRenders() {
    let renders = 0;
    const instrument = vm.runInContext(`(count) => {
      const original = PagedTable;
      PagedTable = ({ renderRow, ...props }) => h(original, {
        ...props, renderRow: renderRow && ((...args) => { count(); return renderRow(...args); }),
      });
    }`, context);
    instrument(() => { ++renders; });
    return () => renders;
  }
  function measureResourceChartRenders() {
    let renders = 0;
    const instrument = vm.runInContext(`(count) => {
      const original = ResourceChart;
      ResourceChart = (props) => { count(); return original(props); };
    }`, context);
    instrument(() => { ++renders; });
    return () => renders;
  }
  function measureJsonPrettyPrints() {
    const json = vm.runInContext('JSON', context);
    const stringify = json.stringify;
    let count = 0;
    json.stringify = (value, replacer, space) => {
      if (space) count++;
      return stringify(value, replacer, space);
    };
    return () => count;
  }
  function failJsonStringify(predicate) {
    const json = vm.runInContext('JSON', context);
    const stringify = json.stringify;
    json.stringify = (value, replacer, space) => {
      if (predicate(value)) throw new RangeError('Invalid string length');
      return stringify(value, replacer, space);
    };
  }
  vm.runInContext('root.render(h(App));', context);
  pages.push({dom, roots});
  return { app, mount, elements, nodes, toast: toastNode, storage, session, location, opened, historyUrls, window: win, timers, document, documentListeners, measureDraftRenders, measureMemberRowRenders, measureResourceChartRenders, measureJsonPrettyPrints, failJsonStringify, advanceTime(ms) { clockOffsetMs += ms; } };
}

const response = (data) => ({ ok: true, text: async () => JSON.stringify(data) });

function assertPasswordManagerHints(root, ...requiredFields) {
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

test('Cases fields tell password managers to ignore them', async () => {
  const h = harness(async () => response({ cases: [] }));
  assertPasswordManagerHints(await casesView(h), 'input[type="search"]', 'input[type="date"]');
});

test('Members fields tell password managers to ignore them', async () => {
  const h = harness(async () => response({ members: [] }));
  const panel = memberView(h);
  await settle();
  assertPasswordManagerHints(panel, 'input[type="search"]');
});

test('Commands fields tell password managers to ignore them', async () => {
  const command = commandFixture('help', { kind: 'help' });
  const { h } = commandEditorHarness({ commands: [builtinRecord(command)] });
  h.app.navigate('commands');
  const panel = h.document.querySelector('#content');
  assertPasswordManagerHints(panel, 'input[type="checkbox"]');
  await fire(findNode(panel, n => n.localName === 'button' && n.textContent === '+ New custom command'), 'click');
  assertPasswordManagerHints(h.document.querySelector('.modal-overlay'), 'input[placeholder="command name"]', 'textarea');
});

test('Settings fields tell password managers to ignore them', async () => {
  const h = settingsHarness();
  await settle();
  assertPasswordManagerHints(h.document, 'input');
});

test('Bot servers fields tell password managers to ignore them', async () => {
  const h = ownerHarness(async () => response({ servers: [directoryServer] }));
  const panel = h.app.TabOwnerServers();
  await settle();
  assert.match(panel.querySelector('tbody').textContent, /Alpha/);
  assertPasswordManagerHints(panel);
});

test('Platform analytics fields tell password managers to ignore them', async () => {
  const h = ownerHarness(async () => response(platformSnapshot()));
  h.app.navigate('platform-analytics');
  await settle();
  assertPasswordManagerHints(platformPage(h), 'input[aria-label="Filter servers"]');
});

test('Bans fields and the inline reason editor tell password managers to ignore them', async () => {
  const h = harness(async () => response(banRows()));
  const panel = await bansView(h);
  await fire(panel.querySelector('button[aria-label="Edit reason"]'), 'click');
  assertPasswordManagerHints(panel, 'textarea[aria-label="jModGuard reason"]');
});

function findNode(root, predicate) {
  if (!root) return null;
  if (predicate(root)) return root;
  for (const child of root.children || []) {
    const found = findNode(child, predicate);
    if (found) return found;
  }
  return null;
}

function textOf(root) {
  return root.textContent;
}

async function runMemberPoll(h, delay = 10000) {
  const pending = [...h.timers].find(([, timer]) => timer.delay === delay);
  assert(pending, 'expected a visible Members status poll');
  h.timers.delete(pending[0]);
  h.advanceTime(pending[1].delay);
  await pending[1].fn();
  await settle();
}

// #871: a member picker search starts once typing settles for the list search delay.
const memberSearchTimers = h => [...h.timers].filter(([, timer]) => timer.delay === 300);
async function settleMemberSearch(h) {
  const pending = memberSearchTimers(h);
  assert.equal(pending.length, 1, 'one member search waits for typing to settle');
  const [[id, timer]] = pending;
  h.timers.delete(id);
  h.advanceTime(timer.delay);
  // The read may be held open by the test, so start it without waiting for it.
  timer.fn();
  await settle();
}

// #625: the Bans page opens the way the sidebar does, so its dialog has the application view.
async function bansView(h) {
  h.app.state.config ??= { enrollment_id: 'membership' };
  h.app.navigate('bans');
  await settle();
  return h.document.querySelector('#content');
}

const banRows = () => ({
  bans: [
    { id: 3, user_id: '9007199254740993', user_name: 'test-user-1', user_display_name: 'Test-User-1', moderator_id: '9007199254740995', moderator_name: 'test-mod-1', active: true, reason: 'Spamming invites', created_at: '2020-01-01T12:00:00Z',
      edited_reason: 'Spamming invite links in #general', reason_edited_by: '9007199254740995', reason_edited_at: '2020-01-03T12:00:00Z' },
    { id: 2, user_id: '9007199254740997', user_name: null, user_display_name: null, moderator_id: null, moderator_name: null, active: true, reason: '[automod:spam_burst] Repeated messages', created_at: '2020-01-02T12:00:00Z' },
    { id: 1, user_id: '9007199254740999', user_name: null, user_display_name: null, moderator_id: null, moderator_name: null, active: false, reason: 'No reason provided', created_at: '2020-01-02T12:00:00Z' },
  ],
  names: { '9007199254740997': { display_name: 'Directory-Name', username: 'directory-user' } },
});

test('Bans cells name people with ID chips, label automod and keep the original reason visible', async () => {
  const confirms = [];
  const h = harness(async () => response(banRows()), new Map(), new Map(), message => { confirms.push(message); return false; });
  const root = await bansView(h);
  const rows = [...root.querySelectorAll('tbody tr')];
  assert.equal(rows.length, 3);
  const [edited, automod, unknown] = rows;
  const user = edited.cells[0];
  assert.equal(findNode(user, n => n.localName === 'strong').textContent, 'Test-User-1');
  assert.match(textOf(user), /@test-user-1/);
  const chip = findNode(edited.cells[1], n => String(n.className).includes('id-chip'));
  assert.equal(chip.textContent, '9007199254740993', 'the ID is a chip, not inline text');
  assert.ok(findNode(chip, n => n.localName === 'button' && n.getAttribute('aria-label') === 'Copy user ID 9007199254740993'));
  assert.doesNotMatch(textOf(edited), /\(test-user-1, 9007199254740993\)/);
  assert.equal(textOf(edited.cells[2]), 'Banned');
  assert.ok(findNode(edited.cells[2], n => String(n.className).includes('badge-error')));
  assert.match(textOf(edited.cells[3]), /test-mod-1/);
  assert.equal(findNode(edited.cells[3], n => String(n.className).includes('id-chip')).textContent, '9007199254740995');
  // The edited jModGuard reason leads; the original and the editor stay visible.
  assert.equal(findNode(edited.cells[4], n => String(n.className).split(' ').includes('ban-reason')).textContent, 'Spamming invite links in #general');
  assert.match(textOf(edited.cells[4]), /Edited by test-mod-1/);
  assert.match(textOf(edited.cells[4]), /Original: Spamming invites/);
  assert.ok(findNode(edited.cells[5], n => n.localName === 'time' && n.getAttribute('title')), 'relative time with the full time on hover');
  // Directory names fill rows the bot could not name; automod shows its rule, not an ID.
  assert.equal(findNode(automod.cells[0], n => n.localName === 'strong').textContent, 'Directory-Name');
  assert.match(textOf(automod.cells[0]), /@directory-user/);
  assert.equal(textOf(automod.cells[3]), 'jModGuard (automod: spam_burst)');
  assert.equal(findNode(automod.cells[4], n => String(n.className).split(' ').includes('ban-reason')).textContent, 'Repeated messages');
  assert.equal(textOf(unknown.cells[3]), 'Unknown');
  assert.doesNotMatch(textOf(unknown), /Unavailable/);
  const placeholder = findNode(unknown.cells[4], n => n.localName === 'span' && n.textContent === 'No reason given');
  assert.ok(String(placeholder.className).includes('muted'));
  assert.equal(textOf(unknown.cells[2]), 'Unbanned');
  // Long reasons stay clamped until clicked.
  const reason = findNode(automod.cells[4], n => String(n.className).split(' ').includes('ban-reason'));
  assert.equal(reason.getAttribute('aria-expanded'), 'false');
  await fire(reason, 'click');
  assert.equal(reason.getAttribute('aria-expanded'), 'true');
  // The unban confirmation names the user rather than the raw ID.
  const unban = findNode(automod, n => n.localName === 'button' && n.getAttribute('aria-label')?.startsWith('Unban'));
  assert.equal(unban.getAttribute('aria-label'), 'Unban Directory-Name (@directory-user)');
  await fire(unban, 'click');
  assert.deepEqual(confirms, ['Unban Directory-Name (@directory-user)?']);
});

test('a ban with a moderator and an automod rule shows both', async () => {
  const rows = { bans: [{ id: 4, user_id: '9007199254740993', user_name: 'test-user-1', user_display_name: null, moderator_id: '9007199254740995', moderator_name: 'test-mod-1', active: true, reason: '[automod:spam_burst] Repeated messages', created_at: '2020-01-01T12:00:00Z' }], names: {} };
  const h = harness(async () => response(rows));
  const root = await bansView(h);
  const cell = root.querySelector('tbody tr').cells[3];
  assert.equal(findNode(cell, n => n.localName === 'strong').textContent, 'test-mod-1', 'the moderator who acted stays');
  assert.equal(findNode(cell, n => String(n.className).includes('id-chip')).textContent, '9007199254740995');
  assert.match(textOf(cell), /jModGuard \(automod: spam_burst\)/, 'the rule is not dropped');
});

test('Bans maps its columns, filters, row people, and paging onto the shared list controls', async () => {
  const requests = [];
  const next = '{"anchor":{"id":2,"value":"reason & %"}}';
  const f = harness(async (path, opts) => {
    if (!path.includes('/bans?')) return response({});
    assert.equal(opts.method, 'POST');
    const query = new URL(path, 'https://fixture.test').searchParams;
    requests.push(query);
    const moderators = [{ id: '9007199254740995', name: 'test-mod-1' }, { id: '50', name: 'Older moderator' }];
    if (query.has('reason')) return response({ bans: [], moderators, total: 0, next_cursor: null });
    return response({ ...banRows(), moderators, total: 78, next_cursor: query.has('after') ? null : next });
  });
  const originalGuild = f.app.state.guildId;
  const guild = f.app.state.guilds[1].id;
  f.location.search = `?list=bans&guild=${guild}&sort=reason&dir=desc&q=seed`;
  f.app.restoreWorkspace();
  assert.notEqual(f.app.state.guildId, originalGuild);
  assert.equal(f.app.state.tab, 'bans');
  const root = await bansView(f);
  const request = () => requests.at(-1);
  const button = (text) => findNode(root, n => n.localName === 'button' && n.textContent === text);
  assert.equal(request().get('q'), 'seed');
  assert.equal(root.querySelector('th[aria-sort="descending"]').textContent, 'Reason');
  assert.deepEqual([...root.querySelectorAll('th button')].map(n => n.textContent),
    ['Banned user', 'ID', 'Status', 'Moderator', 'Reason', 'Time']);
  const [moderator, status] = root.querySelectorAll('[aria-label="Filter bans"] select');
  assert.equal([...moderator.options].find(option => option.value === '50')?.textContent, 'Older moderator (50)');
  assert.match(root.textContent, /78 matching bans/);
  await fire(button('Next page'), 'click');
  assert.equal(request().get('after'), next);
  assert.equal(request().get('q'), 'seed');
  assert.equal(button('Next page').disabled, true);
  const search = root.querySelector('input[type="search"]');
  search.value = '  updated search  ';
  const requestCount = requests.length;
  await fire(search, 'input');
  assert.equal(requests.length, requestCount, 'typing waits for the debounce');
  await [...f.timers.values()].find(timer => timer.delay === 300).fn();
  assert.equal(request().get('q'), 'updated search');
  assert.equal(request().has('after'), false);
  assert.equal(new URLSearchParams(f.location.search).get('q'), 'updated search');
  await fire(button('ID'), 'click');
  assert.equal(request().get('sort'), 'id');
  assert.equal(request().get('dir'), 'asc');
  assert.equal(request().get('after'), null);
  await fire(button('ID'), 'click');
  assert.equal(request().get('dir'), 'desc');
  await fire(root.querySelector('a[aria-label^="Filter by user Test-User-1"]'), 'click');
  assert.equal(request().get('subject'), '9007199254740993');
  assert.equal(request().get('q'), null);
  await fire(root.querySelector('a[aria-label^="Filter by moderator test-mod-1"]'), 'click');
  assert.equal(request().get('actor'), '9007199254740995');
  assert.equal(request().get('subject'), null);
  assert.equal(moderator.value, '9007199254740995');
  status.value = 'unbanned';
  await fire(status, 'change');
  assert.equal(request().get('status'), 'unbanned');
  const input = root.querySelector('input[placeholder="Name or ID"]');
  input.value = 'Test-User';
  await fire(input, 'input');
  assert.equal(request().get('subject'), null);
  await [...f.timers.values()].find(timer => timer.delay === 300).fn();
  assert.equal(request().get('subject'), 'Test-User');
  const reason = [...root.querySelectorAll('label')].find(label => label.textContent === 'Reason contains').querySelector('input');
  reason.value = '  invite %  ';
  await fire(reason, 'input');
  await [...f.timers.values()].find(timer => timer.delay === 300).fn();
  assert.equal(request().get('reason'), 'invite %');
  assert.equal(request().get('actor'), '9007199254740995');
  assert.equal(root.querySelector('tbody').textContent, 'No bans match these filters.');
  assert.match(root.textContent, /0 matching bans/);
  const location = new URL(f.historyUrls.at(-1), 'https://fixture.test').searchParams;
  for (const key of ['subject', 'reason', 'actor', 'status', 'sort', 'dir']) assert.equal(location.get(key), request().get(key));
  assert.equal(location.get('list'), 'bans');
  assert.equal(location.get('guild'), guild);
  await fire(button('Clear filters'), 'click');
  for (const key of ['subject', 'reason', 'actor', 'status', 'q', 'after']) assert.equal(request().get(key), null);
  assert.equal(reason.value, '');
  assert.ok(root.querySelector('a[aria-label^="Filter by user Test-User-1"]'));
});

test('Bans restores pending search after reauthentication before debounce', async () => {
  const requests = [];
  let expired = false;
  const fetchImpl = async (path) => {
    if (path === '/api/me') return response({ ...me, guilds });
    if (path.endsWith('/config')) return response({ enrollment_id: 'membership' });
    if (!path.startsWith(`/api/guilds/${guildId}/bans?`)) return response({});
    const query = new URLSearchParams(path.split('?')[1]);
    requests.push(query);
    if (expired) return {
      ok: false, status: 401, headers: { get: () => null },
      text: async () => JSON.stringify({ error: 'not authenticated' }),
    };
    return response({ ...banRows(), next_cursor: query.has('after') ? null : 'next-page' });
  };
  const h = harness(fetchImpl);
  const { me, guilds } = h.app.state;
  const guildId = guilds[1].id;
  const controls = { sort: 'reason', dir: 'asc', status: 'unbanned', reason: 'invite' };
  const view = { list: 'bans', guild: guildId, ...controls, page_size: '100' };
  h.location.search = '?' + new URLSearchParams({ ...view, q: 'old search' });
  h.app.restoreWorkspace();
  const root = await bansView(h);
  const button = (label) => findNode(root, n => n.localName === 'button' && n.textContent === label);
  await fire(button('Next page'), 'click');
  assert.equal(requests.at(-1).get('after'), 'next-page');

  const search = root.querySelector('input[type="search"]');
  search.value = '  pending invite %  ';
  const requestCount = requests.length;
  await fire(search, 'input');
  assert.ok([...h.timers.values()].some(timer => timer.delay === 300));
  assert.equal(requests.length, requestCount);
  assert.equal(new URLSearchParams(h.location.search).get('q'), 'old search');

  expired = true;
  await fire(button('Refresh'), 'click');
  const login = h.document.getElementById('login-link');
  assert.ok(login, 'the Bans request returned 401 and prompted sign-in');
  assert.equal(new URLSearchParams(h.location.search).get('q'), 'pending invite %');
  assert.equal([...h.timers.values()].some(timer => timer.delay === 300), false);
  login.addEventListener('click', event => event.preventDefault());
  await fire(login, 'click', { button: 0 });
  assert.equal(requests.length, requestCount + 1, 'only the refresh request ran before sign-in');

  expired = false;
  const returning = harness(fetchImpl, h.storage, h.session);
  await returning.app.init();
  await settle();
  const restored = returning.document.querySelector('#content');
  assert.equal(restored.querySelector('input[type="search"]').value, 'pending invite %');
  assert.equal(restored.querySelector('th[aria-sort="ascending"]').textContent, 'Reason');
  assert.equal(memberLabelled(restored, 'Rows per page').value, '100');
  const location = new URLSearchParams(returning.location.search);
  for (const [key, value] of Object.entries({ ...view, q: 'pending invite %' })) assert.equal(location.get(key), value, key);
  assert.equal(requests.length, requestCount + 2, 'the restored list loaded once');
  const request = requests.at(-1);
  for (const [key, value] of Object.entries({ ...controls, q: 'pending invite %', limit: '100' })) assert.equal(request.get(key), value, key);
  assert.equal(request.has('after'), false);
});

test('editing a ban reason saves the jModGuard reason and reloads the list', async () => {
  const calls = [];
  const h = harness(async (url, opts) => {
    calls.push({ url, opts });
    if (opts.method === 'PUT') return response({ changed: true, reason: 'Raid account' });
    return response(banRows());
  });
  const root = await bansView(h);
  const row = root.querySelectorAll('tbody tr')[1];
  await fire(findNode(row, n => n.localName === 'button' && n.getAttribute('aria-label') === 'Edit reason'), 'click');
  const box = findNode(row, n => n.localName === 'textarea');
  assert.equal(box.value, 'Repeated messages', 'the editor starts from the reason shown');
  assert.match(textOf(row), /Discord keeps the original reason/);
  await fire(box, 'input', { target: { value: 'Raid account' } });
  box.value = 'Raid account';
  await fire(box, 'change');
  const reads = calls.length;
  await fire(findNode(row, n => n.localName === 'button' && n.textContent === 'Save reason'), 'click');
  await settle();
  const put = calls.find(call => call.opts.method === 'PUT');
  assert.equal(put.url, `/api/guilds/${h.app.state.guildId}/bans/2/reason`);
  assert.deepEqual(JSON.parse(put.opts.body), { reason: 'Raid account' });
  assert.equal(put.opts.headers['x-jmodguard-enrollment'], 'membership');
  assert.ok(calls.length > reads + 1, 'the list is read again after saving');
  assert.equal(findNode(row, n => n.localName === 'textarea'), null);
});

test('a ban reason cannot be retyped while its save is pending', async () => {
  let release;
  const pending = new Promise(resolve => { release = resolve; });
  const h = harness(async (url, opts) => {
    if (opts.method === 'PUT') { await pending; return response({ changed: true, reason: 'First submitted draft' }); }
    return response(banRows());
  });
  const root = await bansView(h);
  const row = root.querySelectorAll('tbody tr')[1];
  await fire(findNode(row, n => n.localName === 'button' && n.getAttribute('aria-label') === 'Edit reason'), 'click');
  const box = findNode(row, n => n.localName === 'textarea');
  box.value = 'First submitted draft';
  await fire(box, 'input', { target: { value: 'First submitted draft' } });
  assert.equal(box.disabled, false);
  await fire(findNode(row, n => n.localName === 'button' && n.textContent === 'Save reason'), 'click');
  await settle();
  assert.equal(findNode(row, n => n.localName === 'textarea').disabled, true, 'no new text can be typed and then dropped');
  release();
  await settle();
  assert.equal(findNode(row, n => n.localName === 'textarea'), null);
});

test('an unsaved ban reason survives reloads and is never discarded without asking', async () => {
  const prompts = [];
  let discard = false;
  const calls = [];
  const h = harness(async (url, opts) => {
    calls.push({ url, opts });
    return response(banRows());
  }, new Map(), new Map(), message => { prompts.push(message); return discard; });
  const root = await bansView(h);
  const rows = () => [...root.querySelectorAll('tbody tr')];
  const button = (node, name) => findNode(node, n => n.localName === 'button' && (n.getAttribute('aria-label') === name || n.textContent === name));
  const box = node => findNode(node, n => n.localName === 'textarea');
  await fire(button(rows()[0], 'Edit reason'), 'click');
  box(rows()[0]).value = 'Draft for the first ban';
  await fire(box(rows()[0]), 'input', { target: { value: 'Draft for the first ban' } });
  assert.equal(h.app.isDirty(), true);
  // Opening a second editor asks first; declining keeps the open draft and its protection.
  await fire(button(rows()[1], 'Edit reason'), 'click');
  assert.deepEqual(prompts, ['Discard unsaved changes?']);
  assert.equal(box(rows()[1]), null, 'only one reason editor is open');
  assert.equal(box(rows()[0]).value, 'Draft for the first ban');
  assert.equal(h.app.isDirty(), true);
  // Reloading the list, by hand or after a ban, keeps the draft.
  const reads = calls.length;
  await fire(button(root, 'Refresh'), 'click');
  await settle();
  assert.ok(calls.length > reads, 'the list was read again');
  assert.equal(box(rows()[0]).value, 'Draft for the first ban');
  assert.equal(h.app.isDirty(), true);
  // The ban dialog clears the page's unsaved state when it closes, so it asks first too.
  await fire(button(root, 'Ban user'), 'click');
  assert.equal(prompts.length, 2);
  assert.equal(h.document.querySelector('.ban-dialog'), null);
  assert.equal(box(rows()[0]).value, 'Draft for the first ban');
  // Accepting discards that draft and opens the other row clean; cancelling it stays clean.
  discard = true;
  await fire(button(rows()[1], 'Edit reason'), 'click');
  assert.equal(prompts.length, 3);
  assert.equal(box(rows()[0]), null);
  assert.equal(box(rows()[1]).value, 'Repeated messages');
  assert.equal(h.app.isDirty(), false);
  await fire(button(rows()[1], 'Cancel'), 'click');
  assert.equal(box(rows()[1]), null);
  assert.equal(h.app.isDirty(), false);
});

test('the ban dialog queues a real ban with its options and shows the refusal', async () => {
  const calls = [];
  const confirms = [];
  const job = (state, outcome) => ({ id: 'ban-job', guild_id: '987654321098765432', actor_id: '123456789012345678', enrollment_id: 'membership', state, outcome,
    action: { kind: 'ban', user_id: '4242', reason: 'Raid account', delete_message_days: 1 } });
  const h = harness(async (url, opts) => {
    calls.push({ url, opts });
    if (url.endsWith('/ban')) return response(job('failed', 'target_role_not_below_moderator'));
    return response({ bans: [], names: {} });
  }, new Map(), new Map(), message => { confirms.push(message); return true; });
  const root = await bansView(h);
  await fire(findNode(root, n => n.localName === 'button' && n.textContent === 'Ban user'), 'click');
  const dialog = h.document.querySelector('.ban-dialog');
  assert.ok(dialog, 'Ban user opens the dialog');
  const idBox = findNode(dialog, n => n.localName === 'input' && n.getAttribute('placeholder') === 'Search members by name, or paste an ID');
  idBox.value = '4242';
  await fire(idBox, 'input', { target: { value: '4242' } });
  await fire(idBox, 'keydown', { key: 'Enter' });
  const reason = findNode(dialog, n => n.localName === 'input' && n.getAttribute('placeholder') === "Shown in Discord's audit log");
  reason.value = 'Raid account';
  await fire(reason, 'input', { target: { value: 'Raid account' } });
  const days = findNode(dialog, n => n.localName === 'select');
  days.value = '1';
  await fire(days, 'change', { target: { value: '1' } });
  await fire(findNode(dialog, n => n.localName === 'button' && n.textContent === 'Ban user'), 'click');
  await settle();
  assert.deepEqual(confirms, ['Ban user 4242 from this server? This runs in Discord.']);
  const post = calls.find(call => call.url.endsWith('/ban'));
  assert.equal(post.opts.method, 'POST');
  assert.equal(post.opts.headers['x-jmodguard-enrollment'], 'membership');
  const body = JSON.parse(post.opts.body);
  assert.equal(body.user_id, '4242', 'snowflakes stay strings');
  assert.equal(body.reason, 'Raid account');
  assert.equal(body.delete_message_days, 1);
  assert.equal(body.duration_minutes, undefined, 'an empty duration is a permanent ban');
  assert.match(body.request_id, /^\d+_/);
  assert.match(textOf(h.document.querySelector('.ban-receipt')), /Refused: this member's highest role is not below yours\./);
});

test('the ban dialog finds current members by name and says when the search failed', async () => {
  const calls = [];
  let search = () => response({ members: [{ user_id: '9007199254740993', display_name: 'JATMN' }], next_cursor: null, total: null });
  const h = harness(async (url, opts) => {
    calls.push({ url, opts });
    if (url.includes('/members?')) return search(opts.signal);
    if (url.endsWith('/ban')) return response({ id: 'ban-job', guild_id: h.app.state.guildId, actor_id: '123456789012345678', enrollment_id: 'membership', state: 'failed', outcome: 'target_role_not_below_moderator', action: { kind: 'ban', user_id: '9007199254740993' } });
    return response({ bans: [], names: {} });
  }, new Map(), new Map(), () => true);
  const root = await bansView(h);
  await fire(findNode(root, n => n.localName === 'button' && n.textContent === 'Ban user'), 'click');
  const dialog = h.document.querySelector('.ban-dialog');
  const idBox = dialog.querySelector('input[placeholder="Search members by name, or paste an ID"]');
  const type = async value => {
    idBox.value = value;
    await fire(idBox, 'input', { target: { value } });
    if (value) await settleMemberSearch(h);
    await settle();
  };
  const results = () => textOf(dialog.querySelector('ul.picker-results'));
  await type('jatmn');
  const read = calls.filter(call => call.url.includes('/members?')).at(-1);
  assert.equal(read.url, `/api/guilds/${h.app.state.guildId}/members?q=jatmn&limit=8&status=current`);
  assert.equal(read.opts.method, 'POST');
  assert.equal(read.opts.headers['x-jmodguard-enrollment'], 'membership');
  assert.equal(results(), 'JATMN9007199254740993');
  search = () => response({ members: [], next_cursor: null, total: null });
  await type('nobody');
  assert.equal(results(), 'No matching members.');
  search = () => ({ ok: false, status: 503, headers: { get: () => null }, text: async () => JSON.stringify({ error: 'Members request timed out. Please try again.' }) });
  await type('jatm');
  assert.equal(results(), "Couldn't search members: Members request timed out. Please try again. Paste their ID instead.");
  assert.equal(dialog.querySelector('ul.picker-results [role="alert"]') !== null, true);
  search = () => { throw new TypeError('Failed to fetch'); };
  await type('offline');
  assert.equal(results(), "Couldn't search members: Failed to fetch. Paste their ID instead.");

  let cancelledSignal;
  search = signal => new Promise((_, reject) => {
    cancelledSignal = signal;
    signal.addEventListener('abort', () => reject(new DOMException('aborted', 'AbortError')), { once: true });
  });
  await type('jatmn');
  assert.equal(cancelledSignal.aborted, false);
  await type('');
  assert.equal(cancelledSignal.aborted, true);

  let resolveRetry;
  const retry = new Promise(resolve => { resolveRetry = resolve; });
  search = () => retry;
  await type('jatmn');
  assert.equal(dialog.querySelector('ul.picker-results')?.textContent, undefined,
    'a cancelled search should leave no results while the same query is retried');
  resolveRetry(response({ members: [{ user_id: '9007199254740993', display_name: 'JATMN' }], next_cursor: null, total: null }));
  await settle();
  await fire(findNode(dialog, n => n.localName === 'button' && textOf(n).startsWith('JATMN')), 'click');
  assert.deepEqual([...dialog.querySelectorAll('ul.picker-chips .picker-chip-text')].map(textOf), ['JATMN']);
  await fire(findNode(dialog, n => n.localName === 'button' && n.textContent === 'Ban user'), 'click');
  await settle();
  const post = calls.find(call => call.url.endsWith('/ban'));
  assert.equal(JSON.parse(post.opts.body).user_id, '9007199254740993');
});

// #871: a name typed into the shared member picker sends one directory read once typing settles.
test('the member picker waits for typing to settle and drops searches on close or a server change', async () => {
  const reads = [];
  let search = () => response({ members: [{ user_id: '9007199254740993', display_name: 'JATMN' }], next_cursor: null, total: null });
  const h = harness(async (url, opts) => {
    if (url.includes('/members?')) {
      reads.push({ url, signal: opts.signal });
      return search(opts.signal);
    }
    return response({ bans: [], names: {} });
  });
  const root = await bansView(h);
  const open = async () => {
    await fire(findNode(root, n => n.localName === 'button' && n.textContent === 'Ban user'), 'click');
    return h.document.querySelector('.ban-dialog');
  };
  let dialog = await open();
  const idBox = () => dialog.querySelector('input[placeholder="Search members by name, or paste an ID"]');
  const type = async value => {
    const box = idBox();
    box.value = value;
    await fire(box, 'input', { target: { value } });
  };
  const queries = () => reads.map(read => new URL(read.url, 'https://fixture.test').searchParams.get('q'));
  const searchTimers = () => memberSearchTimers(h);
  const settleSearch = () => settleMemberSearch(h);
  const cancel = () => fire(findNode(dialog, n => n.localName === 'button' && n.textContent === 'Cancel'), 'click');

  let previous = null;
  for (const value of ['j', 'ja', 'jat', 'jatm', 'jatmn']) {
    await type(value);
    const pending = searchTimers();
    assert.equal(pending.length, 1, 'each edit replaces the pending search');
    assert.notEqual(pending[0][0], previous, 'the wait restarts from the latest edit');
    assert.equal(h.timers.has(previous), false, 'the earlier wait is cancelled');
    previous = pending[0][0];
  }
  assert.deepEqual(queries(), [], 'no directory read starts while the name is still being typed');
  await settleSearch();
  assert.deepEqual(queries(), ['jatmn'], 'only the final text is searched');
  assert.equal(reads[0].url, `/api/guilds/${h.app.state.guildId}/members?q=jatmn&limit=8&status=current`);
  assert.equal(textOf(dialog.querySelector('ul.picker-results')), 'JATMN9007199254740993');

  // A single settled character still searches, and a failure is still not an empty result.
  search = () => { throw new TypeError('Failed to fetch'); };
  await type('j');
  await settleSearch();
  assert.deepEqual(queries(), ['jatmn', 'j']);
  assert.equal(textOf(dialog.querySelector('ul.picker-results')), "Couldn't search members: Failed to fetch. Paste their ID instead.");
  search = () => response({ members: [], next_cursor: null, total: null });
  await type('x');
  await settleSearch();
  assert.equal(textOf(dialog.querySelector('ul.picker-results')), 'No matching members.');

  // Enter while a name waits for typing to settle searches it at once instead of rejecting it as an ID.
  search = () => response({ members: [{ user_id: '4545', display_name: 'Kit' }], next_cursor: null, total: null });
  await type('kit');
  await fire(idBox(), 'keydown', { key: 'Enter', isComposing: true });
  assert.equal(searchTimers().length, 1, 'Enter that confirms an input method candidate leaves the wait alone');
  assert.deepEqual(queries(), ['jatmn', 'j', 'x']);
  assert.equal(dialog.querySelector('.id-picker p.err'), null);
  await fire(idBox(), 'keydown', { key: 'Enter' });
  await settle();
  assert.equal(searchTimers().length, 0, 'Enter starts the waiting search');
  assert.deepEqual(queries(), ['jatmn', 'j', 'x', 'kit']);
  assert.equal(dialog.querySelector('.id-picker p.err'), null, 'a waiting name is not rejected as an ID');
  assert.equal(textOf(dialog.querySelector('ul.picker-results')), 'Kit4545');

  // Clearing the box, pasting an ID or selecting typed IDs cancels the pending search.
  const chips = () => [...dialog.querySelectorAll('ul.picker-chips .picker-chip-text')].map(textOf);
  await type('jat');
  await type('');
  assert.equal(searchTimers().length, 0, 'clearing the box cancels the pending search');
  await type('jat');
  await type('4242');
  assert.equal(searchTimers().length, 0, 'a pasted ID cancels the pending search');
  await fire(idBox(), 'keydown', { key: 'Enter' });
  assert.deepEqual(chips(), ['User 4242'], 'a pasted ID is selected at once');
  await type('4242,4343');
  assert.equal(searchTimers().length, 1);
  await fire(idBox(), 'keydown', { key: 'Enter' });
  assert.deepEqual(chips(), ['User 4343']);
  assert.equal(searchTimers().length, 0, 'selecting cancels the pending search');
  assert.deepEqual(queries(), ['jatmn', 'j', 'x', 'kit']);

  // Closing the dialog before the delay sends nothing.
  await type('jat');
  await cancel();
  assert.equal(h.document.querySelector('.ban-dialog'), null);
  assert.equal(searchTimers().length, 0, 'closing the picker cancels its pending search');

  // A server change before the delay sends nothing to either server.
  dialog = await open();
  await type('jatmn');
  h.app.state.guildId = h.app.state.guilds[1].id;
  await settleSearch();
  assert.deepEqual(queries(), ['jatmn', 'j', 'x', 'kit'], 'a search typed for one server is not sent after a server change');
  h.app.state.guildId = h.app.state.guilds[0].id;
  await cancel();

  // Closing the dialog aborts a search already sent.
  dialog = await open();
  search = signal => new Promise((_, reject) => signal.addEventListener('abort', () => reject(new DOMException('aborted', 'AbortError')), { once: true }));
  await type('jatmn');
  await settleSearch();
  assert.deepEqual(queries(), ['jatmn', 'j', 'x', 'kit', 'jatmn']);
  assert.equal(reads.at(-1).signal.aborted, false);
  await cancel();
  assert.equal(reads.at(-1).signal.aborted, true, 'closing the picker aborts its search');
  assert.equal(searchTimers().length, 0);
});

// #709: node:assert renders a failed comparison by inspecting both values without a practical
// depth limit. A node mounted in the page reaches React's fiber tree, and that report grew
// without bound. This tree is tiny, so a regression fails on the message instead of running away.
test('failed assertions on mounted nodes report a short preview', () => {
  const h = harness();
  const node = h.mount(() => React.createElement('p', { className: 'probe' }, 'Mounted text')).querySelector('p.probe');
  assert.ok(Object.keys(node).some(key => key.startsWith('__reactFiber')), 'React links the node to its fiber');
  assert.throws(() => assert.equal(node, null, 'the node is gone'),
    { message: 'the node is gone\nExpected <p class="probe"> "Mounted text" to be null' });
  assert.throws(() => assert.deepEqual([node], []), error => error.message.length <= 700);
});

test('failed assertions on large objects and functions report short previews', t => {
  let deep = { leaf: 'unvisited' };
  const nested = new WeakSet([deep]);
  for (let index = 0; index < 500; index++) {
    deep = { next: deep };
    nested.add(deep);
  }
  let getterCalls = 0;
  const graph = {
    deep,
    text: 'x'.repeat(100_000),
    get accessor() {
      getterCalls++;
      throw new Error('assertion preview called a getter');
    },
  };
  for (let index = 0; index < 10_000; index++) graph[`extra${index}`] = deep;
  function withGraph() {}
  withGraph.graph = graph;

  const describe = Object.getOwnPropertyDescriptor;
  let outerReads = 0;
  let nestedReads = 0;
  t.mock.method(Object, 'getOwnPropertyDescriptor', (value, key) => {
    if (value === graph) outerReads++;
    if (nested.has(value)) nestedReads++;
    return describe(value, key);
  });

  assert.throws(() => assert.equal(graph, null), {
    name: 'AssertionError',
    message: /^Expected \{deep: \[Object\], text: "x{80}…", accessor: \[Accessor\], extra0: \[Object\], …\} to be null$/,
  });
  assert.throws(() => assert.equal(withGraph, null), {
    name: 'AssertionError',
    message: 'Expected [Function withGraph] to be null',
  });
  assert.ok(outerReads <= 5, 'preview reads at most four fields plus one to detect truncation');
  assert.equal(nestedReads, 0, 'preview does not read nested descriptors');
  assert.equal(getterCalls, 0, 'preview does not invoke the getter');
});

test('the ban dialog locks all submitted options until acknowledgment or failure', async t => {
  for (const acknowledged of [true, false]) await t.test(acknowledged ? 'acknowledged' : 'failed request', async () => {
    const calls = [];
    let release;
    const pending = new Promise(resolve => { release = resolve; });
    const h = harness(async (url, opts) => {
      calls.push({ url, opts });
      if (url.endsWith('/ban')) return pending;
      return response({ bans: [], names: {} });
    });
    const root = await bansView(h);
    const button = node => findNode(node, n => n.localName === 'button' && n.textContent === 'Ban user');
    await fire(button(root), 'click');
    const dialog = h.document.querySelector('.ban-dialog');
    const idBox = dialog.querySelector('input[placeholder="Search members by name, or paste an ID"]');
    idBox.value = '4242';
    await fire(idBox, 'input');
    await fire(idBox, 'keydown', { key: 'Enter' });
    const reason = dialog.querySelector('input[placeholder="Shown in Discord\'s audit log"]');
    const days = dialog.querySelector('select');
    const duration = dialog.querySelector('input[placeholder="Leave empty for a permanent ban"]');
    const options = [[reason, 'Submitted reason'], [days, '3'], [duration, '30']];
    for (const [control, value] of options) {
      assert.equal(control.disabled, false);
      control.value = value;
      await fire(control, control === days ? 'change' : 'input');
    }
    await fire(button(dialog), 'click');
    assert.equal(h.app.isBusy(), true);
    assert.equal(h.app.isDirty(), true);
    for (const [control, value] of options) {
      assert.equal(control.disabled, true, 'submitted options cannot accept unsent edits');
      assert.equal(control.value, value);
    }
    const requests = calls.filter(call => call.url.endsWith('/ban'));
    assert.equal(requests.length, 1);
    const body = JSON.parse(requests[0].opts.body);
    assert.equal(body.user_id, '4242');
    assert.equal(body.reason, 'Submitted reason');
    assert.equal(body.delete_message_days, 3);
    assert.equal(body.duration_minutes, 30);
    release(acknowledged
      ? response({ id: 'ban-job', guild_id: h.app.state.guildId, actor_id: '123456789012345678', enrollment_id: 'membership', state: 'pending', outcome: null, action: { kind: 'ban', ...body } })
      : { ok: false, status: 400, headers: { get: () => null }, text: async () => JSON.stringify({ error: 'Ban request rejected' }) });
    await settle();
    assert.equal(h.app.isBusy(), false);
    if (acknowledged) {
      assert.equal(dialog.querySelector('.ban-form'), null);
      assert.match(textOf(dialog.querySelector('.ban-receipt')), /Queued\. Waiting for the bot/);
      assert.equal(h.app.isDirty(), false);
    } else {
      assert.equal(dialog.querySelector('.ban-receipt'), null);
      assert.equal(h.app.isDirty(), true, 'a failed request keeps its draft');
      for (const [control, value] of options) {
        assert.equal(control.disabled, false, 'options can be corrected after failure');
        assert.equal(control.value, value);
      }
    }
  });
});

test('Bot actions names ban requests and explains their results', async () => {
  const jobs = [
    { id: 'b1', guild_id: '987654321098765432', actor_id: '1', enrollment_id: 'membership', created_at: 1790000000, state: 'failed', outcome: 'bot_missing_permissions', action: { kind: 'ban', user_id: '4242', reason: 'x', delete_message_days: 0 } },
    { id: 'b2', guild_id: '987654321098765432', actor_id: '1', enrollment_id: 'membership', created_at: 1790000000, state: 'succeeded', outcome: 'banned', action: { kind: 'ban', user_id: '4343', reason: 'x', delete_message_days: 0 } },
  ];
  for (const action of [
    { kind: 'set_log_channel', event: 'member_ban', channel_id: '5555' },
    { kind: 'member_sync', operation: 'resume' },
    { kind: 'ban', user_id: '4444', reason: 'x', delete_message_days: 0 },
    { kind: 'unban', user_id: '4444', reason: 'x' },
  ]) jobs.push({ ...jobs[0], id: `permission-${jobs.length}`, outcome: 'permission_revoked', action });
  const h = harness(async () => response(jobs));
  h.app.state.config = { enrollment_id: 'membership' };
  const panel = h.app.tabActions();
  await settle();
  const rows = [...panel.querySelectorAll('tbody tr')];
  assert.equal(textOf(rows[0].cells[1]), 'Ban 4242');
  assert.equal(textOf(rows[0].cells[4]), 'Discord refused: jModGuard lacks Ban Members or its role is too low.');
  assert.equal(textOf(rows[1].cells[4]), 'Banned in Discord.');
  assert.equal(rows.length, 6);
  for (const [index, row] of rows.slice(2).entries()) {
    assert.equal(textOf(row.cells[4]), 'Refused: you no longer have permission for this action.', `permission_revoked for ${jobs[index + 2].action.kind}`);
  }
});

test('dashboard moderation counts stay with their requested server', async () => {
  const pending = [];
  const { app } = harness((url, options) => new Promise(resolve => pending.push({ url, method: options.method, resolve })));
  app.state.config = { settings: { prefix: '!', bot_name: '' }, rules: [], commands: [], log_channels: [], badwords: [] };
  const first = app.tabDashboard();
  app.state.guildId = app.state.guilds[1].id;
  const second = app.tabDashboard();
  const stats = pending.filter(p => p.url.endsWith('/stats'));
  assert.equal(stats[0].url, `/api/guilds/${app.state.guilds[0].id}/stats`);
  assert.equal(stats[1].url, `/api/guilds/${app.state.guilds[1].id}/stats`);
  assert.equal(stats[0].method, 'POST');
  assert.equal(stats[1].method, 'POST');
  const value = (root, label) => Array.from(findNode(root, n => n.className === 'stat' && textOf(n).includes(label)).children).find((c) => c.className === 'stat-value').textContent;
  stats[1].resolve(response({ events: 7, warns: 2, bans: 1, cases: 4 }));
  await settle();
  assert.equal(value(second, 'Moderation records'), '7');
  assert.equal(value(second, 'Warns'), '2');
  assert.equal(value(second, 'Bans'), '1');
  assert.equal(value(second, 'Cases'), '4');
  stats[0].resolve(response({ events: 900, warns: 8, bans: 3 }));
  await settle();
  assert.equal(value(first, 'Moderation records'), '900');
  assert.equal(value(second, 'Moderation records'), '7');
});

test('dashboard does not show zero moderation counts when stats are unavailable', async () => {
  const { app } = harness(async () => { throw new Error('offline'); });
  app.state.config = { settings: { prefix: '!', bot_name: '' }, rules: [], commands: [], log_channels: [], badwords: [] };
  const dashboard = app.tabDashboard();
  await settle();
  for (const label of ['Moderation records', 'Warns', 'Bans', 'Cases']) {
    const card = findNode(dashboard, n => n.className === 'stat' && textOf(n).includes(label));
    assert.equal(Array.from(card.children).find((c) => c.className === 'stat-value').textContent, 'Unavailable');
  }
});

// Getting started is complete with one enabled rule, one enabled command and one routed log channel.
const configuredDashboard = () => ({
  settings: { prefix: '!', bot_name: 'Guard' },
  rules: [{ rule_id: 'mention_spam', effective: { enabled: true, dry_run: false } }, { rule_id: 'invites', effective: { enabled: false, dry_run: true } }],
  commands: [{ name: 'ban', effective: { enabled: true } }, { name: 'warn', effective: { enabled: false } }],
  log_channels: [{ event: 'message_delete', effective: '123456789012345678' }, { event: 'member_join', effective: '0' }],
  badwords: [{ pattern: 'a' }, { pattern: 'b' }, { pattern: 'c' }],
});
const gettingStarted = (root) => findNode(root, n => String(n.className).split(/\s+/).includes('getting-started'));

test('dashboard hides Getting started only once every setup step has data', async () => {
  const cases = [
    ['configured server', configuredDashboard(), false],
    ['zero rules', { ...configuredDashboard(), rules: [] }, true],
    ['only disabled rules', { ...configuredDashboard(), rules: [{ rule_id: 'x', effective: { enabled: false, dry_run: false } }] }, true],
    ['no enabled command', { ...configuredDashboard(), commands: [{ name: 'ban', effective: { enabled: false } }] }, true],
    ['only cleared log channels', { ...configuredDashboard(), log_channels: [{ event: 'message_delete', effective: '0' }, { event: 'member_join', effective: null }] }, true],
    ['missing collections', { settings: { prefix: '!', bot_name: '' } }, true],
    ['partial records', { ...configuredDashboard(), rules: [{ rule_id: 'x' }], commands: [{ name: 'ban', effective: null }] }, true],
  ];
  for (const [name, config, shown] of cases) {
    const { app } = harness(async () => response({ events: 1, warns: 0, bans: 0, cases: 0 }));
    app.state.config = config;
    const dashboard = app.tabDashboard();
    await settle();
    assert.equal(Boolean(gettingStarted(dashboard)), shown, name);
    if (shown) {
      assert.match(textOf(gettingStarted(dashboard)), /Tune automod[\s\S]*Configure commands[\s\S]*Route your logs/, name);
    }
    // The stat grid renders even when collections are missing.
    assert.ok(Boolean(findNode(dashboard, n => String(n.className).split(/\s+/).includes('dashboard-stats'))), name);
  }
});

test('dashboard setup state comes from configuration, not the stats read or its failure', async () => {
  for (const fetchImpl of [() => new Promise(() => {}), async () => { throw new Error('offline'); }]) {
    for (const [config, shown] of [[configuredDashboard(), false], [{ ...configuredDashboard(), rules: [] }, true]]) {
      const { app } = harness(fetchImpl);
      app.state.config = config;
      const dashboard = app.tabDashboard();
      await settle();
      assert.equal(Boolean(gettingStarted(dashboard)), shown);
      assert.match(textOf(dashboard), /Loading…|Unavailable/);
    }
  }
  // Before configuration loads, the workspace shows its loading panel and no setup guide.
  const h = harness(() => new Promise(() => {}));
  h.app.state.config = null;
  h.app.state.configRead = { activity: 'loading', error: null };
  h.app.renderTab();
  await settle();
  assert.match(textOf(h.nodes.get('#content')), /Loading your workspace/);
  assert.equal(Boolean(h.document.querySelector('#content .getting-started')), false, 'no setup guide while loading');
});

test('dashboard shows the configured and measured stats in one compact grid', async () => {
  const { app } = harness(async () => response({ events: 7, warns: 2, bans: 1, cases: 4 }));
  app.state.config = configuredDashboard();
  const dashboard = app.tabDashboard();
  await settle();
  const grids = Array.from(dashboard.querySelectorAll('.stats'));
  assert.equal(grids.length, 1, 'one stat grid');
  assert.ok(grids[0].classList.contains('dashboard-stats'));
  const value = (label) => Array.from(grids[0].children)
    .find((n) => n.className === 'stat' && n.querySelector('.stat-title').textContent.startsWith(label))
    ?.querySelector('.stat-value').textContent;
  const expected = [
    ['Rules enabled', '1 / 2'], ['Rules in dry-run', '1'], ['Commands enabled', '1 / 2'], ['Log channels', '1'],
    ['Moderation records', '7'], ['Warns', '2'], ['Bans', '1'], ['Cases', '4'],
    ['Prefix', '!'], ['Bot nickname', 'Guard'], ['Badword patterns', '3'],
  ];
  assert.equal(value('Routine chat collection'), undefined);
  assert.equal(grids[0].children.length, expected.length, 'no stat dropped or duplicated');
  for (const [label, shown] of expected) assert.equal(value(label), shown, label);
  // The hero, its eyebrow and the separate explainer band are gone.
  assert.equal(dashboard.querySelector('.hero, .dashboard-hero, .eyebrow, .dashboard-note')?.className ?? null, null);
  const header = dashboard.querySelector('.page-header');
  assert.ok(Boolean(header), 'expected a page header');
  assert.equal(header.querySelectorAll('h2').length, 1);
  assert.equal(header.querySelector('h2').textContent, 'Command Center');
  assert.equal(Boolean(header.querySelector('p')), false, 'the header carries no paragraph copy');
  assert.match(header.querySelector('.page-header-detail').textContent, /First/);
  assert.deepEqual(Array.from(header.querySelectorAll('button')).map((b) => b.textContent), ['Review protection', 'View audit log']);
  for (const button of header.querySelectorAll('button')) {
    assert.ok(button.classList.contains('mantine-Button-root'));
    assert.equal(button.getAttribute('data-size'), 'sm');
  }
});

test('dashboard distinguishes an unset bot nickname from unavailable settings', async () => {
  for (const [settings, expected] of [
    [{ prefix: '!', bot_name: '' }, 'Not set'],
    [undefined, 'Unavailable'],
  ]) {
    const { app } = harness(async () => response({ events: 0, warns: 0, bans: 0, cases: 0 }));
    app.state.config = { ...configuredDashboard(), settings };
    const dashboard = app.tabDashboard();
    await settle();
    const tile = [...dashboard.querySelectorAll('.dashboard-stats > .stat')]
      .find((stat) => stat.querySelector('.stat-title').textContent === 'Bot nickname');
    assert.ok(tile, 'dashboard includes the bot nickname tile');
    assert.equal(tile.querySelector('.stat-value').textContent, expected);
  }
});

test('dashboard count explainer is an accessible, keyboard-reachable tooltip', async () => {
  const { app, document } = harness(async () => response({ events: 7, warns: 2, bans: 1, cases: 4 }));
  app.state.config = configuredDashboard();
  const dashboard = app.tabDashboard();
  await settle();
  const trigger = dashboard.querySelector('.tooltip-trigger');
  assert.ok(Boolean(trigger), 'expected an info tooltip trigger');
  assert.equal(trigger.tagName, 'BUTTON');
  assert.equal(trigger.getAttribute('type'), 'button');
  assert.notEqual(trigger.tabIndex, -1, 'keyboard focusable');
  assert.equal(trigger.getAttribute('aria-label'), 'About these counts');
  // The trigger sits with the stat it explains.
  assert.match(trigger.closest('.stat').querySelector('.stat-title').textContent, /^Moderation records/);
  assert.equal(trigger.getAttribute('aria-describedby'), null, 'closed until hover or focus');
  assert.equal(document.querySelector('[role="tooltip"]'), null, 'hidden until hover or focus');
  const tip = await openTooltip(trigger);
  assert.equal(tip.getAttribute('role'), 'tooltip');
  assert.equal(tip.textContent,
    'Moderation records exclude routine history and older plan summaries whose action type was not recorded. Those summaries remain in the Audit Log.');
  await fire(trigger, 'keydown', { key: 'Escape' });
  assert.equal(document.querySelector('[role="tooltip"]'), null, 'Escape dismisses the explainer');
  assert.equal(trigger.getAttribute('aria-describedby'), null);
  await fire(trigger, 'mouseenter');
  const hovered = document.getElementById(trigger.getAttribute('aria-describedby'));
  assert.ok(Boolean(hovered), 'hover shows the explainer');
  assert.equal(hovered.getAttribute('role'), 'tooltip');
  await fire(trigger, 'mouseleave');
  assert.equal(document.querySelector('[role="tooltip"]'), null);
});

test('count tooltip stays open while the pointer moves from the trigger onto its text', async () => {
  const { app, document } = harness(async () => response({ events: 7, warns: 2, bans: 1, cases: 4 }));
  app.state.config = configuredDashboard();
  const dashboard = app.tabDashboard();
  await settle();
  const trigger = dashboard.querySelector('.tooltip-trigger');
  const outside = trigger.closest('.stat').querySelector('.stat-value');
  trigger.getBoundingClientRect = () => ({ left: 100, top: 200, right: 124, bottom: 224, width: 24, height: 24, x: 100, y: 200 });
  await fire(trigger, 'mouseenter', { relatedTarget: outside, clientX: 112, clientY: 212 });
  const tip = document.getElementById(trigger.getAttribute('aria-describedby'));
  assert.ok(Boolean(tip), 'hovering the trigger shows the text');
  assert.ok(tip.hasAttribute('data-interactive'), 'interactive tooltip enables pointer-over-content');
  const above = parseFloat(tip.style.top || '0') < 200;
  tip.getBoundingClientRect = () => above
    ? { left: 60, top: 130, right: 260, bottom: 195, width: 200, height: 65, x: 60, y: 130 }
    : { left: 60, top: 229, right: 260, bottom: 294, width: 200, height: 65, x: 60, y: 229 };
  const gapY = above ? 198 : 226;
  const insideY = above ? 170 : 250;
  await fire(trigger, 'mouseleave', { relatedTarget: tip, clientX: 112, clientY: gapY });
  await fire(document.body, 'mousemove', { clientX: 112, clientY: gapY });
  await fire(tip, 'mouseenter', { relatedTarget: trigger, clientX: 112, clientY: insideY });
  assert.equal(tip.isConnected, true, 'moving onto the text keeps it open');
  await fire(tip, 'mouseleave', { relatedTarget: outside, clientX: 400, clientY: 400 });
  await fire(document.body, 'mousemove', { clientX: 400, clientY: 400 });
  assert.equal(document.querySelector('[role="tooltip"]'), null, 'leaving the text and trigger hides it');
  const css = fs.readFileSync(new URL('../frontend/style.css', import.meta.url), 'utf8');
  assert.doesNotMatch(css, /\.info-tip\b|\.info-tip-text\b|\.info-tip-trigger\b/);
});

test('hover-opened count tooltip closes on Escape wherever focus is and drops its listener', async () => {
  const h = harness(async () => response({ events: 7, warns: 2, bans: 1, cases: 4 }));
  h.app.state.config = configuredDashboard();
  const dashboard = h.app.tabDashboard();
  await settle();
  const trigger = dashboard.querySelector('.tooltip-trigger');
  assert.equal(h.documentListeners.has('keydown'), false, 'no listener while closed');
  await fire(trigger, 'mouseenter');
  const tip = h.document.getElementById(trigger.getAttribute('aria-describedby'));
  assert.ok(Boolean(tip));
  assert.notEqual(h.document.activeElement, trigger, 'focus stays elsewhere');
  await fire(h.document.body, 'keydown', { key: 'a' });
  assert.equal(tip.isConnected, true, 'other keys leave it open');
  await fire(h.document.body, 'keydown', { key: 'Escape' });
  assert.equal(h.document.querySelector('[role="tooltip"]'), null, 'Escape dismisses hover-opened text');
  assert.equal(trigger.getAttribute('aria-describedby'), null);
  assert.equal(h.documentListeners.has('keydown'), false, 'closing removes the document listener');
});

test('toast notifications use Mantine Notifications with tone colors, persistent live region, modal focus safety, and autoClose timings', async () => {
  const h = harness();
  const liveRegion = h.document.querySelector('.mantine-Notifications-root[data-position="bottom-right"]');
  assert.ok(liveRegion, 'persistent live region must be mounted before first toast');
  assert.equal(liveRegion.getAttribute('role'), 'status');
  assert.equal(liveRegion.getAttribute('aria-live'), 'polite');
  assert.equal(liveRegion.getAttribute('aria-atomic'), 'true');
  assert.equal(liveRegion.textContent.trim(), '', 'live region starts empty before first toast');
  assert.equal(h.toast(), null);
  const css = fs.readFileSync(new URL('../frontend/style.css', import.meta.url), 'utf8');
  const controlsCss = fs.readFileSync(new URL('../frontend/controls.css', import.meta.url), 'utf8');
  assert.doesNotMatch(css, /#toast\b/);
  assert.doesNotMatch(controlsCss, /\.toast\b/);

  h.app.toast('Saved settings', 'success');
  await settle();
  const ok = h.toast();
  assert.ok(ok, 'Mantine notification renders');
  assert.ok(liveRegion.contains(ok), 'notification renders inside the persistent live region');
  assert.equal(ok.getAttribute('role'), 'group', 'individual toast overrides Mantine default role="alert" so polite host controls priority');
  assert.equal(ok.textContent, 'Saved settings');
  assert.equal(ok.getAttribute('data-toast-kind'), 'success');
  assert.equal(ok.style.getPropertyValue('--notification-color'), 'var(--good)');
  assert.ok(ok.querySelector('.mantine-Notification-closeButton'), 'non-modal toast includes dismiss button');
  assert.equal(h.timers.size, 1);
  assert.equal([...h.timers.values()][0].delay, 2600);

  // While a configuration editor modal is open, a persistent live region is mounted inside
  // the aria-modal dialog before validation runs, the global host mutes aria-live to avoid
  // duplicate speech, and the toast omits the close button outside the modal focus trap.
  h.app.state.config = configuredDashboard();
  h.app.editCommand(null);
  await settle();
  const modalDialog = h.document.querySelector('[aria-modal="true"]');
  assert.ok(modalDialog, 'editor renders as aria-modal dialog');
  const modalLive = modalDialog.querySelector('[data-modal-toast-status][role="status"][aria-live="polite"][aria-atomic="true"]');
  assert.ok(modalLive, 'persistent status live region is mounted inside the modal before validation');
  assert.equal(modalLive.textContent, '', 'modal live region starts empty before validation');
  assert.equal(liveRegion.getAttribute('aria-live'), 'off', 'global host mutes aria-live while modal is open');

  h.app.toast('Write failed', 'error');
  await settle();
  const err = h.toast();
  assert.ok(liveRegion.contains(err), 'visual modal error toast renders in notifications host');
  assert.equal(err.getAttribute('role'), 'group');
  assert.equal(err.textContent, 'Write failed');
  assert.equal(modalLive.textContent, 'Write failed', 'modal live region inside aria-modal announces editor validation error');
  const firstAnnouncementNode = modalLive.firstElementChild;
  assert.ok(firstAnnouncementNode, 'modal announcement renders as keyed child node');
  assert.equal(err.getAttribute('data-toast-kind'), 'error');
  assert.equal(err.style.getPropertyValue('--notification-color'), 'var(--bad)');
  assert.equal(err.querySelector('.mantine-Notification-closeButton'), null, 'modal error toast omits unreachable dismiss button outside focus trap');
  assert.equal(h.timers.size, 1);
  assert.equal([...h.timers.values()][0].delay, 5000);

  // Consecutive identical validation errors replace the child node inside the same mounted live region.
  h.app.toast('Write failed', 'error');
  await settle();
  assert.equal(modalLive.isConnected, true, 'persistent modal live region stays mounted');
  assert.equal(modalLive.textContent, 'Write failed');
  assert.notEqual(modalLive.firstElementChild, firstAnnouncementNode, 'repeated error replaces announcement child node for screen readers');

  h.app.toast('Heads up', 'info');
  await settle();
  const info = h.toast();
  assert.equal(info.textContent, 'Heads up');
  assert.equal(modalLive.textContent, 'Heads up');
  assert.equal(info.getAttribute('data-toast-kind'), 'info');
  assert.equal(info.style.getPropertyValue('--notification-color'), 'var(--accent)');
  assert.equal(h.timers.size, 1);
  assert.equal([...h.timers.values()][0].delay, 2600);
  await [...h.timers.values()][0].fn();
  assert.equal(h.toast(), null, 'autoClose hides the notification');
  assert.equal(modalLive.textContent, '', 'autoClose clears the modal live region');
});

const ANALYTICS_CONFIG = { settings: { prefix: '!', bot_name: '' }, rules: [{ rule_id: 'spam', name: 'Spam filter' }], commands: [], log_channels: [], badwords: [], enrollment_id: 'enroll-token' };
function analyticsDays(count, fill = () => ({})) {
  const today = new Date(fixtureClockEpoch());
  return Array.from({ length: count }, (_, i) => {
    const day = new Date(Date.UTC(today.getUTCFullYear(), today.getUTCMonth(), today.getUTCDate() - (count - 1 - i))).toISOString().slice(0, 10);
    return { day, warns: 0, bans: 0, automod: 0, mod_actions: 0, timeouts: 0, joins: 0, leaves: 0, ...fill(i) };
  });
}
function analyticsSummary(days = 30, overrides = {}) {
  return {
    window_days: days,
    series: analyticsDays(days, (i) => (i === days - 1 ? { warns: 3, bans: 1, automod: 5, mod_actions: 2, timeouts: 1, joins: 9, leaves: 4 } : {})),
    previous: { warns: 2, bans: 1, automod: 7, mod_actions: 2, timeouts: 0, joins: 4, leaves: 4 },
    top_rules: [{ key: 'spam', count: 4 }, { key: 'attachment_flood', count: 1 }],
    mod_action_kinds: [{ key: 'ban', count: 2 }],
    moderators: [{ moderator_id: '123', count: 1, name: 'Moderator One' }, { moderator_id: '9007199254740993', count: 1 }],
    heatmap: [[1, 14, 5], [3, 2, 1]],
    members: { current: 4321, banned: 12, known: 4500, coverage: 'complete' },
    ...overrides,
  };
}
const kpi = (panel, label) => [...panel.querySelectorAll('.an-kpi')].find((tile) => tile.querySelector('.an-kpi-label').textContent === label);
const kpiValue = (panel, label) => kpi(panel, label).querySelector('.an-kpi-value').textContent;
function chartHelpers() {
  const context = vm.createContext({ React, useState, h: React.createElement });
  return vm.runInContext(`${chartsSource}\n({ formatCount, formatExact, formatDelta, niceTicks, dayTickIndices, heatLevel, layoutTicks, horizontalTicks, KpiTile, RangeSelector })`, context);
}

test('analytics opens with a one-line header, range selector and info tip, then fills every panel progressively', async () => {
  const pending = [];
  const { app } = harness((url, options) => new Promise(resolve => pending.push({ url, options, resolve })));
  app.state.config = ANALYTICS_CONFIG;
  const panel = app.tabAnalytics();
  await settle();
  assert.equal(panel.querySelector('.hero, .dashboard-hero, .eyebrow')?.className ?? null, null);
  const header = panel.querySelector('.page-header');
  assert.equal(header.querySelector('h2').textContent, 'Analytics');
  assert.match(header.querySelector('.page-header-detail').textContent, /First · last 30 days \(UTC\)/);
  // The explanation lives in the collapsible info tip, not a paragraph on the page.
  const tip = header.querySelector('.tooltip-trigger');
  assert.equal(tip.getAttribute('aria-label'), 'About these trends');
  const tipBody = await openTooltip(tip);
  assert.match(tipBody.textContent, /never added up/);
  // Unverified Members may be recovering on its own, so the tip defers to the Members page instead of demanding Reconcile.
  assert.match(tipBody.textContent, /Open Members to see recovery progress, retry timing, and available controls/);
  await fire(tip, 'keydown', { key: 'Escape' });
  assert.equal([...panel.querySelectorAll('.dashboard-note strong')].some((n) => n.textContent === 'About these trends'), false);
  // Range selector: labelled group of pressed-state buttons.
  const range = panel.querySelector('[aria-label="Analytics date range"]');
  assert.equal(range.getAttribute('role'), 'group');
  assert.deepEqual([...range.querySelectorAll('button')].map((b) => [b.textContent, b.getAttribute('aria-label'), b.getAttribute('aria-pressed')]),
    [['7d', 'Last 7 days', 'false'], ['30d', 'Last 30 days', 'true'], ['90d', 'Last 90 days', 'false']]);
  // Before data arrives the layout and KPI strip are already on screen.
  const tiles = [...panel.querySelectorAll('.an-kpi')];
  assert.deepEqual(tiles.map((t) => t.querySelector('.an-kpi-label').textContent),
    ['Members', 'Net growth', 'Joins', 'Leaves', 'Warnings', 'Bans', 'Spam hits', 'Mod actions', 'Timeouts']);
  assert(tiles.every((t) => t.getAttribute('aria-busy') === 'true' && t.querySelector('.an-kpi-value').textContent === '…'));
  const titles = [...panel.querySelectorAll('.an-panel-title')].map((n) => n.textContent);
  assert.deepEqual(titles, ['Enforcement per day', 'Membership per day', 'Top automod rules', 'Mod actions by type', 'Mod actions by moderator', 'Activity by weekday and hour (UTC)']);
  assert.equal(panel.querySelectorAll('.an-panel [aria-busy="true"]').length, 6);
  // One summary request per range, bound to the page membership.
  assert.equal(pending.length, 1);
  assert.equal(pending[0].url, `/api/guilds/${app.state.guilds[0].id}/analytics?days=30`);
  assert.equal(pending[0].options.method, 'POST');
  assert.equal(pending[0].options.headers['x-jmodguard-enrollment'], 'enroll-token');
  pending[0].resolve(response(analyticsSummary()));
  await settle();
  assert.equal(pending.length, 1, 'every panel renders from the one response');
  assert.equal(kpiValue(panel, 'Members'), '4,321');
  assert.equal(kpiValue(panel, 'Warnings'), '3');
  assert.equal(kpi(panel, 'Warnings').querySelector('.an-delta').textContent, '+1');
  assert.equal(kpi(panel, 'Spam hits').querySelector('.an-delta').textContent, '−2');
  assert.equal(kpi(panel, 'Bans').querySelector('.an-delta').textContent, '±0');
  assert.equal(kpiValue(panel, 'Net growth'), '5');
  assert.equal(kpi(panel, 'Net growth').querySelector('.an-delta').textContent, '+5');
  assert.equal(kpi(panel, 'Warnings').getAttribute('aria-label'), 'Warnings: 3, up 1 vs previous 30 days');
  assert(kpi(panel, 'Joins').querySelector('svg.an-spark[aria-hidden="true"]'), 'each metric tile carries a sparkline');
  // The default chart compares all enforcement metrics.
  const charts = [...panel.querySelectorAll('svg[role="img"]')];
  assert.equal(charts.length, 3);
  assert.match(charts[0].getAttribute('aria-label'), /^Daily enforcement from .+: Warnings 3, Bans 1, Spam hits 5, Mod actions 2, Timeouts 1\. Use arrow keys/);
  assert.match(charts[1].getAttribute('aria-label'), /joins 9, leaves 4, net up 5/);
  assert.match(charts[2].getAttribute('aria-label'), /Busiest hour: Mon 14:00 UTC with 5 actions\./);
  assert.equal(charts[0].getAttribute('tabindex'), '0');
  // Breakdowns use stored names and keep exact snowflake strings.
  const ranks = [...panel.querySelectorAll('ol.an-rank')];
  assert.deepEqual(ranks.map((r) => r.getAttribute('aria-label')), ['Automod enforcement by rule', 'Mod actions by type', 'Mod actions by moderator']);
  assert.deepEqual([...ranks[0].querySelectorAll('.an-rank-label')].map((n) => n.textContent), ['Spam filter', 'attachment_flood']);
  assert.deepEqual([...ranks[1].querySelectorAll('.an-rank-label')].map((n) => n.textContent), ['Ban']);
  assert.deepEqual([...ranks[2].querySelectorAll('.an-rank-label')].map((n) => n.textContent), ['Moderator One', 'User 9007199254740993']);
  const metric = panel.querySelector('select[aria-label="Enforcement metric"]');
  metric.value = 'bans';
  await fire(metric, 'change');
  assert.match(charts[0].getAttribute('aria-label'), /^Daily enforcement from .+: Bans 1\. Use arrow keys/);
  assert.equal(pending.length, 1, 'changing visible metrics needs no API request');
  metric.value = 'all';
  await fire(metric, 'change');
  assert.match(charts[0].getAttribute('aria-label'), /Warnings 3, Bans 1/);
});

test('analytics range switching fetches each range once and reuses loaded ranges until they expire', async () => {
  const pending = [];
  const h = harness((url, options) => new Promise(resolve => pending.push({ url, options, resolve })));
  h.app.state.config = ANALYTICS_CONFIG;
  const panel = h.app.tabAnalytics();
  await settle();
  const button = (label) => panel.querySelector(`[aria-label="${label}"]`);
  pending.shift().resolve(response(analyticsSummary(30)));
  await settle();
  for (const [label, days] of [['Last 7 days', 7], ['Last 90 days', 90]]) {
    await fire(button(label), 'click');
    assert.equal(button(label).getAttribute('aria-pressed'), 'true');
    assert.equal(pending.length, 1, label);
    assert.equal(pending[0].url, `/api/guilds/${h.app.state.guilds[0].id}/analytics?days=${days}`);
    // Layout stays while the new range loads.
    assert.equal(kpiValue(panel, 'Warnings'), '…');
    pending.shift().resolve(response(analyticsSummary(days, { members: { current: days, banned: 0, known: days, coverage: 'complete' } })));
    await settle();
    assert.equal(kpiValue(panel, 'Members'), String(days));
    assert.match(panel.querySelector('.page-header-detail').textContent, new RegExp(`last ${days} days`));
  }
  // Already-loaded ranges switch back with no request.
  for (const [label, members] of [['Last 30 days', '4,321'], ['Last 7 days', '7'], ['Last 90 days', '90']]) {
    await fire(button(label), 'click');
    assert.equal(pending.length, 0, `${label} is served from the loaded range`);
    assert.equal(kpiValue(panel, 'Members'), members);
  }
  // Returning to the tab also reuses it; after the short client TTL it refetches.
  const again = h.app.tabAnalytics();
  await settle();
  assert.equal(pending.length, 0);
  assert.equal(kpiValue(again, 'Members'), '4,321');
  h.advanceTime(61000);
  await fire(button('Last 7 days'), 'click');
  assert.equal(pending.length, 1, 'an expired range refetches');
  // Signing out drops loaded summaries.
  pending.shift().resolve(response(analyticsSummary(7)));
  await settle();
  const guildId = h.app.state.guildId;
  h.app.handleAuthLoss(Object.assign(new Error('signed out'), { status: 401 }));
  h.app.state.guildId = guildId;
  h.app.tabAnalytics();
  await settle();
  assert.equal(pending.length, 1, 'no summary survives the session');
});

function assertEnforcementScale(chart) {
  for (const row of chart.querySelectorAll('.an-row')) {
    const bars = [...row.querySelectorAll('.an-bar')];
    const max = row.querySelector('.an-axis-value');
    const zero = row.querySelector('.an-axis-min');
    if (!bars.length) {
      assert.equal(max, null);
      assert.equal(zero, null);
      continue;
    }
    const barTop = Math.min(...bars.map(bar => Number(bar.getAttribute('y'))));
    assert.ok(Math.abs(Number(max.getAttribute('y')) - barTop) < 0.01,
      `${row.querySelector('.an-axis-label').textContent}: maximum aligns with the top of the tallest bar`);
    assert.equal(zero.textContent, '0');
    assert.equal(Number(zero.getAttribute('y')), Number(row.querySelector('.an-baseline').getAttribute('y1')),
      'zero aligns with the baseline');
  }
}

test('analytics tooltips show exact per-day values on hover and from the keyboard', async () => {
  const series = analyticsDays(7, (i) => ({ warns: i === 6 ? 1234567 : i, joins: i, leaves: i === 2 ? 3 : 0 }));
  const { app } = harness(async () => response(analyticsSummary(30, { series })));
  app.state.config = ANALYTICS_CONFIG;
  const panel = app.tabAnalytics();
  await settle();
  const [enforcement, membership] = panel.querySelectorAll('svg[role="img"]');
  assertEnforcementScale(enforcement);
  const readout = panel.querySelector('#an-enforcement-readout');
  assert.equal(readout.getAttribute('aria-live'), 'polite');
  assert.equal(enforcement.getAttribute('aria-describedby'), 'an-enforcement-readout');
  assert.match(readout.textContent, /arrow keys/);
  await fire(enforcement, 'keydown', { key: 'End' });
  assert.match(readout.textContent, /Warnings 1,234,567/);
  await fire(enforcement, 'keydown', { key: 'ArrowLeft' });
  assert.match(readout.textContent, /Warnings 5Bans 0/);
  await fire(enforcement, 'keydown', { key: 'Escape' });
  assert.match(readout.textContent, /arrow keys/);
  // Pointer hover over a day column, plus native titles on every column.
  const hits = enforcement.querySelectorAll('.an-hit');
  assert.equal(hits.length, 7);
  await fire(hits[2], 'mouseover');
  assert.match(readout.textContent, /Warnings 2Bans 0/);
  assert.match(hits[6].querySelector('title').textContent, new RegExp(`^${series[6].day}: Warnings 1,234,567, Bans 0`));
  await fire(membership, 'keydown', { key: 'ArrowRight' });
  assert.match(panel.querySelector('#an-membership-readout').textContent, /Joins 0Leaves 0Net so far ±0/);
  // Seven days label every day; axes use integer ticks for sparse counts.
  assert.equal(enforcement.querySelectorAll('.an-axis-day').length, 7);
  assert.deepEqual([...membership.querySelectorAll('.an-gridline text')].map((n) => n.textContent), ['0', '2', '2', '4', '4', '6', '6']);
});

test('analytics shows member coverage as a badge, never as wrapped inline text', async () => {
  const gapAt = Date.UTC(2026, 10, 23, 12);
  for (const [coverage, badge, details] of [
    ['not_started', 'not imported', {}],
    ['importing', 'partial', {}],
    ['stalled', 'stalled', { status_reason: 'No import progress', next_attempt_at: gapAt }],
    ['reconciling', 'reconciling', { reconciliation_reason: 'guild gateway unavailable', gap_at: gapAt }],
    ['uncertain', 'unverified', { reconciliation_reason: 'gateway continuity interrupted', gap_at: gapAt, status_reason: 'rate_limited' }],
    ['complete', null, {}],
  ]) {
    const { app } = harness(async () => response(analyticsSummary(30, { members: { current: 10417, banned: 0, known: 10417, coverage, ...details } })));
    app.state.config = ANALYTICS_CONFIG;
    const panel = app.tabAnalytics();
    await settle();
    assert.equal(kpiValue(panel, 'Members'), '10.4k', coverage);
    assert.equal(kpi(panel, 'Members').querySelector('.an-kpi-value').getAttribute('title'), '10,417');
    const tile = kpi(panel, 'Members');
    const badgeNode = tile.querySelector('.an-badge');
    assert.equal(badgeNode?.textContent ?? null, badge, coverage);
    const title = badgeNode?.getAttribute('title');
    if (coverage === 'stalled') assert.match(title, /No import progress.*Next attempt:/);
    if (coverage === 'reconciling') assert.match(title, /reconnected at .+Discord reported the server as unavailable/);
    if (coverage === 'uncertain') assert.match(title, /reconnected at .+Discord connection was interrupted.*rate_limited/);
    if (coverage === 'not_started') {
      assert.equal(tile.querySelector('a').textContent, 'Import');
      assert.equal(tile.querySelector('a').getAttribute('href'), `?list=members&guild=${app.state.guildId}`);
    }
    assert.doesNotMatch(tile.querySelector('.an-kpi-body').textContent, /\(/);
  }
});

test('analytics shows unavailable instead of zeros when the read fails', async () => {
  const { app } = harness(async () => { throw new Error('offline'); });
  app.state.config = ANALYTICS_CONFIG;
  const panel = app.tabAnalytics();
  await settle();
  assert.match(textOf(panel), /Trends unavailable/);
  for (const label of ['Members', 'Warnings', 'Leaves']) assert.equal(kpiValue(panel, label), '—', label);
  assert.equal([...panel.querySelectorAll('.an-panel .an-empty')].filter((n) => n.textContent === 'Unavailable').length, 6);
});

test('analytics distinguishes missing daily data from observed zeros and single days', async () => {
  const missing = harness(async () => response(analyticsSummary(30, { series: [] })));
  missing.app.state.config = ANALYTICS_CONFIG;
  const missingPanel = missing.app.tabAnalytics();
  await settle();
  for (const id of ['an-enforcement', 'an-membership']) {
    const section = missingPanel.querySelector(`[aria-labelledby="${id}"]`);
    assert.equal(section.querySelector('svg[role="img"]'), null, id);
    assert.match(section.querySelector('.an-empty').textContent, /No trend data in this range\./);
  }
  const empty = harness(async () => response(analyticsSummary(30, { series: analyticsDays(30), previous: { warns: 0, bans: 0, automod: 0, mod_actions: 0, timeouts: 0, joins: null, leaves: null }, top_rules: [], mod_action_kinds: [], moderators: [], heatmap: [], members: null })));
  empty.app.state.config = ANALYTICS_CONFIG;
  const panel = empty.app.tabAnalytics();
  await settle();
  assert.equal(kpiValue(panel, 'Members'), '—', 'missing directory is not zero');
  assert.equal(kpiValue(panel, 'Warnings'), '0');
  assert.equal(kpi(panel, 'Joins').querySelector('.an-delta'), null, 'no comparison without a recorded previous window');
  assert.equal(panel.querySelectorAll('svg .an-bar').length, 0);
  for (const id of ['an-enforcement', 'an-membership']) {
    assert.equal(panel.querySelectorAll(`[aria-labelledby="${id}"] .an-hit`).length, 30, 'zero-valued days remain charted');
  }
  assert.deepEqual([...panel.querySelectorAll('.an-panel .an-empty')].map((n) => n.textContent),
    ['No automod enforcement in this range.', 'No mod actions in this range.', 'No attributed mod actions in this range.']);
  assert.match(panel.querySelector('#an-heatmap-readout').textContent, /No enforcement actions in this range\./);
  const single = harness(async () => response(analyticsSummary(30, { series: analyticsDays(1, () => ({ warns: 2, joins: 1 })) })));
  single.app.state.config = ANALYTICS_CONFIG;
  const one = single.app.tabAnalytics();
  await settle();
  const membership = one.querySelectorAll('svg[role="img"]')[1];
  assert.equal(membership.querySelector('polyline'), null, 'one day draws a point, not a line');
  assert.equal(membership.querySelectorAll('circle').length, 1);
  assert.equal(one.querySelectorAll('svg[role="img"]')[0].querySelectorAll('.an-bar').length, 1);
  assert.doesNotMatch(one.innerHTML, /NaN|Infinity|undefined/);
});

test('analytics formats very large numbers compactly and keeps exact values in labels', () => {
  const c = chartHelpers();
  // Values from the chart context belong to another realm; compare plain copies.
  const plain = (value) => JSON.parse(JSON.stringify(value));
  assert.deepEqual([0, 7, 9999, 10000, 10417, 123456, 1234567, 2e12, -15300].map(c.formatCount),
    ['0', '7', '9,999', '10k', '10.4k', '123k', '1.2M', '2T', '−15.3k']);
  for (let n = 1; n < 1e15; n = n * 7 + 3) assert.ok(c.formatCount(n).length <= 5, `${n} -> ${c.formatCount(n)}`);
  assert.equal(c.formatExact(2e12), '2,000,000,000,000');
  assert.equal(c.formatDelta(5, null), null);
  assert.deepEqual(plain(c.formatDelta(2e6, 1e6)), { diff: 1e6, text: '+1M', exact: 'up 1,000,000', direction: 'up' });
  assert.deepEqual(plain(c.niceTicks(0)), [0, 1]);
  assert.deepEqual(plain(c.niceTicks(2)), [0, 1, 2]);
  assert.deepEqual(plain(c.niceTicks(7)), [0, 2, 4, 6, 8]);
  assert.deepEqual(plain(c.niceTicks(1e6)), [0, 250000, 500000, 750000, 1000000]);
  assert.equal(c.dayTickIndices(7).length, 7);
  assert.deepEqual(plain(c.dayTickIndices(30)), [1, 8, 15, 22, 29]);
  assert.ok(c.dayTickIndices(90).length <= 7);
  assert.deepEqual([0, 1, 5, 10].map((v) => c.heatLevel(v, 10)), [0, 1, 2, 4]);
  const html = renderToStaticMarkup(React.createElement(c.KpiTile, { label: 'Warnings', value: 2e12, delta: c.formatDelta(2e12, 0), values: [1, 2], rangeLabel: '7 days' }));
  assert.match(html, /<span class="an-kpi-value" title="2,000,000,000,000">2T<\/span>/);
  assert.match(html, /aria-label="Warnings: 2,000,000,000,000, up 2,000,000,000,000 vs previous 7 days"/);
});

test('shared tick layout keeps true positions through re-anchoring and thinning', () => {
  const { layoutTicks } = chartHelpers();
  const measureLabel = text => 8 * text.length;
  const gap = 4;
  for (const width of [54, 90, 160, 210, 360]) {
    const labels = [18, 0, 6, 12, 24].map(hour => ({ key: hour, text: `${hour}:00`, x: hour * width / 24 }));
    const placed = layoutTicks({ width, gap, measureLabel }, labels, 1);
    assert.ok(placed.some(({ key }) => key === 18), 'the priority tick is retained');
    const bounds = Array.from(placed, ({ key, text, x, anchor }) => {
      assert.equal(x, labels.find(label => label.key === key).x, `tick ${key} stays at its column at width ${width}`);
      const size = measureLabel(text);
      const left = x - size * { start: 0, middle: 0.5, end: 1 }[anchor];
      assert.ok(left >= 0 && left + size <= width, `tick ${key} fits at width ${width}`);
      return [left, left + size];
    }).sort(([a], [b]) => a - b);
    bounds.slice(1).forEach(([left], i) => assert.ok(left >= bounds[i][1] + gap, `labels do not overlap at width ${width}`));
  }
});

test('shared horizontal tick layout tries both endpoints before dropping one', () => {
  const { horizontalTicks } = chartHelpers();
  const labels = (layout, ticks) => Array.from(horizontalTicks(layout, ticks, { y: 20, axisY: 8 }), group => {
    const [mark, text] = group.props.children;
    assert.equal(mark.props.x1, text.props.x, 'the label stays at its tick');
    return [text.props.children, text.props.x, text.props.textAnchor];
  });
  const dates = [
    { key: 'start', text: 'Nov 17 12:10', shortText: 'Nov 17', x: 141, anchor: 'start' },
    { key: 'end', text: 'Nov 18 12:10', shortText: 'Nov 18', x: 241, anchor: 'end' },
  ];
  const measureLabel = text => text.length === 6 ? 93 : 161;
  assert.deepEqual(labels({ width: 250, gap: 9, measureLabel }, dates), [
    ['Nov 17', 141, 'end'], ['Nov 18', 241, 'end'],
  ], 'both compact dates fit with positive clearance at their true positions');
  assert.deepEqual(labels({ width: 550, gap: 9, measureLabel }, [{ ...dates[0], x: 20 }, { ...dates[1], x: 530 }]), [
    ['Nov 17 12:10', 20, 'start'], ['Nov 18 12:10', 530, 'end'],
  ], 'full dates keep their preferred anchors when there is room');
  assert.deepEqual(labels({ width: 160, gap: 5, measureLabel: () => 50 }, [
    { key: 'first', text: 'First', x: 0 }, { key: 'last', text: 'Last', x: 90, anchor: 'end' },
  ]), [['First', 0, 'start'], ['Last', 90, 'middle']], 'an alternate anchor for the last label makes room for both');
});

test('workspace survives a fresh JS context and keeps snowflakes exact', () => {
  const first = harness();
  first.app.state.guildId = first.app.state.guilds[1].id;
  first.app.state.tab = 'settings';
  first.app.persistWorkspace();
  const second = harness(undefined, first.storage);
  second.app.restoreWorkspace();
  assert.equal(second.app.state.guildId, '987654321098765433');
  assert.equal(second.app.state.tab, 'settings');
});

test('sign-in restores a non-list workspace link using the authorized guild', async () => {
  const linked = harness();
  const { me, guilds } = linked.app.state;
  linked.location.search = `?tab=settings&guild=${guilds[1].id}&return_to=//other.test`;
  linked.app.handleAuthLoss({ status: 401 });
  await settle();
  const login = linked.document.getElementById('login-link');
  assert.equal(login.getAttribute('href'), '/login');
  login.addEventListener('click', event => event.preventDefault());
  await fire(login, 'click');
  const returning = harness(undefined, new Map(), linked.session);
  Object.assign(returning.app.state, { me, guilds });
  returning.app.restoreWorkspace();
  assert.equal(returning.app.state.tab, 'settings');
  assert.equal(returning.app.state.guildId, guilds[1].id);
  assert.equal(returning.location.search, `?tab=settings&guild=${guilds[1].id}`);
  assert.equal(linked.session.size, 0);
});

test('account-wide approvals restore with a selected unenrolled server', () => {
  const before = harness(async () => response({ requests: [] }));
  const { me, guilds } = before.app.state;
  const selected = guilds[1];
  selected.enrolled = false;
  Object.assign(me, { is_system_admin: true, can_enroll_server: true });
  before.location.search = `?tab=server-enrollment&guild=${selected.id}`;
  before.app.restoreWorkspace();
  assert.equal(before.app.state.tab, 'server-enrollment');
  before.app.navigate('server-approvals');
  assert.equal(new URLSearchParams(before.location.search).get('guild'), selected.id);

  const restored = harness(async () => response({ requests: [] }));
  Object.assign(restored.app.state, { me, guilds });
  restored.location.search = before.location.search;
  restored.app.restoreWorkspace();
  assert.equal(restored.app.state.tab, 'server-approvals');
  assert.equal(restored.app.state.guildId, selected.id);
});

test('cases is a valid navigation and restored workspace tab', () => {
  const first = harness();
  first.app.state.config = null;
  first.app.navigate('cases');
  assert.equal(first.app.state.tab, 'cases');
  first.app.persistWorkspace();

  const second = harness(undefined, first.storage);
  second.app.restoreWorkspace();
  assert.equal(second.app.state.tab, 'cases');
});

test('template help describes bounded delete snippets without claiming history', () => {
  const { app } = harness();
  app.state.config = { templates: [] };
  const panel = app.tabTemplates();
  const notes = panel.querySelector('.reference-panel .template-rendering-notes');
  assert.equal(notes.querySelector('summary').textContent, 'How rendering works');
  assert.equal(notes.open, false);
  const text = textOf(notes);
  assert.match(text, /only include the old message text if the bot saw the original message/);
  assert.match(text, /doesn't keep message history or look old messages up in Discord/);
  assert.match(text, /Times are shown in UTC/);
  assert.match(text, /Your own text replaces those fields/);
  assert.doesNotMatch(textOf(panel), /deleted content are not retained/);
});

test('template variable help lists each variable with its meaning and an example, grouped', () => {
  const { app } = harness();
  app.state.config = { templates: [] };
  const reference = app.tabTemplates().querySelector('.reference-panel');
  const groups = [...reference.querySelectorAll('.template-variable-group h3')].map(el => el.textContent);
  assert.deepEqual(groups, ['Who, where and when', 'Messages', 'Moderation', 'Automod cleanup', 'Roles', 'Threads', 'Member details']);
  const rows = new Map([...reference.querySelectorAll('.template-variable-group tbody tr')]
    .map(tr => [...tr.querySelectorAll('td')].map(td => td.textContent))
    .map(([name, meaning, example]) => [name, { meaning, example }]));
  assert.deepEqual(rows.get('{account_age}'), { meaning: 'How old the account is', example: '1w 1d' });
  assert.deepEqual(rows.get('{time}'), { meaning: 'When it happened, in UTC', example: 'Nov 09, 2026 • 22:35:54 UTC' });
  for (const name of ['user', 'guild', 'channel', 'time', 'message_url', 'after', 'attachments', 'content', 'mention', 'user_id', 'actor', 'reason', 'rule', 'action', 'count', 'duration', 'added', 'removed', 'role', 'role_id', 'role_name', 'detail', 'before_global', 'after_global', 'thread', 'thread_id', 'thread_name', 'notice', 'archived', 'locked', 'auto_archive', 'invitable', 'message_id']) {
    const row = rows.get(`{${name}}`);
    assert.ok(row?.meaning && row.example, `{${name}} has a meaning and an example`);
  }
  const firstGroup = [...reference.querySelectorAll('.template-variable-group')][0];
  for (const name of ['{user}', '{guild}', '{channel}', '{time}']) assert.ok(textOf(firstGroup).includes(name), `first group lists ${name}`);
  assert.match(textOf(reference), /A variable marked \? isn't always filled in; point at it to see what shows instead\./);
});

test('template keystrokes update the edited field and its preview without rendering unrelated fields or the sidebar', async () => {
  const { app, document, measureDraftRenders } = harness();
  const counts = measureDraftRenders();
  app.state.config = { templates: [
    { event: 'member_join', effective: 'Saved join' },
    { event: 'member_leave', effective: 'Saved leave' },
  ] };
  app.state.tab = 'templates';
  app.renderTab();
  const fields = [...document.querySelectorAll('.template-card textarea')];
  assert.equal(fields.length, 2);
  const [edited, unrelated] = fields;
  const status = document.getElementById('workspace-status');
  edited.focus();
  const type = async (value) => {
    edited.value = value;
    await fire(edited, 'input');
    assert.equal(edited.value, value);
    assert.equal(document.activeElement, edited);
    assert.equal(document.querySelector('.template-card .log-embed-description').textContent, value);
  };
  await type('Draft');
  assert.equal(app.isDirty(), true);
  assert.equal(status.textContent, 'Unsaved changes');

  const observed = ['template:member_join:text', 'template:member_leave:text', 'template:member_join:scope', 'sidebar'];
  for (const key of observed) assert.ok(counts.get(key), `${key} is mounted and counted`);
  const before = new Map(counts);
  for (const value of ['Draft a', 'Draft ab', 'Draft abc']) await type(value);
  assert.equal(unrelated.value, 'Saved leave');
  assert.deepEqual(observed.map(key => counts.get(key) - before.get(key)), [3, 0, 0, 0], 'renders of the edited text, other text, save scope, and sidebar');

  await type('Saved join');
  assert.equal(app.isDirty(), false);
  assert.equal(status.textContent, 'Changes saved with each action');
  edited.blur();
});

test('restoring a multiline template clears its draft with browser-normalized newlines', async () => {
  const { app, document } = harness();
  const saved = 'first\r\n{user}\rlast';
  app.state.config = { templates: [{ event: 'member_join', effective: saved }] };
  app.state.tab = 'templates';
  app.renderTab();
  const textarea = document.querySelector('.template-card textarea');
  const baseline = textarea.value;
  assert.equal(baseline, 'first\n{user}\nlast');

  for (const restore of ['typing', 'variable']) {
    textarea.value = 'first\nx\nlast';
    await fire(textarea, 'input');
    assert.equal(app.isDirty(), true, restore);
    if (restore === 'typing') {
      textarea.value = baseline;
      await fire(textarea, 'input');
    } else {
      textarea.setSelectionRange('first\n'.length, 'first\nx'.length);
      const user = [...document.querySelectorAll('.template-var-chip')].find(chip => chip.textContent === '{user}');
      await fire(user, 'click');
    }
    assert.equal(textarea.value, baseline, restore);
    assert.equal(app.isDirty(), false, restore);
    assert.equal(app.state.config.templates[0].effective, saved, restore);
  }
});

test('each template editor offers only its event variables, matching the shipped templates', () => {
  // Shipped templates as served by the API test template_preview_cases_match_the_bot_renderer.
  const golden = JSON.parse(fs.readFileSync(new URL('../crates/api/src/web/template_preview_cases.json', import.meta.url), 'utf8'));
  const shipped = golden.cases.filter(c => / default$/.test(c.name)).map(c => [c.name.replace(/ default$/, ''), c.record.shipped]);
  assert.equal(shipped.length, 26);
  const { app, document } = harness();
  app.state.config = { templates: shipped.map(([event, text]) => ({ event, effective: text, shipped: text })) };
  app.tabTemplates();
  const cards = [...document.querySelectorAll('.template-card')];
  assert.equal(cards.length, shipped.length);
  shipped.forEach(([event, text], index) => {
    const chips = [...cards[index].querySelectorAll('.template-var-chip')];
    const names = chips.map(chip => chip.textContent.replace(/\?$/, ''));
    for (const used of new Set(text.match(/\{[a-z_]+\}/g))) assert.ok(names.includes(used), `${event} offers ${used}`);
    for (const universal of ['{guild}', '{time}', '{emoji}']) assert.ok(names.includes(universal), `${event} offers ${universal}`);
    for (const chip of chips.filter(chip => chip.classList.contains('template-var-optional'))) {
      assert.match(chip.title, /Not always filled in: \S/, `${event} ${chip.textContent} says what shows instead`);
    }
  });
  const chipsFor = event => [...cards[shipped.findIndex(([name]) => name === event)].querySelectorAll('.template-var-chip')];
  const chipFor = (event, name) => chipsFor(event).find(chip => chip.textContent.replace(/\?$/, '') === name);
  const join = chipsFor('member_join').map(chip => chip.textContent);
  assert.ok(join.includes('{account_age}'));
  for (const other of ['{message_url}', '{content}', '{actor}', '{thread}', '{role}']) assert.ok(!join.includes(other), `member_join does not offer ${other}`);
  // Values the bot can leave empty, "unavailable" or as typed, per event (crates/bot producers).
  const conditional = {
    member_join: ['joined'], member_leave: ['joined', 'duration'],
    member_ban: ['actor', 'actor_id', 'reason'], member_unban: ['actor', 'actor_id', 'reason'], member_kick: ['reason'],
    message_edit: ['mention', 'before', 'after', 'attachments'], message_delete: ['mention', 'content', 'attachments'],
    automod: ['channel', 'content'], timeout_add: ['actor'], timeout_remove: ['actor'], plan_executed: ['content'],
    role_change: ['role_name'], thread_create: ['mention', 'channel'],
    thread_update: ['channel', 'before', 'archived', 'locked', 'auto_archive', 'invitable'], thread_delete: ['channel', 'thread_name'],
    automod_delete: ['mention', 'content', 'attachments'], member_rejoin: ['cases', 'notice'],
  };
  for (const [event] of shipped) {
    const marked = chipsFor(event).filter(chip => chip.classList.contains('template-var-optional')).map(chip => chip.textContent.replace(/^\{(.*)\}\?$/, '$1'));
    assert.deepEqual(marked.sort(), [...(conditional[event] || [])].sort(), `${event} marks exactly its conditional variables`);
  }
  // Ban/unban attribution comes from the audit log; timeouts and kicks never look it up.
  assert.match(chipFor('member_ban', '{actor}').title, /“unavailable”.*audit log.*View Audit Log/);
  assert.match(chipFor('member_unban', '{reason}').title, /“No reason provided”/);
  for (const event of ['timeout_add', 'timeout_remove']) {
    assert.match(chipFor(event, '{actor}').title, /bot command.*stays as typed/);
    assert.doesNotMatch(chipFor(event, '{actor}').title, /audit/i);
  }
  assert.ok(!chipFor('member_kick', '{actor}').classList.contains('template-var-optional'));
  assert.doesNotMatch(chipFor('member_kick', '{reason}').title, /audit/i);
  // A shared name gets its own event's explanation.
  assert.match(chipFor('message_delete', '{content}').title, /bot didn't see the original message/);
  assert.match(chipFor('plan_executed', '{content}').title, /Empty when none of the command's steps sent a reply/);
  assert.match(chipFor('thread_update', '{before}').title, /thread's name/);
  assert.doesNotMatch(chipFor('thread_update', '{before}').title.split('Not always filled in: ')[1], /message/);
  assert.match(chipFor('message_edit', '{after}').title, /“not supplied in this update”/);
  assert.match(chipFor('member_rejoin', '{cases}').title, /Empty when/);
});

test('Automod Delete template chips and preview match the documented cleanup summary variables', async () => {
  const docs = fs.readFileSync(new URL('../docs/LOGGING-DATA.md', import.meta.url), 'utf8');
  const bot = fs.readFileSync(new URL('../crates/bot/src/logging/cleanup_incident.rs', import.meta.url), 'utf8');
  const summary = bot.slice(bot.indexOf('fn summary_vars('), bot.indexOf('pub(crate) async fn flush('));
  const keys = [...new Set([...summary.matchAll(/"(cleanup_[a-z_]+)"/g)].map(([, name]) => name))].sort();
  const documented = [...new Set([...docs.matchAll(/\{(cleanup_[a-z_]+)\}/g)].map(([, name]) => name))].sort();
  assert.ok(keys.length > 0, 'the bot summary exposes grouped variables');
  assert.deepEqual(documented, keys, 'documentation matches the bot summary');
  const shared = fs.readFileSync(new URL('../src/templates.rs', import.meta.url), 'utf8');
  const definition = shared.split('pub const AUTOMOD_CLEANUP_VARIABLES')[1].split('];')[0];
  const optIn = [...definition.matchAll(/"(cleanup_[a-z_]+)"/g)].map(([, name]) => name);
  assert.deepEqual([...optIn].sort(), keys, 'the shared opt-in list matches the bot summary');

  const template = [...keys.map(name => `{${name}}`), '{message_url}'].join(' · ');
  const h = harness();
  h.app.state.config = { templates: [
    { event: 'automod_delete', effective: template, cleanup_variables: optIn },
    { event: 'message_delete', effective: '{message_url}' },
  ] };
  const panel = h.app.tabTemplates();
  const [automod, ordinary] = panel.querySelectorAll('.template-card');
  const groupedChips = (card) => [...card.querySelectorAll('.template-var-chip')]
    .map(chip => chip.textContent.match(/^\{(cleanup_[a-z_]+)\}/)?.[1]).filter(Boolean).sort();
  assert.deepEqual(groupedChips(automod), keys);
  assert.deepEqual(groupedChips(ordinary), []);
  const preview = automod.querySelector('.log-embed-description').textContent;
  for (const name of keys) {
    const row = [...panel.querySelectorAll('.template-variable-group tbody tr')]
      .find(candidate => candidate.firstChild.textContent === `{${name}}`);
    assert.ok(row?.children[1].textContent && row.children[2].textContent, `${name} has help and a sample`);
    assert.ok(preview.includes(row.children[2].textContent), `${name} renders that sample`);
  }
  assert.doesNotMatch(preview, /\{cleanup_/);
  assert.match(preview, /unavailable for grouped cleanup/);
  const total = [...automod.querySelectorAll('.template-var-chip')].find(chip => chip.textContent === '{cleanup_total}');
  const input = automod.querySelector('textarea');
  input.setSelectionRange(0, 0);
  await fire(total, 'click');
  assert.equal(input.value, '{cleanup_total}' + template);
});

test('a cleanup sample chip preserves custom wording in preview and saves without a total chip', async () => {
  const event = 'automod_delete';
  const original = 'I removed {message_url}. Sample: ';
  let saved;
  const config = () => ({ enrollment_id: 'e', templates: [
    { event, effective: saved ?? original, cleanup_variables: ['cleanup_sample'] },
  ] });
  const h = harness(async (url, options) => {
    if (options.method === 'PUT' && url.endsWith('/templates/automod_delete')) {
      saved = JSON.parse(options.body).template;
    }
    return response(url.endsWith('/config') ? config() : {});
  });
  h.app.state.config = config();
  h.app.navigate('templates');
  const input = () => h.document.querySelector('.template-card textarea');
  const preview = () => h.document.querySelector('.log-embed-description').textContent;
  assert.doesNotMatch(preview(), /unavailable for grouped cleanup/);
  const sample = [...h.document.querySelectorAll('.template-var-chip')]
    .find(chip => chip.textContent === '{cleanup_sample}');
  input().setSelectionRange(original.length, original.length);
  await fire(sample, 'click');
  assert.equal(input().value, original + '{cleanup_sample}');
  assert.match(h.document.querySelector('.template-preview').textContent, /Grouped cleanup preview/);
  assert.equal(preview(), 'I removed unavailable for grouped cleanup. Sample: Repeated image caption');
  const save = [...h.document.querySelectorAll('.template-card button')]
    .find(button => button.textContent === 'Save');
  await fire(save, 'click');
  assert.equal(saved, original + '{cleanup_sample}');
  assert.match(preview(), /I removed unavailable for grouped cleanup/);
});

test('a variable chip inserts at the cursor as an unsaved edit that previews and saves', async () => {
  let saved;
  const h = harness(async (url, options) => {
    if (options.method === 'PUT' && url.endsWith('/templates/member_join')) saved = JSON.parse(options.body).template;
    return response(url.endsWith('/config') ? { enrollment_id: 'e', templates: [{ event: 'member_join', effective: saved ?? 'Hi {user}!' }] } : {});
  });
  h.app.state.config = { enrollment_id: 'e', templates: [{ event: 'member_join', effective: 'Hi {user}!' }] };
  h.app.navigate('templates');
  const input = () => h.document.querySelector('.template-card textarea');
  const chip = name => [...h.document.querySelectorAll('.template-var-chip')].find(node => node.textContent === name);
  const insert = async (name, expected, caret) => {
    assert.ok(chip(name), `member_join offers ${name}`);
    await fire(chip(name), 'click');
    assert.equal(input().value, expected);
    // The caret stays right after the variable once the new text has rendered.
    assert.equal(h.document.activeElement, input());
    assert.deepEqual([input().selectionStart, input().selectionEnd], [caret, caret], `caret after ${name}`);
  };
  input().setSelectionRange(3, 3);
  await insert('{account_age}', 'Hi {account_age}{user}!', 16);
  // A second click without moving the caret continues from there.
  await insert('{username}', 'Hi {account_age}{username}{user}!', 26);
  // A selection is replaced, keeping the text after it.
  input().setSelectionRange(16, 26);
  await insert('{user_id}', 'Hi {account_age}{user_id}{user}!', 25);
  assert.equal(h.app.isDirty(), true);
  assert.equal(h.document.querySelector('.log-embed-description').textContent, 'Hi 1w 1d123456789012345678Alice!');
  await fire(findNode(h.document.querySelector('.template-card'), n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  assert.equal(saved, 'Hi {account_age}{user_id}{user}!');
});

test('workspace validates membership, tab, user identity and malformed storage', () => {
  const { app, storage } = harness();
  storage.set(app.workspaceKey(), JSON.stringify({ guildId: '0', tab: 'bogus' }));
  app.restoreWorkspace();
  assert.equal(app.state.guildId, app.state.guilds[0].id);
  assert.equal(app.state.tab, 'dashboard');
  app.state.guildId = app.state.guilds[1].id;
  app.persistWorkspace();
  app.state.me.user.id = 'someone-else';
  app.restoreWorkspace();
  assert.equal(app.state.guildId, app.state.guilds[0].id);
  storage.set(app.workspaceKey(), '{');
  assert.doesNotThrow(() => app.restoreWorkspace());
  app.state.guilds = [];
  app.restoreWorkspace();
  assert.equal(app.state.guildId, null);
});

test('blocked browser storage does not block navigation or restoration', () => {
  const { app } = harness(undefined, { get() { throw new Error('blocked'); }, set() { throw new Error('blocked'); } });
  assert.doesNotThrow(() => app.restoreWorkspace());
  assert.doesNotThrow(() => app.persistWorkspace());
  assert.equal(app.state.guildId, app.state.guilds[0].id);
});

test('saved Members tab restores for the selected guild', () => {
  const { app, storage } = harness();
  const guildId = app.state.guilds[1].id;
  storage.set(app.workspaceKey(), JSON.stringify({ guildId, tab: 'members' }));
  app.restoreWorkspace();
  assert.equal(app.state.guildId, guildId);
  assert.equal(app.state.tab, 'members');
});

const flushMembers = settle;
function memberTimers() {
  const active = new Map();
  let next = 0;
  return { active, setTimeout(fn, delay) { const id = ++next; active.set(id, { fn, delay }); return id; }, clearTimeout(id) { active.delete(id); } };
}
function memberView(h) {
  h.app.state.config = { enrollment_id: 'membership' };
  h.app.state.tab = 'members';
  return h.app.tabMembers();
}
const memberImport = (panel) => findNode(panel, n => n.getAttribute?.('aria-label') === 'Member import status');
const memberImportStatus = (panel) => findNode(memberImport(panel), n => n.getAttribute?.('role') === 'status');
const memberCoverage = (panel) => findNode(panel, n => n.id === 'member-coverage-notice');
// A visible filter label must name its control through the DOM association.
function memberLabelled(panel, text) {
  const label = findNode(panel, n => n.localName === 'label' && n.firstChild?.textContent === text);
  assert(label, `missing visible label ${text}`);
  const control = label.control;
  assert(control, `label ${text} is not associated with a control`);
  assert.equal(control.getAttribute('aria-labelledby')?.split(' ').includes(label.id) || control.labels?.[0] === label, true);
  return control;
}

for (const completed of [false, true]) test(`Members reads status after success before releasing controls (${completed ? 'already completed' : 'pause applied'})`, async () => {
  const requests = [];
  const timers = memberTimers();
  const h = harness((url, opts) => new Promise(resolve => requests.push({ url, opts, resolve })), new Map(), new Map(), undefined, timers);
  const panel = memberView(h);
  const syncReads = () => requests.filter(r => r.url.endsWith('/member-sync'));
  syncReads()[0].resolve(response({ run_id: 'run', status: 'running', phase: 'members', progress_revision: 10 }));
  requests.find(r => r.url.includes('/members?')).resolve(response({ members: [] }));
  await flushMembers();
  const click = fire(findNode(panel, n => n.localName === 'button' && n.textContent === 'Pause'), 'click', {});
  requests.find(r => r.url.endsWith('/member-sync/actions')).resolve(response(queuedAction('pending')));
  await click;
  // This primary read began before the worker completed; its old status is legitimate.
  syncReads()[1].resolve(response({ run_id: 'run', status: 'running', phase: 'members', progress_revision: 10 }));
  await flushMembers();
  requests.find(r => r.url === `/api/guilds/${h.app.state.guildId}/actions`).resolve(response([{ ...queuedAction('succeeded'), outcome: completed ? 'member_sync_already_completed' : 'member_sync_updated' }]));
  await flushMembers();
  assert.equal(syncReads().length, 3, 'success must issue a fresh status request');
  assert.match(textOf(panel), /Waiting for the import status to reflect it/);
  assert.equal(findNode(panel, n => n.localName === 'button' && n.textContent === 'Pause').disabled, true);
  assert.equal([...timers.active.values()].filter(t => t.delay === 10000).length, 0, 'the causal status read is already in flight; no parallel poll');
  // A completed-import no-op succeeds without incrementing progress_revision.
  syncReads()[2].resolve(response({ run_id: 'run', status: completed ? 'complete' : 'paused', phase: completed ? 'complete' : 'members', progress_revision: completed ? 10 : 11 }));
  await flushMembers();
  assert.doesNotMatch(textOf(panel), /Waiting for the import status to reflect it/);
  assert.equal(textOf(memberImportStatus(panel)), completed ? 'Initial member import complete' : 'PausedInitial member import · Stage: Members');
  assert.equal([...timers.active.values()].filter(t => t.delay === 10000).length, 0);
  for (const request of requests) assert.equal(request.opts.headers['x-jmodguard-enrollment'], 'membership');
});

for (const code of ['member_sync_missing_job', 'member_sync_invalid_operation']) test(`Members shows ${code} inline and refreshes rejected controls`, async () => {
  const calls = [];
  const message = code === 'member_sync_missing_job' ? 'Import job is unavailable.' : 'This control is no longer available.';
  const h = harness(async (url, opts) => {
    calls.push({ url, opts });
    if (url.endsWith('/member-sync/actions')) return { ok: false, status: 409, headers: { get: () => null }, text: async () => JSON.stringify({ code, error: message }) };
    if (url.endsWith('/member-sync')) return response(calls.some(c => c.url.endsWith('/member-sync/actions'))
      ? { run_id: code === 'member_sync_missing_job' ? null : 'run', status: code === 'member_sync_missing_job' ? 'needs_attention' : 'paused' }
      : { run_id: 'run', status: 'running', phase: 'members' });
    return response({ members: [] });
  });
  const panel = memberView(h);
  await flushMembers();
  await fire(findNode(panel, n => n.localName === 'button' && n.textContent === 'Pause'), 'click', {});
  await flushMembers();
  assert.ok(textOf(panel).includes(message), `expected panel text to include: ${message}`);
  assert.equal(findNode(panel, n => n.localName === 'button' && n.textContent === 'Pause'), null, 'the refreshed state no longer offers Pause');
  assert.equal(calls.filter(c => c.url.endsWith('/member-sync')).length, 2);
  assert.equal(calls.filter(c => c.url.endsWith('/member-sync/actions')).length, 1);
  assert.equal(h.session.size, 1, 'denial must preserve the submitted request identity');
});

for (const route of ['same guild', 'late callback', 'cancelled navigation']) test(`Members case handoff: ${route}`, async () => {
  const calls = [];
  const h = harness(async url => {
    calls.push(url);
    if (url.endsWith('/member-sync')) return response({ status: 'complete' });
    if (url.includes('/members?')) return response({ members: [{ user_id: '7' }] });
    if (url.includes('/members/7/history')) return response({ entries: [{ kind: 'ban', case_id: CASE_ID }] });
    return response({ cases: [], history: [] });
  }, new Map(), new Map(), () => false);
  const panel = memberView(h);
  const originalGuild = h.app.state.guildId;
  await flushMembers();
  await fire(findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === 'View history'), 'click', {});
  await flushMembers();
  const jump = findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === `Open case ${CASE_ID}`);
  if (route === 'late callback') h.app.state.guildId = h.app.state.guilds[1].id;
  if (route === 'cancelled navigation') h.app.markDirty();
  await fire(jump, 'click', {});
  await flushMembers();
  if (route === 'same guild') {
    assert.ok(calls.includes(`/api/guilds/${originalGuild}/cases/${CASE_ID}`));
    assert.equal(h.app.state.tab, 'cases');
    assert.ok(h.document.querySelector('.case-view'), 'the handoff opens the case file dialog');
    assert.equal(new URLSearchParams(h.location.search).get('case'), CASE_ID, 'the opened case has a shareable URL');
    await fire(iconAction(caseDialog(h), 'Close case'), 'click');
    await fire(h.document.querySelector('#content thead button'), 'click');
    const linked = new URLSearchParams(h.location.search);
    assert.equal(linked.get('list'), 'cases');
    assert.equal(linked.get('guild'), originalGuild);
    assert.equal(linked.get('sort'), 'case');
    assert.equal(linked.has('case'), false, 'sorting after dismissal keeps the list URL');
    h.app.navigate('members');
    assert.equal(new URLSearchParams(h.location.search).has('case'), false, 'the case link stays in Cases');
  } else {
    h.app.state.guildId = h.app.state.guilds[1].id;
    h.app.tabCases();
    await flushMembers();
    assert.equal(calls.filter(url => url.includes(`/cases/${CASE_ID}`)).length, 0, 'old case intent must not follow a changed/cancelled view');
  }
});

test('Members empty copy follows status completion without refetching the directory', async () => {
  const timers = memberTimers();
  const calls = [];
  let sync = { run_id: 'run', status: 'running', phase: 'members', progress_revision: 1 };
  const h = harness(async url => { calls.push(url); return response(url.endsWith('/member-sync') ? sync : { members: [] }); }, new Map(), new Map(), undefined, timers);
  const panel = memberView(h);
  await flushMembers();
  const membersBody = () => [...panel.querySelectorAll('tbody')].at(-1);
  assert.match(textOf(membersBody()), /Import may still be incomplete/);
  const [id, poll] = [...timers.active].find(([, timer]) => timer.delay === 10000);
  timers.active.delete(id);
  sync = { run_id: 'run', status: 'complete', phase: 'complete', progress_revision: 2 };
  h.advanceTime(poll.delay);
  await poll.fn();
  await settle();
  assert.equal(textOf(memberImportStatus(panel)), 'Initial member import complete');
  assert.equal(textOf(memberCoverage(panel)), 'Member list: up to date');
  assert.equal(textOf(membersBody()), 'No members match these filters.');
  assert.equal(calls.filter(url => url.includes('/members?')).length, 1);
});

test('Members uses saved identity, keeps large IDs exact and labels partial import', async () => {
  const calls = [];
  const h = harness(async (url, opts) => {
    calls.push({ url, opts });
    if (url.endsWith('/member-sync')) return response({ status: 'running', phase: 'members', run_id: 'one', progress_revision: 2, processed: 42, total_estimate: 100, percent: 42, as_of: 1790000000000 });
    return response({ members: [{ user_id: '9007199254740993', display_name: 'Test Member 1', username: 'test-member-1', is_current: true, is_banned: false, ever_banned: false, joined_at_ms: null }], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  assert.match(textOf(panel), /Test Member 1/);
  assert.match(textOf(panel), /9007199254740993/);
  assert.match(textOf(panel), /Member list: partial/);
  assert.equal(memberCoverage(panel).querySelector('.badge').textContent, 'partial');
  // The explanation is reachable from the keyboard, not only by hovering the badge.
  const trigger = memberCoverage(panel).querySelector('.tooltip-trigger');
  assert.ok(trigger, 'expected an info button beside the partial badge');
  assert.equal(trigger.tagName, 'BUTTON');
  assert.notEqual(trigger.tabIndex, -1, 'keyboard focusable');
  assert.equal(trigger.getAttribute('aria-describedby'), null);
  const tip = await openTooltip(trigger);
  assert.equal(tip.textContent, 'Results stay partial until the import finishes. Older join or ban dates may be missing.');
  // Opening the explanation must not re-announce the status line.
  assert.equal(trigger.closest('[aria-live]')?.getAttribute('aria-live'), 'off');
  assert.match(textOf(panel), /Unknown/);
  assert.equal(calls.length, 2);
  assert(calls.every(call => call.opts.method === 'POST' && call.opts.headers['x-jmodguard-enrollment'] === 'member-enrollment'));
});

test('Members separates current ban reason from an unresolved Gateway action', async () => {
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) return response({ status: 'complete', phase: 'complete', progress_revision: 3, initial_completed_at: 1790000000000 });
    if (url.includes('/history')) return response({ entries: [{ kind: 'ban', occurred_at_ms: 1790000000000, source_kind: 'gateway_observation_unlinked', case_id: 'case-1' }], next_cursor: null });
    return response({ members: [{ user_id: '10002', display_name: 'Test Member 1', is_current: false, is_banned: true, ever_banned: true, current_ban_reason: 'Current rule' }], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  assert.match(textOf(panel), /Current reason: Current rule/);
  fire(findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === 'View history'), 'click');
  await settle();
  assert.match(textOf(panel), /Gateway observation; action time unconfirmed/);
  assert.match(textOf(panel), /Case case-1/);
});

test('Members renders a dated unresolved Discord audit entry, then its exact case link', async () => {
  let linked = false;
  const reason = '<img src=x onerror=alert(1)>';
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) return response({ status: 'complete', phase: 'complete', progress_revision: 3, initial_completed_at: 1790000000000 });
    if (url.includes('/history')) return response({ entries: [linked
      ? { kind: 'ban', occurred_at_ms: 1790000000000, source_kind: 'application_audit_linked', case_id: 'case-linked', observation_id: null, moderator_id: '42', reason, outcome: 'succeeded' }
      : { kind: 'ban', occurred_at_ms: 1790000000000, source_kind: 'discord_audit_unresolved', case_id: null, observation_id: '123456789012345678', moderator_id: '42', reason, outcome: 'succeeded' }], next_cursor: null });
    return response({ members: [{ user_id: '10002', display_name: 'Test Member 1', is_current: false, is_banned: false, ever_banned: true }], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  const historyButton = findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === 'View history');
  fire(historyButton, 'click');
  await settle();
  assert.match(textOf(panel), /Ban audit entry · /);
  assert.doesNotMatch(textOf(panel), /Ban audit entry · Unknown/);
  assert.match(textOf(panel), /Confirmed Discord audit action; local case association unresolved/);
  assert.match(textOf(panel), /Audit entry 123456789012345678/);
  assert.match(textOf(panel), /moderator 42/);
  assert.match(textOf(panel), /<img src=x onerror=alert\(1\)>/);
  assert.equal(findNode(panel, n => n.localName === 'button' && /^(Open case|Case )/.test(n.getAttribute('aria-label') || textOf(n))), null);
  assert.equal(findNode(panel, n => n.localName === 'img'), null, 'audit reason is text, not markup');

  linked = true;
  fire(historyButton, 'click');
  await settle();
  assert.doesNotMatch(textOf(panel), /local case association unresolved/);
  assert.doesNotMatch(textOf(panel), /Audit entry 123456789012345678/);
  assert.match(textOf(panel), /Bot action linked to Discord audit/);
  assert.match(textOf(panel), /Case case-linked/);
});

test('Members labels verified state changes with unknown event time and separate check time', async () => {
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) return response({ status: 'complete', phase: 'complete', progress_revision: 3, initial_completed_at: 1790000000000, reconciliation_needed: true, audit_recovery_status: 'waiting', audit_recovery_phase: 'unban', audit_recovery_processed: 3, audit_recovery_reason: 'rate_limited', audit_recovery_next_attempt_at: 1790000000000, audit_recovery_last_progress_at: 1789999990000 });
    if (url.includes('/history')) return response({ entries: [
      { kind: 'member_state_observation', occurred_at_ms: null, observed_at_ms: 1790000000000, source_kind: 'state_reconciliation', case_id: null },
      { kind: 'ban_absent_state_observation', occurred_at_ms: null, observed_at_ms: 1790000000000, source_kind: 'state_reconciliation', case_id: null },
      { kind: 'ban_present_state_observation', occurred_at_ms: null, observed_at_ms: 1790000000000, source_kind: 'state_reconciliation', case_id: null },
      { kind: 'membership_state_observation', occurred_at_ms: null, observed_at_ms: 1790000000000, source_kind: 'state_reconciliation', case_id: null },
    ], next_cursor: null });
    return response({ members: [{ user_id: '10002', display_name: 'Test Member 1', is_current: false, is_banned: false, ever_banned: true }], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  fire(findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === 'View history'), 'click');
  await settle();
  assert.match(textOf(panel), /Membership absence · Unknown/);
  assert.match(textOf(panel), /Membership state check · Unknown/);
  assert.match(textOf(panel), /Ban absent \(time unknown\) · Unknown/);
  assert.match(textOf(panel), /Ban present \(time unknown\) · Unknown/);
  assert.doesNotMatch(textOf(panel), /Ban present \(time unknown\) · \d{4}/);
  assert.match(textOf(panel), /Checked /);
  assert.match(textOf(panel), /Bounded audit recovery: Unban actions · waiting · 3 entries checked · rate_limited/);
  assert.match(textOf(panel), /Audit recovery next attempt:/);
  assert.match(textOf(panel), /Audit recovery last progressed:/);
  assert.doesNotMatch(textOf(panel), /Case /);
});

test('Members keeps polling audit-only recovery while visible and stops when it completes or hides', async () => {
  let statusReads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) {
      statusReads++;
      return response({ status: 'complete', phase: 'complete', progress_revision: 7, initial_completed_at: 1790000000000,
        audit_recovery_status: statusReads < 3 ? 'waiting' : 'complete', audit_recovery_phase: 'ban' });
    }
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  h.app.tabMembers();
  await settle();
  assert.equal(statusReads, 1);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 1);
  h.document.visibilityState = 'hidden';
  h.documentListeners.get('visibilitychange')();
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 0);
  h.document.visibilityState = 'visible';
  h.documentListeners.get('visibilitychange')();
  await settle();
  assert.equal(statusReads, 1, 'visibility must preserve the pending deadline');
  await runMemberPoll(h);
  assert.equal(statusReads, 2);
  await runMemberPoll(h, 20000);
  assert.equal(statusReads, 3);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 0);
});

test('Members follows a succeeded Resume receipt with a fresh primary status read', async () => {
  const guildId = '987654321098765432';
  const action = { id: 'sync-action-1', guild_id: guildId, actor_id: '123456789012345678', enrollment_id: 'member-enrollment', state: 'pending' };
  const statuses = [
    { status: 'paused', progress_revision: 5 },
    { status: 'paused', progress_revision: 5 },
    { status: 'queued', progress_revision: 6 },
    { status: 'complete', progress_revision: 7 },
  ];
  let statusReads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync/actions')) return response(action);
    if (url.endsWith('/member-sync')) return response({ phase: 'members', run_id: 'initial-1', initial_completed_at: null, ...statuses[statusReads++] });
    if (url.endsWith('/actions')) return response([action]);
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  assert.equal(statusReads, 1);
  await fire(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Resume'), 'click');
  await settle();
  assert.match(textOf(panel), /Resume requested · bot action pending/);
  assert.equal(statusReads, 2);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 1);
  action.state = 'succeeded';
  await runMemberPoll(h);
  assert.equal(statusReads, 4);
  assert.doesNotMatch(textOf(panel), /Resume requested/);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 0);
});

test('Members clears a Pause that lands after the import already completed', async () => {
  const guildId = '987654321098765432';
  const action = { id: 'sync-action-pause-late', guild_id: guildId, actor_id: '123456789012345678', enrollment_id: 'member-enrollment', state: 'pending' };
  let statusReads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync/actions')) return response(action);
    if (url.endsWith('/member-sync')) {
      statusReads++;
      return response(statusReads === 1
        ? { status: 'running', phase: 'members', run_id: 'initial-1', progress_revision: 4 }
        : { status: 'complete', phase: 'complete', run_id: 'initial-1', progress_revision: 4, initial_completed_at: 1790000000000 });
    }
    if (url.endsWith('/actions')) return response([{ ...action, outcome: 'member_sync_already_completed' }]);
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  await fire(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Pause'), 'click');
  await settle();
  assert.match(textOf(panel), /Pause requested/);
  action.state = 'succeeded';
  await runMemberPoll(h);
  assert.doesNotMatch(textOf(panel), /Pause requested/);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 0);
});

test('Members releases a reused successful Retry after reading current status', async () => {
  const guildId = '987654321098765432';
  const session = new Map();
  const receipt = { id: 'earlier-retry', guild_id: guildId, actor_id: '123456789012345678', enrollment_id: 'member-enrollment', state: 'succeeded' };
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync/actions')) return response(receipt);
    if (url.endsWith('/member-sync')) return response({ status: 'waiting', phase: 'members', run_id: 'initial-1', progress_revision: 8 });
    if (url.endsWith('/actions')) return response([receipt]);
    return response({ members: [], next_cursor: null });
  }, new Map(), session);
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const key = `${h.app.workspaceKey()}:action:POST:/api/guilds/${guildId}/member-sync/actions:{"operation":"retry"}`;
  session.set(key, JSON.stringify({ request_id: '1000_previous', enrollment_id: 'member-enrollment' }));
  const panel = h.app.tabMembers();
  await settle();
  const retry = findNode(panel, n => n.localName === 'button' && textOf(n) === 'Retry');
  assert(retry && !retry.disabled);
  await fire(retry, 'click');
  await settle();
  assert.doesNotMatch(textOf(panel), /Retry requested/);
  assert.equal(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Retry').disabled, false);
});

test('Members stops pending-control polling when the bot action fails', async () => {
  const action = { id: 'sync-action-failed', guild_id: '987654321098765432', actor_id: '123456789012345678', enrollment_id: 'member-enrollment' };
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync/actions')) return response({ ...action, state: 'pending' });
    if (url.endsWith('/member-sync')) return response({ status: 'paused', phase: 'members', run_id: 'initial-1', progress_revision: 5 });
    if (url.endsWith('/actions')) return response([{ ...action, state: 'failed' }]);
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  await fire(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Resume'), 'click');
  await settle();
  assert.match(textOf(panel), /resume action failed. Check Bot actions for details/);
  assert.doesNotMatch(textOf(panel), /Resume requested/);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 0);
});

test('Members retains an acknowledged control and retries after a status refresh error', async () => {
  let statusReads = 0;
  const action = { id: 'sync-action-delayed', guild_id: '987654321098765432', actor_id: '123456789012345678', enrollment_id: 'member-enrollment', state: 'pending' };
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync/actions')) return response(action);
    if (url.endsWith('/member-sync')) {
      statusReads++;
      if (statusReads > 1) throw new Error('temporary outage');
      return response({ status: 'paused', phase: 'members', run_id: 'initial-1', progress_revision: 5 });
    }
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  await fire(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Resume'), 'click');
  await settle();
  assert.match(textOf(panel), /Resume requested · bot action pending/);
  assert.match(textOf(panel), /Could not refresh import status/);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 1);
});

test('Members retries its first failed visible status read and renders the recovered status', async () => {
  let statusReads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) {
      statusReads++;
      if (statusReads === 1) throw new Error('temporary outage');
      return response({ status: 'complete', phase: 'complete', run_id: 'restored-run', progress_revision: 2,
        initial_completed_at: 1790000000000, processed: 12, total_estimate: 12, total_is_estimated: false, percent: 100 });
    }
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  assert.match(textOf(panel), /Could not load import status. Retrying shortly while visible/);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 1);
  await runMemberPoll(h);
  assert.equal(statusReads, 2);
  assert.match(textOf(panel), /12 records saved in this run/);
  assert.doesNotMatch(textOf(panel), /Could not load import status/);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 0);
});

for (const retryAfter of [null, '30']) {
  test(`Members retries a status 503 during audit backoff (Retry-After: ${retryAfter})`, async () => {
    const now = Date.UTC(2026, 10, 23, 12);
    const auditDelay = 3600000;
    const refreshAfter = 60000;
    const readRetryDelay = retryAfter ? 30000 : 10000;
    let reads = 0;
    const h = harness(async url => {
      if (!url.endsWith('/member-sync')) return response({ members: [] });
      reads++;
      if (reads === 2) return {
        ok: false, status: 503, headers: { get: name => name === 'retry-after' ? retryAfter : null },
        text: async () => JSON.stringify({ error: 'Member sync status temporarily unavailable' }),
      };
      return response({
        status: 'complete', phase: 'complete', progress_revision: 7,
        run_id: 'initial-1', run_kind: 'initial', initial_completed_at: now - 60000,
        coverage: 'uncertain', as_of: reads === 1 ? now : now + refreshAfter + readRetryDelay,
        reconciliation_needed: true, reconciliation_reason: 'bot restarted', gap_at: now, gap_auto_clear: true,
        automatic_reconcile_at: null, audit_recovery_status: 'needs_attention', audit_recovery_reason: 'permission_denied',
        audit_recovery_phase: 'ban', audit_recovery_next_attempt_at: now + auditDelay,
      });
    });
    h.app.state.tab = 'members';
    h.app.state.config = { enrollment_id: 'membership' };
    const panel = h.app.tabMembers();
    await settle();
    assert.equal(reads, 1);
    const hasPoll = delay => [...h.timers.values()].some(timer => timer.delay === delay);
    assert.ok(hasPoll(auditDelay));

    h.advanceTime(refreshAfter);
    await fire(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Refresh'), 'click');
    await settle();
    assert.equal(reads, 2);
    assert.match(textOf(panel), /Could not refresh import status/);
    await runMemberPoll(h, readRetryDelay);

    assert.equal(reads, 3);
    assert.doesNotMatch(textOf(panel), /Could not refresh import status/);
    assert.match(textOf(panel), /Member list may be out of date/);
    assert.ok(hasPoll(auditDelay - refreshAfter - readRetryDelay));
  });
}

test('Members accepts a later primary restore status but rejects an older in-flight response', async () => {
  let statusReads = 0;
  let resolveOldRequest;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) {
      statusReads++;
      if (statusReads === 2) return new Promise(resolve => { resolveOldRequest = resolve; });
      return response(statusReads === 1
        ? { status: 'complete', phase: 'complete', run_id: 'before-restore', progress_revision: 20, processed: 99 }
        : { status: 'complete', phase: 'complete', run_id: 'restored-run', progress_revision: 3, processed: 3,
            initial_completed_at: 1790000000000, reconciliation_needed: true });
    }
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  const refresh = findNode(panel, n => n.localName === 'button' && textOf(n) === 'Refresh');
  fire(refresh, 'click');
  fire(refresh, 'click');
  await settle();
  assert.equal(statusReads, 3);
  assert.match(textOf(panel), /3 records saved in this run/);
  assert.match(textOf(panel), /Member list may be out of date/);
  resolveOldRequest(response({ status: 'complete', phase: 'complete', run_id: 'before-restore', progress_revision: 21, processed: 777 }));
  await settle();
  assert.match(textOf(panel), /3 records saved in this run/);
  assert.doesNotMatch(textOf(panel), /777 records saved/);
});

test('Members explains a coverage gap and offers Reconcile inside the notice only when it is needed', async () => {
  const actions = [];
  const prompts = [];
  const reconcilePrompt = 'Request a full current-member and current-ban reconciliation from Discord? This can take a while.';
  let allowReconcile = false;
  let sync;
  const h = harness(async (url, init) => {
    if (url.endsWith('/member-sync/actions')) {
      actions.push({ url, method: init.method, operation: JSON.parse(init.body).operation });
      return response({
        id: 'action', state: 'pending', guild_id: h.app.state.guildId,
        actor_id: h.app.state.me.user.id, enrollment_id: 'member-enrollment',
      });
    }
    if (url.endsWith('/member-sync')) return response(sync);
    return response({ members: [], next_cursor: null });
  }, new Map(), new Map(), message => {
    prompts.push(message);
    return allowReconcile;
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const base = { status: 'complete', phase: 'complete', run_id: 'done', progress_revision: 3, initial_completed_at: 1790000000000,
    reconciliation_needed: true, gap_at: 1790000000000 };
  const reconcileButtons = (panel) => [...panel.querySelectorAll('button')].filter(n => textOf(n) === 'Reconcile from Discord');
  const notice = (panel) => findNode(panel, n => n.id === 'member-coverage-notice');

  sync = { ...base, reconciliation_reason: 'guild gateway unavailable', gap_auto_clear: false };
  let panel = h.app.tabMembers();
  await settle();
  assert.equal(notice(panel).className, 'alert alert-soft alert-warning alert-wrap');
  assert.match(textOf(notice(panel)), /^Member list may be out of date/);
  assert.equal(memberImport(panel).contains(notice(panel)), false, 'live coverage is its own banner, not part of the import summary');
  assert.equal(notice(panel).contains(memberImport(panel)), false);
  assert.ok(notice(panel).compareDocumentPosition(memberImport(panel)) & h.window.Node.DOCUMENT_POSITION_FOLLOWING, 'coverage leads the status area');
  assert.match(textOf(notice(panel)), /reconnected at .+ \(Discord reported the server as unavailable\), so it may have missed some joins, leaves, or bans/);
  assert.equal(reconcileButtons(panel).length, 1, 'Reconcile moves into the notice instead of repeating in the controls row');
  assert.ok(findNode(notice(panel), n => n.localName === 'button' && textOf(n) === 'Reconcile from Discord'));
  await fire(reconcileButtons(panel)[0], 'click');
  assert.deepEqual(actions, [], 'declining sends no reconcile request');
  assert.deepEqual(prompts, [reconcilePrompt]);

  allowReconcile = true;
  await fire(reconcileButtons(panel)[0], 'click');
  assert.deepEqual(prompts, [reconcilePrompt, reconcilePrompt]);
  assert.deepEqual(actions, [{
    url: `/api/guilds/${h.app.state.guildId}/member-sync/actions`, method: 'POST', operation: 'reconcile',
  }]);

  sync = { ...base, reconciliation_reason: 'bot restarted', gap_auto_clear: true };
  panel = h.app.tabMembers();
  await settle();
  assert.equal(notice(panel).className, 'muted');
  assert.match(textOf(notice(panel)), /The bot restarted at .+ caught up automatically; no action is needed/);
  assert.equal(findNode(panel, n => /\balert-warning\b/.test(String(n.className))), null);
  assert.equal(findNode(notice(panel), n => n.localName === 'button'), null);
  assert.equal(reconcileButtons(panel).length, 1, 'Reconcile stays available in the controls row');

  sync = { ...base, reconciliation_reason: 'bot restarted', gap_auto_clear: true, audit_recovery_status: 'needs_attention', audit_recovery_reason: 'pagination_stalled' };
  panel = h.app.tabMembers();
  await settle();
  assert.equal(notice(panel).className, 'alert alert-soft alert-warning alert-wrap', 'stalled recovery cannot clear the gap');
  assert.match(textOf(notice(panel)), /\(planned bot restart\)/);
  assert.equal(reconcileButtons(panel).length, 1);

  sync = { ...base, reconciliation_reason: 'ban audit case persistence unavailable', gap_auto_clear: false };
  panel = h.app.tabMembers();
  await settle();
  assert.match(textOf(notice(panel)), /The bot could not save a member or ban change at .+ \(ban audit case persistence unavailable\), so it may have missed/);
  assert.doesNotMatch(textOf(notice(panel)), /offline/);

  h.app.state.me = { ...(h.app.state.me || {}), preview: true };
  sync = { ...base, reconciliation_reason: 'gateway continuity interrupted', gap_auto_clear: false };
  panel = h.app.tabMembers();
  await settle();
  assert.match(textOf(notice(panel)), /Discord connection was interrupted/);
  assert.equal(reconcileButtons(panel).length, 0, 'a read-only preview cannot request Reconcile');
  h.app.renderTab();
  await settle();
  assert.equal(h.nodes.get('#preview-banner').className, 'preview-banner alert alert-soft alert-warning');
});

test('Members shows automatic reconcile progress, cooldown, and a blocked run with its action', async () => {
  const gapAt = Date.UTC(2026, 10, 23, 12);
  const base = {
    status: 'complete', phase: 'complete', run_id: 'done', run_kind: 'initial',
    initial_completed_at: gapAt - 1000, reconciliation_needed: true,
    gap_at: gapAt, reconciliation_reason: 'bot stopped unexpectedly', as_of: gapAt,
  };
  for (const [sync, message, button] of [
    [{ ...base, coverage: 'reconciling', run_kind: 'reconcile', phase: 'members', status: 'queued' },
      /Member list reconciling.*bot stopped unexpectedly.*normal request pace/, 'Pause'],
    [{ ...base, coverage: 'uncertain', automatic_reconcile_at: gapAt },
      /Member list may be out of date.*can queue an automatic Reconcile/, 'Reconcile from Discord'],
    [{ ...base, coverage: 'uncertain', automatic_reconcile_at: gapAt + 3600000 },
      /Member list may be out of date.*Next automatic Reconcile: .+start sooner/, 'Reconcile from Discord'],
    [{ ...base, coverage: 'uncertain', gap_auto_clear: true, audit_recovery_status: 'needs_attention', audit_recovery_reason: 'permission_denied', audit_recovery_next_attempt_at: gapAt + 3600000 },
      /Member list may be out of date.*retry at the next attempt/, 'Reconcile from Discord'],
    [{ ...base, coverage: 'uncertain', run_kind: 'reconcile', phase: 'members', status: 'waiting', status_reason: 'permission_denied', next_attempt_at: gapAt + 60000 },
      /Member list may be out of date.*retry at the next attempt/, 'Retry'],
    [{ ...base, coverage: 'uncertain', run_kind: 'reconcile', phase: 'members', status: 'needs_attention', status_reason: 'pagination_stalled' },
      /Member list may be out of date.*Resolve the reported error and select Retry/, 'Retry'],
  ]) {
    const h = harness(async (url) => response(url.endsWith('/member-sync') ? sync : { members: [] }));
    h.app.state.tab = 'members';
    h.app.state.config = { enrollment_id: 'member-enrollment' };
    const panel = h.app.tabMembers();
    await settle();
    const notice = findNode(panel, n => n.id === 'member-coverage-notice');
    assert.match(textOf(notice), message);
    assert.ok([...panel.querySelectorAll('button')].some(n => n.textContent === button));
    if (sync.status_reason) assert.ok(textOf(memberImport(panel)).includes(sync.status_reason));
    if (sync.next_attempt_at) assert.match(textOf(memberImport(panel)), /Next attempt:/);
    if (sync.audit_recovery_reason) {
      assert.match(textOf(memberImport(panel)), /permission_denied.*Audit recovery next attempt:/);
    }
  }
});

test('Members shows stalled initial import and its saved reason and attempt', async () => {
  const asOf = Date.UTC(2026, 10, 23, 12);
  for (const next of [asOf + 60000, null]) {
    const sync = { status: 'queued', coverage: 'stalled', run_kind: 'initial', run_id: 'seed', phase: 'members',
      started_at: asOf - 7200000, status_reason: 'Import stopped progressing', next_attempt_at: next, as_of: asOf };
    const h = harness(async (url) => response(url.endsWith('/member-sync') ? sync : { members: [] }));
    h.app.state.tab = 'members';
    h.app.state.config = { enrollment_id: 'member-enrollment' };
    const panel = h.app.tabMembers();
    await settle();
    assert.match(textOf(memberImportStatus(panel)), /Stalled.*Import stopped progressing/);
    assert.match(textOf(memberImport(panel)), next ? /Next attempt: .+/ : /Next attempt: not scheduled/);
    assert.ok([...panel.querySelectorAll('button')].some(n => n.textContent === 'Pause'));
  }
});

test('Members keeps a restore-interrupted control unconfirmed rather than claiming it applied', async () => {
  const action = { id: 'sync-action-before-restore', guild_id: '987654321098765432', actor_id: '123456789012345678', enrollment_id: 'member-enrollment', state: 'pending' };
  let statusReads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync/actions')) return response(action);
    if (url.endsWith('/member-sync')) return response(statusReads++ === 0
      ? { status: 'paused', phase: 'members', run_id: 'before-restore', progress_revision: 10 }
      : { status: 'paused', phase: 'members', run_id: 'restored-run', progress_revision: 2, reconciliation_needed: true });
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  await fire(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Resume'), 'click');
  await settle();
  assert.match(textOf(panel), /Import status changed after a restore. Check Bot actions/);
  assert.doesNotMatch(textOf(panel), /Resume requested/);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 0);
});

test('Members replaces live progress with a one-line summary on completion and labels a live member ETA preliminary', async () => {
  let statusReads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) return response(statusReads++ === 0
      ? { status: 'queued', phase: 'members', run_id: 'initial-1', progress_revision: 1, processed: 10,
          total_estimate: 100, total_is_estimated: true, percent: 10, phase_remaining_seconds: 900,
          phase_finish_at: 1790000900000, estimate_reason: 'preliminary member-stage estimate; later stages have unknown totals' }
      : { status: 'complete', phase: 'complete', run_id: 'initial-1', progress_revision: 2, processed: 100,
          total_estimate: 100, total_is_estimated: false, percent: 100 });
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  assert.match(textOf(panel), /Preliminary member-stage estimate; later stages have unknown totals/);
  assert.match(textOf(panel), /10% of estimated member phase/);
  assert.ok(findNode(panel, n => n.localName === 'progress'), 'a running import shows its progress bar');
  await runMemberPoll(h);
  assert.ok(!findNode(panel, n => n.localName === 'progress'), 'a finished import has no full progress bar');
  assert.equal(textOf(memberImportStatus(panel)), 'Imported 100 members');
  assert.doesNotMatch(textOf(panel), /100%|99%|Preliminary/);
});

test('Members keeps completed phases done while local case history finishes and shows phase counts', async () => {
  const h = harness(async (url) => url.endsWith('/member-sync')
    ? response({ status: 'waiting', phase: 'complete', run_id: 'initial-1', progress_revision: 12,
        status_reason: 'finishing local case history', processed: 24, member_processed: 20,
        ban_processed: 3, verify_processed: 1, audit_processed: 2,
        local_history_complete: false, total_estimate: 20, total_is_estimated: false,
        percent: null, as_of: 1790000000000 })
    : response({ members: [], next_cursor: null }));
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  const copy = textOf(panel);
  const card = findNode(panel, n => n.getAttribute?.('aria-label') === 'Member import status');
  assert.deepEqual([...card.querySelectorAll('details tbody tr')].map(row => [...row.cells].map(cell => textOf(cell))), [
    ['Members', 'Done', '20'],
    ['Current bans', 'Done', '3'],
    ['Departure checks', 'Done', '1'],
    ['Audit log entries', 'Done', '2'],
    ['Local case history', 'Waiting', 'Not counted'],
    ['Total', '24 records saved in this run · 20 members counted'],
  ]);
  assert.equal(textOf(findNode(card, n => n.getAttribute?.('role') === 'status')), 'WaitingInitial member import · Stage: Local case historyfinishing local case history');
  assert.doesNotMatch(copy, /100% complete/);
  const bar = findNode(panel, n => n.localName === 'progress');
  assert.equal(bar.getAttribute("value"), null);
  assert.equal(bar.getAttribute('aria-valuetext'), 'Local case history stage; records not counted');
});

test('Members shows an unknown ETA without calling an unconfirmed paced worker offline', async () => {
  const h = harness(async (url) => url.endsWith('/member-sync')
    ? response({ status: 'queued', phase: 'bans', run_id: 'initial-1', progress_revision: 9, processed: 80, total_estimate: 80, total_is_estimated: false,
        estimate_reason: 'worker_unconfirmed', phase_remaining_seconds: null, phase_finish_at: 1790999999999, as_of: 1790000000000 })
    : response({ members: [], next_cursor: null }));
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  const copy = textOf(panel);
  assert.match(copy, /80 members counted/);
  const bans = [...panel.querySelectorAll('tbody tr')].find(row => textOf(row.cells[0]) === 'Current bans');
  assert.deepEqual([...bans.cells].map(cell => textOf(cell)), ['Current bans', 'Queued', 'Unknown']);
  assert.equal(findNode(panel, n => n.localName === 'progress').getAttribute('aria-valuetext'),
    'Unknown number of records committed in current phase; total unknown');
  assert.match(copy, /Remaining: Unknown until worker activity is confirmed · Expected finish: Unknown/);
  assert.match(copy, /bot may be between paced pages/);
  assert.doesNotMatch(copy, /worker is offline/i);
});

test('Members keeps controls unavailable until a real first job exists and after corrupt metadata loss', async () => {
  const statuses = [
    { status: 'queued', phase: 'members', run_kind: 'initial', run_id: null, progress_revision: 0,
      status_reason: 'awaiting first bot initialization' },
    { status: 'needs_attention', phase: null, run_id: null, progress_revision: 0,
      status_reason: 'member import metadata is missing' },
    { status: 'queued', phase: 'members', run_kind: 'initial', run_id: 'real-first-run', progress_revision: 1 },
  ];
  let reads = 0, actionPosts = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync/actions')) { actionPosts++; return response({ id: 'action', state: 'pending' }); }
    if (url.endsWith('/member-sync')) return response(statuses[reads++]);
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  const controls = () => ['Pause', 'Resume', 'Retry', 'Reconcile from Discord']
    .map(label => findNode(panel, n => n.localName === 'button' && textOf(n) === label)).filter(Boolean);
  assert.match(textOf(panel), /bot will create the first import job when it is online/);
  assert.deepEqual(controls().map(button => [textOf(button), button.disabled]), [['Pause', true]]);
  await fire(controls()[0], 'click');
  assert.equal(actionPosts, 0, 'even a stale programmatic click cannot submit without a job');
  const refresh = findNode(panel, n => n.localName === 'button' && textOf(n) === 'Refresh');
  fire(refresh, 'click');
  await settle();
  assert.match(textOf(panel), /Import metadata is unavailable. Controls are disabled/);
  const metadataNotice = findNode(panel, n => n.localName === 'p' && /^Import metadata is unavailable/.test(textOf(n)));
  assert.equal(metadataNotice.className, 'alert alert-soft alert-warning');
  assert.deepEqual(controls().map(button => [textOf(button), button.disabled]), [['Retry', true]]);
  await fire(controls()[0], 'click');
  assert.equal(actionPosts, 0);
  fire(refresh, 'click');
  await settle();
  assert.deepEqual(controls().map(button => [textOf(button), button.disabled]), [['Pause', false]],
    'Pause becomes available once the first run exists');
});

test('Members enables Retry when audit recovery pagination stalls after initial complete', async () => {
  const h = harness(async (url) => url.endsWith('/member-sync')
    ? response({
      status: 'complete',
      phase: 'complete',
      run_id: 'initial-done',
      progress_revision: 7,
      initial_completed_at: 1790000000000,
      audit_recovery_status: 'needs_attention',
      audit_recovery_reason: 'pagination_stalled',
    })
    : response({ members: [], next_cursor: null }));
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  const retry = findNode(panel, n => n.localName === 'button' && textOf(n) === 'Retry');
  assert.equal(retry.disabled, false);
  const reconcile = findNode(panel, n => n.localName === 'button' && textOf(n) === 'Reconcile from Discord');
  assert.equal(reconcile.disabled, false);
});

test('Members omits Retry after initial complete when audit recovery is healthy', async () => {
  const h = harness(async (url) => url.endsWith('/member-sync')
    ? response({
      status: 'complete',
      phase: 'complete',
      run_id: 'initial-done',
      progress_revision: 7,
      initial_completed_at: 1790000000000,
      audit_recovery_status: 'complete',
    })
    : response({ members: [], next_cursor: null }));
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  assert.equal(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Retry'), null);
  assert.equal(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Reconcile from Discord').disabled, false);
});

test('Members lays out a finished import as one summary line with its history behind collapsed Details', async () => {
  const asOf = 1790000000000;
  const finishedAt = asOf - 41 * 86400000;
  const statusReadsAsOf = [asOf, asOf + 86400000];
  let statusReads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) return response({
      status: 'complete', phase: 'complete', run_kind: 'initial', run_id: 'initial-done', progress_revision: 40,
      processed: 10749, member_processed: 10539, ban_processed: 192, verify_processed: 0, audit_processed: 18,
      local_history_complete: true, total_estimate: 10539, total_is_estimated: false, percent: 100,
      started_at: finishedAt - 49 * 60000, initial_completed_at: finishedAt, last_success_at: finishedAt,
      last_success_processed: 10749, last_progress_at: finishedAt, as_of: statusReadsAsOf[statusReads++],
    });
    if (url.includes('/history')) return response({ entries: [], next_cursor: null });
    return response({ members: [{ user_id: '10002', display_name: 'Test Member 1', is_current: true }], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  const card = memberImport(panel);
  assert.ok(!card.closest('.card'), 'a finished one-time import does not lead the page as a card');
  assert.equal(textOf(memberCoverage(panel)), 'Member list: up to date');
  assert.ok(memberCoverage(panel).compareDocumentPosition(card) & h.window.Node.DOCUMENT_POSITION_FOLLOWING);
  // One line: counts, completion date and duration.
  const summary = memberImportStatus(panel);
  assert.match(textOf(summary), /^Imported 10,539 members and 192 bans on .+ \(49 min\)$/);
  assert.equal(summary.querySelector('time').getAttribute('datetime'), new Date(finishedAt).toISOString());
  // No Complete badge, full progress bar or "100% complete" triple.
  assert.ok(!card.querySelector('.badge'), 'no Complete badge');
  assert.ok(!panel.querySelector('progress'), 'no full progress bar');
  assert.doesNotMatch(textOf(panel), /100%|Complete\b/);
  // Phase rows, totals and secondary times sit in a native disclosure that starts collapsed.
  const details = card.querySelector('details');
  assert.ok(details, 'Details disclosure');
  assert.equal(details.open, false);
  assert.equal(textOf(details.querySelector('summary')), 'Details');
  assert.deepEqual([...details.querySelectorAll('tbody tr')].map(row => [...row.cells].map(cell => textOf(cell))), [
    ['Members', 'Done', '10,539'],
    ['Current bans', 'Done', '192'],
    ['Departure checks', 'Done', '0'],
    ['Audit log entries', 'Done', '18'],
    ['Local case history', 'Done', 'Not counted'],
    ['Total', '10,749 records saved in this run · 10,539 members counted'],
  ]);
  assert.ok([...card.querySelectorAll('table, dl')].every(n => details.contains(n)), 'no table or fact list outside Details');
  assert.deepEqual([...details.querySelectorAll('dt')].map(textOf), ['Run results', 'Status checked']);
  // One completion time: the summary date. The same moment is not repeated under other labels.
  assert.doesNotMatch(textOf(panel), /Initial import completed|Last successful run|Last committed progress|Status read at|Took /);
  const visible = textOf(card).replace(textOf(details), '');
  assert.equal(visible.match(/\b20\d\d\b/g)?.length, 1, `one visible timestamp in: ${visible}`);
  assert.ok(visible.length < 120, `status summary stays short: ${visible}`);
  assert.deepEqual([...card.querySelectorAll('button')].map(textOf), ['Reconcile from Discord']);
  const readAt = () => textOf(findNode(memberImport(panel), n => n.localName === 'dt' && textOf(n) === 'Status checked').nextElementSibling);
  const firstReadAt = readAt();
  h.advanceTime(86400000);
  fire(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Refresh'), 'click');
  await settle();
  assert.equal(statusReads, 2, 'Refresh reads the status again');
  assert.notEqual(readAt(), firstReadAt, 'Details render the later server read');
  assert.match(textOf(memberImportStatus(panel)), /\(49 min\)$/, 'a finished run keeps its duration');
  assert.equal(findNode(panel, n => n.getAttribute?.('aria-label') === 'Member history'), null, 'no empty history card');
  fire(findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === 'View history'), 'click');
  await settle();
  const history = findNode(panel, n => n.getAttribute?.('aria-label') === 'Member history');
  assert.deepEqual([...history.children].map(n => n.className), ['card-body']);
});

test('Members keeps a running import compact but visible outside Details', async () => {
  const asOf = 1790000000000;
  const h = harness(async (url) => url.endsWith('/member-sync')
    ? response({ status: 'running', phase: 'members', run_kind: 'initial', run_id: 'initial-1', progress_revision: 4,
        processed: 4200, member_processed: 4200, total_estimate: 10000, total_is_estimated: true, percent: 42,
        started_at: asOf - 600000, last_progress_at: asOf - 15000, as_of: asOf })
    : response({ members: [], next_cursor: null }));
  const panel = memberView(h);
  await settle();
  const card = memberImport(panel);
  const details = card.querySelector('details');
  assert.ok(details, 'Details disclosure');
  assert.equal(details.open, false);
  assert.equal(textOf(memberImportStatus(panel)), 'RunningInitial member import · Stage: Members · 42% of estimated member phase');
  const bar = card.querySelector('progress');
  assert.ok(bar && !details.contains(bar), 'live progress is visible, not hidden in Details');
  assert.equal(bar.getAttribute('value'), '42');
  assert.match(textOf(card).replace(textOf(details), ''), /Elapsed: 10 minutes · Remaining: Unknown/);
  assert.equal(details.contains(findNode(card, n => n.localName === 'button' && textOf(n) === 'Pause')), false);
  assert.match(textOf(memberCoverage(panel)), /^Member list: partial/);
  const coverageTip = await openTooltip(memberCoverage(panel).querySelector('.tooltip-trigger'));
  assert.match(textOf(coverageTip), /^Results stay partial until the import finishes/);
  await fire(memberCoverage(panel).querySelector('.tooltip-trigger'), 'keydown', { key: 'Escape' });
  assert.match(textOf(details), /4,200 records saved in this run · approximately 10,000 members estimated/);
  details.open = true;
  await runMemberPoll(h);
  assert.equal(memberImport(panel).querySelector('details'), details, 'a status refresh keeps the same disclosure');
  assert.equal(details.open, true, 'an opened Details stays open across polling');
});

for (const [status, reason, label, control] of [
  ['needs_attention', 'discord page did not advance', 'Needs attention', 'Retry'],
  ['paused', 'paused by administrator', 'Paused', 'Resume'],
  ['waiting', 'discord_unavailable', 'Waiting', 'Pause'],
]) test(`Members keeps a ${status} import's state and reason visible outside Details`, async () => {
  const h = harness(async (url) => url.endsWith('/member-sync')
    ? response({ status, status_reason: reason, phase: 'bans', run_id: 'initial-1', progress_revision: 6,
        processed: 900, member_processed: 880, ban_processed: 20, as_of: 1790000000000 })
    : response({ members: [], next_cursor: null }));
  const panel = memberView(h);
  await settle();
  const card = memberImport(panel);
  const details = card.querySelector('details');
  const visible = textOf(card).replace(textOf(details), '');
  assert.equal(textOf(memberImportStatus(panel)), `${label}Initial member import · Stage: Current bans${reason}`);
  assert.equal(details.contains(memberImportStatus(panel)), false);
  assert.match(visible, new RegExp(reason));
  assert.ok(card.querySelector('.badge') && !card.querySelector('.badge').closest('details'), 'state badge stays visible');
  assert.ok(card.querySelector('progress') && !details.contains(card.querySelector('progress')));
  assert.ok([...card.querySelectorAll('button')].some(n => textOf(n) === control && !details.contains(n)));
});

test('Members describes a server that was never imported in one line with no empty card', async () => {
  const h = harness(async (url) => url.endsWith('/member-sync')
    ? response({ status: 'queued', phase: 'members', run_kind: 'initial', run_id: null, progress_revision: 0,
        status_reason: 'awaiting first bot initialization' })
    : response({ members: [], next_cursor: null }));
  const panel = memberView(h);
  await settle();
  const card = memberImport(panel);
  assert.ok(!card.closest('.card'), 'no import card');
  assert.ok(!card.querySelector('details, table, dl, progress, .card'), 'nothing to expand before a first run exists');
  assert.equal(textOf(memberImportStatus(panel)),
    'The bot will create the first import job when it is online. Import controls become available after that job exists.');
  assert.match(textOf(memberCoverage(panel)), /^Member list: partial/);
});

test('Members dates use one time zone label across a DST change', async () => {
  const savedTz = process.env.TZ;
  process.env.TZ = 'America/Los_Angeles';
  try {
    const summer = Date.UTC(2026, 6, 1, 16, 29); // PDT
    const winter = Date.UTC(2026, 11, 1, 17, 29); // PST
    const h = harness(async (url) => url.endsWith('/member-sync')
      ? response({ status: 'complete', phase: 'complete', run_id: 'done', progress_revision: 3, initial_completed_at: summer,
          started_at: summer - 2940000, last_success_at: summer, member_processed: 2, ban_processed: 0,
          reconciliation_needed: true, reconciliation_reason: 'gateway continuity interrupted', gap_at: winter, as_of: winter })
      : response({ members: [
        { user_id: '10002', display_name: 'Summer Join', is_current: true, joined_at_ms: summer },
        { user_id: '10003', display_name: 'Winter Join', is_current: true, joined_at_ms: winter },
      ], next_cursor: null }));
    const panel = memberView(h);
    await settle();
    const zone = (text) => text.match(/\d{1,2}:\d{2}(?:\s*[AP]M)?\s+(\S.*)$/)?.[1];
    const rows = [...[...panel.querySelectorAll('tbody')].at(-1).rows];
    const joined = rows.map(row => zone(textOf(row.cells[2])));
    assert.ok(joined[0], `zone label in ${textOf(rows[0].cells[2])}`);
    assert.equal(joined[1], joined[0], 'summer and winter joins share one zone label');
    const checked = findNode(memberImport(panel), n => n.localName === 'dt' && textOf(n) === 'Status checked');
    assert.ok(checked, 'status read time sits in Details');
    const labels = [...joined, zone(textOf(checked.nextElementSibling)), zone(textOf(memberCoverage(panel)).match(/at (.+?) \(/)[1])];
    assert.equal(new Set(labels).size, 1, `one zone label: ${labels.join(', ')}`);
    assert.doesNotMatch(textOf(panel), /\bP[DS]T\b/);
    assert.equal(textOf(memberImportStatus(panel)).match(/\(49 min\)$/)?.[0], '(49 min)');
  } finally {
    if (savedTz === undefined) delete process.env.TZ; else process.env.TZ = savedTz;
  }
});

test('Members coverage banner wraps its Reconcile action inside the box', () => {
  const css = fs.readFileSync(new URL('../frontend/style.css', import.meta.url), 'utf8');
  const rule = (selector) => {
    const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const block = css.match(new RegExp(`(?:^|\\n)${escaped}\\s*\\{([^}]*)\\}`));
    assert.ok(block, `missing ${selector}`);
    return Object.fromEntries(block[1].split(';').map(d => d.split(':').map(v => v.trim())).filter(([k]) => k));
  };
  // The banner wraps its actions when horizontal space runs out.
  assert.equal(rule('.alert-wrap').display, 'flex');
  assert.equal(rule('.alert-wrap')['flex-wrap'], 'wrap');
  assert.equal(rule('.alert-wrap > *')['min-width'], '0');
  assert.equal(rule('.alert-wrap > *')['max-width'], '100%');
  assert.match(rule('.alert-wrap > :first-child').flex, /^1 1 /);
});

test('Members labels its filters and counts first, middle, last and empty pages', async () => {
  const calls = [];
  const people = (from, count) => Array.from({ length: count }, (_, i) => ({ user_id: String(20000 + from + i), display_name: `Person ${from + i}`, is_current: true }));
  const h = harness(async (url) => {
    calls.push(url);
    if (url.endsWith('/member-sync')) return response({ status: 'complete', phase: 'complete', run_id: 'done', progress_revision: 1 });
    const q = new URL(url, 'https://fixture.test').searchParams;
    if (q.get('status') === 'banned') return response({ members: [], next_cursor: null });
    return response({ c1: { members: people(50, 50), next_cursor: 'c2' }, c2: { members: people(100, 20), next_cursor: null } }[q.get('after')]
      ?? { members: people(0, 50), next_cursor: 'c1' });
  });
  const panel = memberView(h);
  await settle();
  const search = memberLabelled(panel, 'Search');
  const status = memberLabelled(panel, 'Status');
  assert.equal(search.localName, 'input');
  assert.equal(status.localName, 'select');
  assert.equal(memberLabelled(panel, 'Joined from (UTC)').type, 'date');
  assert.equal(memberLabelled(panel, 'Joined to (UTC)').type, 'date');
  assert.equal(status.selectedOptions[0].textContent, 'Current members');
  assert.match(textOf(panel), /Default order is newest join first/);
  assert.match(panel.querySelector('th[aria-sort="descending"]').textContent, /JoinedNewest first/);
  assert.deepEqual([...panel.querySelectorAll('thead button')].map(node => node.firstChild.textContent),
    ['Member', 'User ID', 'Joined', 'Status']);
  const count = () => textOf(findNode(panel, n => n.getAttribute?.('aria-live') === 'polite'));
  const button = (label) => findNode(panel, n => n.localName === 'button' && textOf(n) === label);
  assert.equal(count(), 'Page 1 · 1–50');
  await fire(button('Next page'), 'click');
  assert.equal(count(), 'Page 2 · 51–100');
  await fire(button('Next page'), 'click');
  assert.equal(count(), 'Page 3 · 101–120 of 120');
  assert.equal(button('Next page').disabled, true);
  await fire(button('First page'), 'click');
  assert.equal(count(), 'Page 1 · 1–50');
  status.value = 'banned';
  await fire(status, 'change');
  assert.equal(count(), 'No results');
  assert.deepEqual(calls.filter(url => url.includes('/members?')).map(url => new URL(url, 'https://fixture.test').searchParams.get('after')),
    [null, 'c1', 'c2', null, null]);
});

test('Members updates the live rate-limit countdown without rendering directory rows', async () => {
  const asOf = 1790000000000;
  const statuses = [
    { status: 'waiting', status_reason: 'rate_limited', estimate_reason: 'rate_limited',
      next_attempt_at: asOf + 90000, phase_remaining_seconds: 240, phase_finish_at: asOf + 240000,
      processed: 0, last_progress_at: asOf - 60000, as_of: asOf,
      last_success_at: asOf - 120000, last_success_processed: 11000, last_success_inserted: 10900,
      last_success_updated: 50, last_success_unchanged: 50 },
    { status: 'waiting', status_reason: 'discord_unavailable', estimate_reason: 'discord_unavailable',
      next_attempt_at: asOf + 90000, phase_remaining_seconds: 240, phase_finish_at: asOf + 240000,
      last_progress_at: asOf - 60000, as_of: asOf },
    { status: 'paused', estimate_reason: 'paused', phase_remaining_seconds: 240,
      phase_finish_at: asOf + 240000, as_of: asOf },
    { status: 'queued', estimate_reason: 'worker_offline', phase_remaining_seconds: 240,
      phase_finish_at: asOf + 240000, as_of: asOf },
  ];
  let reads = 0, directoryReads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync'))
      return response({ phase: 'members', run_id: 'initial-1', progress_revision: reads + 1, ...statuses[reads++] });
    ++directoryReads;
    return response({ members: Array.from({ length: 50 }, (_, i) => ({
      user_id: String(20000 + i), display_name: `Directory read ${directoryReads}, member ${i + 1}`, is_current: true,
    })), next_cursor: null });
  });
  const rowRenders = h.measureMemberRowRenders();
  const panel = memberView(h);
  await settle();
  const initialRowRenders = rowRenders();
  assert.ok(initialRowRenders >= 50, 'the counter observes the populated directory');
  assert.match(textOf(panel), /Directory read 1, member 50/);
  let copy = textOf(panel);
  assert.match(copy, /Rate limit: retry in 1m 30s/);
  assert.match(copy, /Remaining: about 4 minutes for this phase · Expected finish: (?!Unknown)/);
  assert.match(copy, /0 records saved in this run/);
  assert.match(copy, /Last successful run.*11,000 processed · 10,900 inserted · 50 updated · 50 unchanged/);
  assert.match(copy, /Last progress/);
  assert.match(copy, /Status checked/);
  assert.doesNotMatch(copy, /Status updated/);
  const countdown = [...h.timers].find(([, timer]) => timer.delay === 1000);
  assert(countdown, 'known rate limit schedules a visible countdown');
  h.advanceTime(1500);
  h.timers.delete(countdown[0]);
  await countdown[1].fn();
  assert.match(textOf(panel), /Rate limit: retry in 1m 29s/);
  assert.equal(rowRenders() - initialRowRenders, 0, 'countdown tick renders zero directory rows');
  visibility(h, 'hidden');
  assert.equal([...h.timers.values()].some(timer => timer.delay === 1000), false);
  h.advanceTime(60000);
  assert.match(textOf(panel), /Rate limit: retry in 1m 29s/);
  visibility(h, 'visible');
  await settle();
  assert.match(textOf(panel), /Remaining: about 3 minutes for this phase/);
  assert.match(textOf(panel), /Rate limit: retry in 0m 29s/);
  h.advanceTime(190000);
  const expiredCountdown = [...h.timers].find(([, timer]) => timer.delay === 1000);
  assert(expiredCountdown);
  h.timers.delete(expiredCountdown[0]);
  await expiredCountdown[1].fn();
  assert.match(textOf(panel), /Remaining: Unknown · Expected finish: Unknown/);
  assert.match(textOf(panel), /Rate limit: retry due now/);
  assert.equal(rowRenders() - initialRowRenders, 0, 'visibility and retry-due updates render zero directory rows');
  assert.deepEqual([reads, directoryReads], [1, 1], 'the countdown makes no requests');
  const refresh = findNode(panel, n => n.localName === 'button' && textOf(n) === 'Refresh');
  for (const reason of ['discord_unavailable', 'paused', 'worker_offline']) {
    const before = rowRenders();
    await fire(refresh, 'click');
    copy = textOf(panel);
    assert.ok(rowRenders() > before, 'a fresh page renders updated directory rows');
    assert.match(copy, new RegExp(`Directory read ${directoryReads}, member 50`));
    assert.match(copy, /Remaining: Unknown · Expected finish: Unknown|Remaining: Unknown until worker activity is confirmed · Expected finish: Unknown/);
    assert.doesNotMatch(copy, /Rate limit: retry in/);
    assert.equal([...h.timers.values()].filter(timer => timer.delay === 1000).length, 0, reason);
  }
});

test('Members rejects a pending old search result before the debounce fires', async () => {
  const pending = [];
  const h = harness((url, opts) => url.endsWith('/member-sync')
    ? Promise.resolve(response({ status: 'complete', phase: 'complete' }))
    : new Promise(resolve => pending.push({ url, opts, resolve })));
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  assert.equal(pending.length, 1);
  const search = memberLabelled(panel, 'Search');
  search.value = 'New Query';
  fire(search, 'input');
  assert.equal(pending[0].opts.signal.aborted, true);
  pending[0].resolve(response({ members: [{ user_id: '10002', display_name: 'Old Result' }] }));
  await settle();
  assert.doesNotMatch(textOf(panel), /Old Result/);
  const debounce = [...h.timers].find(([, timer]) => timer.delay === 300);
  assert(debounce);
  h.timers.delete(debounce[0]);
  debounce[1].fn();
  assert.equal(pending.length, 2);
  assert.match(pending[1].url, /q=New\+Query/);
  pending[1].resolve(response({ members: [{ user_id: '10006', display_name: 'New Result' }] }));
  await settle();
  assert.match(textOf(panel), /New Result/);
  assert.doesNotMatch(textOf(panel), /Old Result/);
});

test('Members filter, date, and sort changes discard old history and list responses immediately', async () => {
  const pending = [];
  let listReads = 0;
  const h = harness((url, opts) => {
    if (url.endsWith('/member-sync')) return Promise.resolve(response({ status: 'complete', phase: 'complete' }));
    if (url.includes('/history')) return new Promise(resolve => pending.push({ type: 'history', url, opts, resolve }));
    if (listReads++ === 0) return Promise.resolve(response({ members: [{ user_id: '10002', display_name: 'Test Member 1' }] }));
    return new Promise(resolve => pending.push({ type: 'list', url, opts, resolve }));
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  fire(findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === 'View history'), 'click');
  const history = pending.find(item => item.type === 'history');
  assert(history);
  const filter = memberLabelled(panel, 'Status');
  filter.value = 'banned';
  fire(filter, 'change');
  assert.equal(history.opts.signal.aborted, true);
  history.resolve(response({ entries: [{ kind: 'ban', occurred_at_ms: 1790000000000, source_kind: 'discord_audit' }] }));
  await settle();
  assert.doesNotMatch(textOf(panel), /Discord audit action/);
  const oldList = pending.find(item => item.type === 'list');
  assert.match(oldList.url, /status=banned/);
  const date = memberLabelled(panel, 'Joined from (UTC)');
  date.value = '2026-09-01';
  fire(date, 'change');
  assert.equal(oldList.opts.signal.aborted, true);
  oldList.resolve(response({ members: [{ user_id: '10002', display_name: 'Wrong Filter' }] }));
  await settle();
  assert.doesNotMatch(textOf(panel), /Wrong Filter/);
  const datedList = pending.filter(item => item.type === 'list').at(-1);
  fire(panel.querySelector('th[aria-sort="descending"] button'), 'click');
  assert.equal(datedList.opts.signal.aborted, true);
  assert.match(panel.querySelector('th[aria-sort="ascending"]').textContent, /JoinedOldest first/);
  const newList = pending.filter(item => item.type === 'list').at(-1);
  const query = new URLSearchParams(newList.url.split('?')[1]);
  for (const [key, value] of Object.entries({ from: '2026-09-01', status: 'banned', sort: 'joined', dir: 'asc' })) {
    assert.equal(query.get(key), value);
  }
  newList.resolve(response({ members: [{ user_id: '10007', display_name: 'Right Filter' }] }));
  await settle();
  assert.match(textOf(panel), /Right Filter/);
});

test('Members restores sort and filters from its URL and discards the cursor on sort', async () => {
  const queries = [];
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) return response({ status: 'complete' });
    queries.push(new URLSearchParams(url.split('?')[1]));
    return response({ members: [{ user_id: '41' }], next_cursor: 'next-member' });
  });
  const guild = h.app.state.guilds[1].id;
  h.location.search = `?list=members&guild=${guild}&sort=name&dir=desc&status=all&q=example&to=2026-11-16`;
  h.app.restoreWorkspace();
  assert.equal(h.app.state.guildId, guild);
  assert.equal(h.app.state.tab, 'members');
  const panel = memberView(h);
  await settle();
  assert.equal(memberLabelled(panel, 'Search').value, 'example');
  assert.equal(memberLabelled(panel, 'Status').value, 'all');
  assert.equal(memberLabelled(panel, 'Joined to (UTC)').value, '2026-11-16');
  const descending = panel.querySelector('th[aria-sort="descending"] button');
  assert.equal(descending.textContent, 'Member');
  const down = descending.querySelector('svg path').getAttribute('d');
  await fire(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Next page'), 'click');
  assert.equal(queries.at(-1).get('after'), 'next-member');
  await fire(descending, 'click');
  assert.equal(queries.at(-1).has('after'), false);
  const ascending = panel.querySelector('th[aria-sort="ascending"] button');
  assert.notEqual(ascending.querySelector('svg path').getAttribute('d'), down);
  const location = new URLSearchParams(h.location.search);
  for (const [key, value] of Object.entries({ sort: 'name', dir: 'asc', q: 'example', status: 'all', to: '2026-11-16' })) {
    assert.equal(queries.at(-1).get(key), value);
    assert.equal(location.get(key), value);
  }
  assert.equal(location.has('after'), false);
});

test('Members drops responses from a previous server and page enrollment', async () => {
  const pending = [];
  const h = harness((url) => new Promise(resolve => pending.push({ url, resolve })));
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'old-enrollment' };
  const panel = h.app.tabMembers();
  h.app.state.config = { enrollment_id: 'replacement-enrollment' };
  pending.find(item => item.url.endsWith('/member-sync')).resolve(response({ status: 'complete', phase: 'complete', progress_revision: 100, processed: 1 }));
  pending.find(item => item.url.includes('/members?')).resolve(response({ members: [{ user_id: '10002', display_name: 'Wrong server' }] }));
  await settle();
  assert.doesNotMatch(textOf(panel), /Wrong server/);
  assert.doesNotMatch(textOf(panel), /Initial member import/);
});


test('out-of-order server responses never overwrite the active server', async () => {
  const pending = [];
  const { app } = harness((url) => new Promise((resolve) => pending.push({ url, resolve })));
  app.state.config = { sentinel: 'old' };
  const first = app.loadConfig();
  app.state.guildId = app.state.guilds[1].id;
  const second = app.loadConfig();
  pending[1].resolve(response({ sentinel: 'second' }));
  await second;
  pending[0].resolve(response({ sentinel: 'first' }));
  await first;
  assert.equal(app.state.config.sentinel, 'second');
  assert.equal((app.state.configRead.activity === "loading"), false);
});

test('an older same-server refresh cannot roll back a newer saved snapshot', async () => {
  const pending = [];
  const { app } = harness(() => new Promise((resolve) => pending.push(resolve)));
  app.state.config = {};
  const old = app.loadConfig(), fresh = app.loadConfig();
  pending[1](response({ settings: { prefix: '?' } }));
  await fresh;
  pending[0](response({ settings: { prefix: '!' } }));
  await old;
  assert.equal(app.state.config.settings.prefix, '?');
});

test('an older refresh cannot roll back an acknowledged mutation representation', async () => {
  let resolveRefresh;
  const { app } = harness(() => new Promise((resolve) => { resolveRefresh = resolve; }));
  app.state.config = {
    rules: [{ rule_id: 'mention_spam', global: { enabled: true }, guild_override: null, effective: { enabled: true } }],
  };
  const old = app.loadConfig();
  assert.equal(app.applyConfigPatch({
    config_patch: {
      kind: 'rule', id: 'mention_spam', scope: 'guild', value: { enabled: false },
    },
  }), true);
  resolveRefresh(response({
    rules: [{ rule_id: 'mention_spam', global: { enabled: true }, guild_override: null, effective: { enabled: true } }],
  }));
  await old;
  assert.equal(app.state.config.rules[0].effective.enabled, false);
  assert.equal((app.state.configRead.activity === "loading"), false);
});

test('default-backed rule and template resets fall back instead of applying null', () => {
  const { app } = harness();
  const rule = { enabled: true };
  app.state.config = {
    rules: [{ rule_id: 'mention_spam', global: null, guild_override: rule, effective: rule }],
    templates: [{ event: 'member_join', global: null, guild_override: 'Guild text', effective: 'Guild text' }],
  };
  assert.equal(app.applyConfigPatch({
    config_patch: { kind: 'rule', id: 'mention_spam', scope: 'guild', value: null },
  }), false);
  assert.equal(app.state.config.rules[0].effective, rule);
  assert.equal(app.applyConfigPatch({
    config_patch: { kind: 'template', event: 'member_join', scope: 'guild', value: null },
  }), false);
  assert.equal(app.state.config.templates[0].effective, 'Guild text');
});

test('bot-name settings patches replace stale nickname reconciliation status', () => {
  const { app } = harness();
  app.state.config = {
    settings: { prefix: '!', bot_name: 'Old' },
    settings_override: { bot_name: 'Old' },
    global_settings: { prefix: '/', bot_name: '' },
    nickname_reconcile: { state: 'terminal', last_error: 'old failure' },
  };
  assert.equal(app.applyConfigPatch({
    config_patch: {
      kind: 'settings',
      scope: 'guild',
      settings: { prefix: '!', bot_name: 'New' },
      prefix_present: false,
      bot_name_present: true,
      bot_name: 'New',
      sync_nickname: false,
      nickname_reconcile: {
        state: 'pending', attempt_count: 0, next_attempt_at: 0,
        last_error_code: null, last_error: null, last_error_at: null,
      },
    },
  }), true);
  assert.equal(app.state.config.settings.bot_name, 'New');
  assert.equal(app.state.config.nickname_reconcile.state, 'pending');
  assert.equal(app.state.config.nickname_reconcile.last_error, null);
});

test('failed refresh clears stale settings and exposes a retryable error', async () => {
  const { app } = harness(async () => { throw new Error('offline'); });
  app.state.config = { settings: { prefix: 'stale' } };
  assert.equal(await app.loadConfig(), undefined);
  assert.equal(app.state.config, null);
  assert.equal(app.state.configRead.error, 'offline');
  assert.equal((app.state.configRead.activity === "loading"), false);
});

test('async actions block duplicate submissions and release after errors', async () => {
  const { app, toast } = harness();
  let reject;
  let calls = 0;
  const run = () => { calls++; return new Promise((_, fail) => { reject = fail; }); };
  const pending = app.handleEvent(run, {});
  assert.equal(app.isBusy(), true);
  await app.handleEvent(run, {});
  assert.equal(calls, 1);
  reject(new Error('save refused'));
  await pending;
  assert.equal(app.isBusy(), false);
  await settle();
  assert.equal(toast().textContent, 'save refused');
});

function settingsHarness() {
  const calls = [];
  const cfg = { settings: { prefix: '!', bot_name: 'Guard', retention_days: 30 }, settings_override: { prefix: '!', retention_days: 30 }, global_settings: { prefix: '/' } };
  const h = harness(async (url, options) => {
    const body = options.body ? JSON.parse(options.body) : null;
    calls.push({ url, method: options.method, body });
    if (options.method === 'PUT' && url.endsWith('/settings')) {
      if (Object.hasOwn(body, 'prefix')) cfg.settings.prefix = body.prefix ?? cfg.global_settings.prefix;
      if (Object.hasOwn(body, 'bot_name')) cfg.settings.bot_name = body.bot_name;
      return response({
        nickname_queued: false,
        config_patch: {
          kind: 'settings', scope: 'guild', settings: cfg.settings,
          prefix_present: Object.hasOwn(body, 'prefix'), prefix: body.prefix,
          bot_name_present: Object.hasOwn(body, 'bot_name'), bot_name: body.bot_name,
          sync_nickname: false,
          nickname_reconcile: Object.hasOwn(body, 'bot_name')
            ? { state: 'pending', attempt_count: 0, next_attempt_at: 0, last_error_code: null, last_error: null, last_error_at: null }
            : null,
        },
      });
    }
    if (url.endsWith('/access-roles?include_case_delete_roles=true')) return response({ roles: [], case_delete_roles: [], revision: 'r1' });
    return response(cfg);
  });
  h.app.state.config = cfg;
  h.app.state.tab = 'settings';
  h.app.tabSettings();
  const inputs = h.elements.filter(n => n.localName === 'input');
  const save = h.elements.find(n => n.localName === 'button' && n.textContent === 'Save');
  return { ...h, calls, inputs, save };
}

test('settings patches send only changed fields to the selected server', async () => {
  const { calls, inputs, nodes, save } = settingsHarness();
  const settings = nodes.get('#content');
  assert.equal(settings.querySelector('[name="retention_days"]'), null);
  assert.ok(![...settings.querySelectorAll('label, [aria-label]')].some(label =>
    /\b(?:chat|message(?: history)?) retention\b/i.test(label.getAttribute('aria-label') ?? label.textContent)),
  'legacy retention values do not render an editable control');
  inputs[0].value = '?';
  await fire(save, 'click', {});
  const put = calls.find((c) => c.method === 'PUT' && c.url.endsWith('/settings'));
  assert.deepEqual(put, { url: '/api/guilds/987654321098765432/settings', method: 'PUT', body: { prefix: '?' } });
  assert.equal(calls.filter((c) => c.url.endsWith('/config')).length, 0);
  assert.ok(calls.some((c) => c.method === 'POST' && c.url.endsWith('/access-roles?include_case_delete_roles=true')));
});

test('legacy role reads keep each card paired with its own revision', async () => {
  const calls = [];
  let nextRevision = 3;
  let releaseCaseRoles;
  const cfg = { settings: { prefix: '!', bot_name: 'Guard' }, settings_override: {}, global_settings: { prefix: '/' } };
  const h = harness(async (url, options) => {
    const body = options.body ? JSON.parse(options.body) : null;
    calls.push({ url, method: options.method, body });
    if (url.endsWith('/access-roles?include_case_delete_roles=true') && options.method === 'POST') {
      return response({ roles: [], revision: 'revision-1' });
    }
    if (url.endsWith('/case-delete-roles') && options.method === 'POST') {
      return new Promise(resolve => { releaseCaseRoles = () => resolve(response({ roles: ['1'], revision: 'revision-2' })); });
    }
    if (/\/(case-delete-roles|access-roles)$/.test(url) && options.method === 'PUT') {
      if (body.revision !== `revision-${nextRevision - 1}`) {
        return { ok: false, status: 409, headers: { get: () => null }, text: async () => '{"error":"tenant settings changed"}' };
      }
      assert.ok(url.endsWith('/case-delete-roles'), 'stale access roles must not be accepted');
      return response({ revision: `revision-${nextRevision++}` });
    }
    return response(cfg);
  });
  h.app.state.config = cfg;
  h.app.state.tab = 'settings';
  h.app.renderTab();
  await settle();
  assert.ok(releaseCaseRoles, 'older APIs use the separate case-role read');
  assert.ok(!h.elements.some(n => n.localName === 'button' && n.textContent === 'Save access roles'));
  releaseCaseRoles();
  await settle();
  assert.ok(h.elements.some(n => n.localName === 'button' && n.textContent === 'Save access roles'));

  const roleInput = h.elements.find(n => n.localName === 'input' && /role id/i.test(n.getAttribute("placeholder") || ''));
  const saveRoles = h.elements.find(n => n.localName === 'button' && n.textContent === 'Save case-removal roles');
  assert.equal(Object.keys(h.app.currentDrafts()).length, 0, 'server-loaded roles must become the saved baseline');
  roleInput.value = '1, 2';
  await fire(roleInput, 'input');
  await fire(saveRoles, 'click', {});
  assert.equal(h.app.isDirty(), false, 'an acknowledged role save must not remain unsaved');
  const prefix = h.elements.find(n => n.localName === 'input' && n.value === '!');
  prefix.value = '?';
  await fire(prefix, 'input');
  roleInput.value = '2';
  await fire(roleInput, 'input');
  await fire(saveRoles, 'click', {});
  assert.equal(h.app.isDirty(), true, 'an unrelated settings draft must remain dirty');

  const puts = calls.filter(c => c.method === 'PUT' && c.url.endsWith('/case-delete-roles'));
  assert.deepEqual(puts.map(c => c.body.revision), ['revision-2', 'revision-3']);

  await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Add role'), 'click');
  const accessInput = h.elements.find(n => n.localName === 'input' && n.closest('.access-role-row'));
  accessInput.value = '555';
  await fire(accessInput, 'input');
  await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Save access roles'), 'click');
  assert.equal(calls.find(c => c.method === 'PUT' && c.url.endsWith('/access-roles')).body.revision, 'revision-1');
  assert.match(h.toast().textContent, /tenant settings changed/);
});

for (const [status, code] of [[503, 'unavailable'], [401, 'auth_lost'], [403, 'guild_access_denied'], [409, 'guild_enrollment_changed']]) {
  test(`case-role reads on projected access-role error ${status}`, async () => {
    const calls = [];
    const cfg = { enrollment_id: 'page-membership', settings: { prefix: '!', bot_name: '' }, settings_override: {}, global_settings: { prefix: '/' } };
    const h = harness(async (url, options) => {
      const body = options.body ? JSON.parse(options.body) : null;
      calls.push({ url, method: options.method, body, enrollment: options.headers['x-jmodguard-enrollment'] });
      if (url.endsWith('/access-roles?include_case_delete_roles=true')) {
        return { ok: false, status, headers: { get: () => null }, text: async () => JSON.stringify({ error: code, code }) };
      }
      if (url.endsWith('/case-delete-roles') && options.method === 'POST') {
        return response({ roles: ['777'], revision: 'case-revision' });
      }
      if (url.endsWith('/case-delete-roles') && options.method === 'PUT') {
        return response({ revision: 'saved-revision' });
      }
      return response(cfg);
    });
    h.app.state.config = cfg;
    h.app.state.tab = 'settings';
    h.app.renderTab();
    await settle();
    const caseReads = calls.filter(c => c.url.endsWith('/case-delete-roles') && c.method === 'POST');
    assert.equal(caseReads.length, status === 503 ? 1 : 0);
    if (status !== 503) return;
    assert.equal(caseReads[0].enrollment, 'page-membership');
    const input = h.elements.find(n => n.localName === 'input' && /comma-separated/.test(n.getAttribute('placeholder') || ''));
    assert.equal(input.value, '777');
    input.value = '778';
    await fire(input, 'input');
    await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Save case-removal roles'), 'click');
    const save = calls.find(c => c.url.endsWith('/case-delete-roles') && c.method === 'PUT');
    assert.deepEqual(save.body, { roles: ['778'], revision: 'case-revision' });
    assert.equal(save.enrollment, 'page-membership');
    assert.equal(h.app.isDirty(), false);
  });
}

test('queued log-channel saves clear dirty state and survive in-app navigation', async () => {
  let confirmations = 0;
  let appRef;
  const h = harness(async (url, options) => {
    if (options.method === 'PUT' && url.endsWith('/logchannels/member_join')) {
      return response({
        id: 'log-job', guild_id: appRef.state.guildId, actor_id: appRef.state.me.user.id,
        enrollment_id: 'membership', state: 'pending',
        action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
      });
    }
    return response([]);
  }, new Map(), new Map(), () => { confirmations += 1; return false; });
  appRef = h.app;
  h.app.state.config = {
    enrollment_id: 'membership',
    rules: [], commands: [], badwords: [],
    settings: { prefix: '!', bot_name: '' },
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  h.app.state.tab = 'logchannels';
  h.nodes.get('#content').append(h.app.tabLogChannels());
  const input = h.elements.find((node) => node.localName === 'input' && node.getAttribute("placeholder") === 'Channel ID, #mention or link');
  const set = h.elements.find((node) => node.localName === 'button' && node.textContent === 'Set');
  input.value = '222';
  h.app.markDirty();
  await fire(set, 'click', {});
  assert.equal(h.app.state.config.log_channels[0].effective, '222');
  assert.equal(h.app.state.config.log_channels[0].pending_action.id, 'log-job');
  assert.equal(h.app.isDirty(), false);
  h.app.navigate('dashboard');
  assert.equal(confirmations, 0);
  h.app.navigate('logchannels');
  assert.match(textOf(h.nodes.get('#content')), /queued/);
  assert.equal(h.app.state.config.log_channels[0].effective, '222');
});

test('log channel ignore editor saves user and channel IDs as strings', async () => {
  const calls = [];
  const h = harness(async (url, opts) => {
    calls.push({ url, opts });
    return response({ ignore: { users: ['9007199254740993', '9007199254740995'], channels: ['9007199254740997'] } });
  });
  h.app.state.config = {
    enrollment_id: 'membership', rules: [], commands: [], badwords: [],
    settings: { prefix: '!', bot_name: '' },
    log_channels: [{ event: 'message_edit', effective: '111', guild_override: '111', global: null, ignore: { users: [], channels: [] } }],
  };
  h.app.state.tab = 'logchannels';
  h.nodes.get('#content').append(h.app.tabLogChannels());
  const fields = h.elements.filter((node) => node.localName === 'textarea');
  fields[0].value = '9007199254740993\n<@9007199254740995>';
  fields[1].value = '<#9007199254740997>';
  const save = h.elements.find((node) => node.localName === 'button' && node.textContent === 'Save ignores');
  await fire(save, 'click', {});
  assert.match(calls[0].url, /\/logfilters\/message_edit$/);
  assert.deepEqual(JSON.parse(calls[0].opts.body), { users: ['9007199254740993', '9007199254740995'], channels: ['9007199254740997'] });
  assert.deepEqual(JSON.parse(JSON.stringify(h.app.state.config.log_channels[0].ignore)), { users: ['9007199254740993', '9007199254740995'], channels: ['9007199254740997'] });
  fields[0].value = 'OtherBot';
  await fire(save, 'click', {});
  assert.equal(calls.length, 1, 'names must be rejected before calling the API');
});

for (const failRead of [false, true]) {
  test(`recovered ignore save reads current values and retains failed reconciliation (${failRead})`, async () => {
    const calls = [];
    const oldUser = '9007199254740993', currentUser = '9007199254740995';
    const cfg = {
      enrollment_id: 'membership', rules: [], commands: [], badwords: [],
      settings: { prefix: '!', bot_name: '' },
      log_channels: [{ event: 'message_edit', effective: '111', guild_override: '111', global: null, ignore: { users: [], channels: [] } }],
    };
    let writes = 0, reads = 0, unavailable = failRead;
    const h = harness(async (url, opts) => {
      calls.push({ url, opts });
      if (opts.method === 'PUT') {
        if (opts.headers['x-jmodguard-save-lookup'] === '0') {
          writes++;
          throw new Error('acknowledgement lost');
        }
        return response({ ignore: { users: [oldUser], channels: [] } });
      }
      assert.ok(url.endsWith('/config'));
      reads++;
      if (unavailable) throw new Error('current configuration unavailable');
      return response({ ...cfg, log_channels: [{ ...cfg.log_channels[0], ignore: { users: [currentUser], channels: [] } }] });
    });
    h.app.state.config = cfg;
    h.app.state.tab = 'logchannels';
    h.app.renderTab();
    const userField = () => h.elements.find(n => n.localName === 'textarea');
    const save = () => h.elements.find(n => n.localName === 'button' && n.textContent === 'Save ignores');
    userField().value = oldUser;
    await fire(userField(), 'input');
    await fire(save(), 'click');
    await fire(save(), 'click');
    const puts = () => calls.filter(c => c.opts.method === 'PUT');
    assert.deepEqual(puts().map(c => c.opts.headers['x-jmodguard-save-lookup']), ['0', '1']);
    assert.equal(puts()[0].opts.headers['x-jmodguard-save'], puts()[1].opts.headers['x-jmodguard-save']);
    assert.equal(reads, 1, 'recovery must read current ignores');
    if (failRead) {
      assert.equal(userField().value, oldUser);
      assert.equal(h.app.isDirty(), true);
      assert.match(h.toast().textContent, /current configuration unavailable/);
      assert.equal([...h.session.keys()].filter(k => k.includes(':save:')).length, 1);
      unavailable = false;
      await fire(save(), 'click');
      assert.equal(puts()[2].opts.headers['x-jmodguard-save-lookup'], '1');
      assert.equal(puts()[2].opts.headers['x-jmodguard-save'], puts()[0].opts.headers['x-jmodguard-save']);
    }
    assert.equal(writes, 1, 'reconciliation must never submit a new mutation');
    assert.equal(userField().value, currentUser);
    assert.equal(h.app.state.config.log_channels[0].ignore.users[0], currentUser);
    assert.equal(h.app.isDirty(), false);
    assert.equal([...h.session.keys()].filter(k => k.includes(':save:')).length, 0);
  });

  test(`recovered role save reads current roles and revision before settling (${failRead})`, async () => {
    const calls = [];
    let reads = 0, writes = 0, unavailable = failRead;
    const h = harness(async (url, opts) => {
      if (url.endsWith('/access-roles?include_case_delete_roles=true') && opts.method === 'POST') {
        reads++;
        return response({ roles: [], case_delete_roles: ['1'], revision: 'revision-1' });
      }
      assert.ok(url.endsWith('/case-delete-roles'));
      const body = opts.body ? JSON.parse(opts.body) : null;
      calls.push({ opts, body });
      if (opts.method === 'POST') {
        reads++;
        if (unavailable) throw new Error('current roles unavailable');
        return response({ roles: ['3'], revision: 'revision-3' });
      }
      if (opts.headers['x-jmodguard-save-lookup'] === '1') return response({ revision: 'revision-2' });
      writes++;
      if (writes === 1) throw new Error('acknowledgement lost');
      assert.equal(body.revision, 'revision-3', 'next mutation must use the reconciled revision');
      return response({ revision: 'revision-4' });
    });
    h.app.state.config = { enrollment_id: 'membership', settings: { prefix: '!', bot_name: '' }, settings_override: {}, global_settings: { prefix: '/' } };
    h.app.state.tab = 'settings';
    h.app.renderTab();
    await settle();
    const input = h.elements.find(n => n.localName === 'input' && /role id/i.test(n.getAttribute('placeholder') || ''));
    const save = h.elements.find(n => n.localName === 'button' && n.textContent === 'Save case-removal roles');
    input.value = '2';
    await fire(input, 'input');
    await fire(save, 'click');
    await fire(save, 'click');
    const puts = () => calls.filter(c => c.opts.method === 'PUT');
    assert.deepEqual(puts().map(c => c.opts.headers['x-jmodguard-save-lookup']), ['0', '1']);
    assert.equal(puts()[0].opts.headers['x-jmodguard-save'], puts()[1].opts.headers['x-jmodguard-save']);
    assert.equal(reads, 2, 'recovery must reread roles and their revision');
    if (failRead) {
      assert.equal(input.value, '2');
      assert.equal(h.app.isDirty(), true);
      assert.match(h.toast().textContent, /current roles unavailable/);
      assert.equal([...h.session.keys()].filter(k => k.includes(':save:')).length, 1);
      unavailable = false;
      await fire(save, 'click');
      assert.equal(puts()[2].opts.headers['x-jmodguard-save-lookup'], '1');
      assert.equal(puts()[2].opts.headers['x-jmodguard-save'], puts()[0].opts.headers['x-jmodguard-save']);
    }
    assert.equal(writes, 1);
    assert.equal(input.value, '3');
    assert.equal(h.app.isDirty(), false);
    input.value = '4';
    await fire(input, 'input');
    await fire(save, 'click');
    assert.equal(writes, 2);
    assert.equal(puts().at(-1).body.revision, 'revision-3');
    assert.equal(h.app.isDirty(), false);
  });
}

test('queued log-channel receipts reconcile without a configuration refresh', async () => {
  const pending = {
    id: 'log-job', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'pending',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
  };
  const h = harness(async (url, options) => {
    assert.match(url, /\/actions$/);
    assert.equal(options.method, 'POST', 'receipt reads must not use a cacheable GET');
    return response([{ ...pending, state: 'succeeded', outcome: 'log_channel_set' }]);
  });
  h.app.state.config = {
    enrollment_id: 'membership',
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  h.app.state.tab = 'dashboard';
  assert.equal(h.app.applyQueuedLogChannel(pending), true);
  await h.app.reconcileQueuedLogChannel(pending);
  assert.equal(h.app.state.config.log_channels[0].effective, '222');
  assert.equal(h.app.state.config.log_channels[0].pending_action, null);
  assert.equal(h.toast().textContent, 'Log channel saved');
});

test('targeted log-channel watcher spans the default action lifetime and dispatch timeout', () => {
  const { app } = harness();
  assert.ok(app.actionReconcileDelays.reduce((sum, delay) => sum + delay, 0) >= 420_000);
  assert.ok(app.actionReconcileDelays[0] <= 1_000);
});

test('configuration reload preserves an admitted log-channel intent', async () => {
  const pending = {
    id: 'log-job', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'pending',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
  };
  const h = harness(async (url) => {
    assert.match(url, /\/config$/);
    return response({
      enrollment_id: 'membership', rules: [], commands: [], badwords: [],
      settings: { prefix: '!', bot_name: '' },
      log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
    });
  });
  h.app.state.config = {
    enrollment_id: 'membership',
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  h.app.applyQueuedLogChannel(pending);
  assert.equal(await h.app.loadConfig(), true);
  assert.equal(h.app.state.config.log_channels[0].effective, '222');
  assert.equal(h.app.state.config.log_channels[0].pending_action.id, 'log-job');
});

test('terminal log receipt repaints while retaining an unrelated row draft', async () => {
  const pending = {
    id: 'log-job', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'pending',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
  };
  const h = harness(async () => response([{ ...pending, state: 'succeeded', outcome: 'log_channel_set' }]));
  h.app.state.config = {
    enrollment_id: 'membership', rules: [], commands: [], badwords: [],
    settings: { prefix: '!', bot_name: '' },
    log_channels: [
      { event: 'member_join', effective: '111', guild_override: '111', global: null },
      { event: 'member_leave', effective: '444', guild_override: '444', global: null },
    ],
  };
  h.app.state.tab = 'logchannels';
  h.app.applyQueuedLogChannel(pending);
  h.app.renderTab();
  const inputs = Array.from(h.nodes.get('#content').querySelectorAll('input, select, textarea')).filter((node) => node.getAttribute("placeholder") === 'Channel ID, #mention or link');
  inputs[1].value = '555';
  await fire(inputs[1], 'input');

  await h.app.reconcileQueuedLogChannel(pending);
  await settle();

  const renderedInputs = Array.from(h.nodes.get('#content').querySelectorAll('input, select, textarea')).filter((node) => node.getAttribute("placeholder") === 'Channel ID, #mention or link');
  assert.equal(renderedInputs[1].value, '555');
  assert.equal(h.app.isDirty(), true);
  assert.equal(findNode(h.nodes.get('#content'), (node) => node.localName === 'span' && node.textContent === 'queued'), null);
});

test('failed authoritative log read stays unresolved for retry', async () => {
  const pending = {
    id: 'log-job', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'pending',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
  };
  const h = harness(async (url) => {
    if (url.endsWith('/actions')) return response([{ ...pending, state: 'failed', outcome: 'invalid_channel' }]);
    throw new Error('temporary mapping read failure');
  });
  h.app.state.config = {
    enrollment_id: 'membership',
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  h.app.applyQueuedLogChannel(pending);
  await h.app.reconcileQueuedLogChannel(pending);
  assert.equal(h.app.state.config.log_channels[0].effective, '222');
  assert.equal(h.app.state.config.log_channels[0].pending_action.id, 'log-job');
  assert.equal(h.app.state.config.log_channels[0].pending_action.state, 'failed');
});

for (const asyncRoot of [false, true]) test(`terminal request-key replay restores authoritative mapping (async React: ${asyncRoot})`, async () => {
  let appRef;
  const terminal = {
    id: 'log-job', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'failed', outcome: 'invalid_channel',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
  };
  const h = harness(async (url, options) => {
    if (options.method === 'PUT') return response(terminal);
    if (url.endsWith('/actions')) throw new Error('terminal acknowledgment must not be rediscovered');
    return response({ effective: '111', guild_override: '111', global: null });
  }, new Map(), new Map(), () => true, null, asyncRoot);
  appRef = h.app;
  appRef.state.config = {
    enrollment_id: 'membership', rules: [], commands: [], badwords: [],
    settings: { prefix: '!', bot_name: '' },
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  appRef.state.tab = 'logchannels';
  appRef.renderTab();
  await settle();
  const input = Array.from(h.nodes.get('#content').querySelectorAll('input, select, textarea')).find((node) => node.getAttribute("placeholder") === 'Channel ID, #mention or link');
  input.value = '222';
  appRef.markDirty();
  const set = findNode(h.nodes.get('#content'), (node) => node.localName === 'button' && node.textContent === 'Set');
  await fire(set, 'click', {});
  assert.equal(appRef.isDirty(), false);
  assert.equal(appRef.state.config.log_channels[0].effective, '111');
  assert.equal(appRef.state.config.log_channels[0].pending_action, null);
});

test('failed queued clears restore the authoritative mapping', async () => {
  const pending = {
    id: 'clear-job', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'pending',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: null },
  };
  const h = harness(async (url, options) => {
    assert.equal(options.method, 'POST', 'receipt reads must not use a cacheable GET');
    if (url.endsWith('/actions')) {
      return response([{ ...pending, state: 'failed', outcome: 'invalid_channel' }]);
    }
    assert.match(url, /\/logchannels\/member_join$/);
    return response({ effective: '111', guild_override: '111', global: null });
  });
  h.app.state.config = {
    enrollment_id: 'membership',
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  assert.equal(h.app.applyQueuedLogChannel(pending), true);
  assert.equal(h.app.state.config.log_channels[0].effective, null);
  await h.app.reconcileQueuedLogChannel(pending);
  assert.equal(h.app.state.config.log_channels[0].effective, '111');
  assert.equal(h.app.state.config.log_channels[0].pending_action, null);
  assert.match(h.toast().textContent, /failed: invalid_channel/);
});

test('failed queued sets preserve authoritative null mappings', async () => {
  const pending = {
    id: 'set-job', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'pending',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
  };
  const h = harness(async (url) => {
    if (url.endsWith('/actions')) {
      return response([{ ...pending, state: 'failed', outcome: 'invalid_channel' }]);
    }
    assert.match(url, /\/logchannels\/member_join$/);
    return response({ effective: null, guild_override: null, global: null });
  });
  h.app.state.config = {
    enrollment_id: 'membership',
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  assert.equal(h.app.applyQueuedLogChannel(pending), true);
  assert.equal(h.app.state.config.log_channels[0].effective, '222');
  await h.app.reconcileQueuedLogChannel(pending);
  assert.equal(h.app.state.config.log_channels[0].effective, null);
  assert.equal(h.app.state.config.log_channels[0].guild_override, null);
  assert.equal(h.app.state.config.log_channels[0].pending_action, null);
});

test('an older terminal log receipt cannot roll back its queued replacement', async () => {
  const first = {
    id: 'first', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'pending',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
  };
  const second = { ...first, id: 'second', action: { ...first.action, channel_id: '333' } };
  const h = harness(async () => response([{ ...first, state: 'cancelled', outcome: 'superseded_by_newer_request' }, second]));
  h.app.state.config = {
    enrollment_id: 'membership',
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  h.app.applyQueuedLogChannel(first);
  h.app.applyQueuedLogChannel(second);
  assert.equal(h.app.applyQueuedLogChannel({ ...first, state: 'cancelled', outcome: 'superseded_by_newer_request' }), true);
  assert.equal(h.app.state.config.log_channels[0].effective, '333');
  assert.equal(h.app.state.config.log_channels[0].pending_action.id, 'second');
  await h.app.reconcileQueuedLogChannel(first);
  assert.equal(h.app.state.config.log_channels[0].effective, '333');
  assert.equal(h.app.state.config.log_channels[0].pending_action.id, 'second');
  assert.equal(h.app.state.config.log_channels[0].pending_action.previous.effective, '111');
});

test('known terminal log results are not labeled queued while mapping reconciliation retries', async () => {
  const terminal = {
    id: 'log-job', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'failed', outcome: 'invalid_channel',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
  };
  const h = harness(async (url) => {
    assert.doesNotMatch(url, /\/actions$/);
    throw new Error('temporary mapping read failure');
  });
  h.app.state.config = {
    enrollment_id: 'membership', rules: [], commands: [], badwords: [],
    settings: { prefix: '!', bot_name: '' },
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  h.app.state.tab = 'logchannels';
  h.app.applyQueuedLogChannel(terminal);
  h.app.renderTab();
  let status = findNode(h.nodes.get('#content'), (node) => node.localName === 'span' && String(node.className).split(/\s+/).includes('badge'));
  assert.equal(status.textContent, 'failed');

  await h.app.reconcileQueuedLogChannel(terminal);
  assert.equal(h.app.state.config.log_channels[0].pending_action.state, 'failed');
  status = findNode(h.nodes.get('#content'), (node) => node.localName === 'span' && String(node.className).split(/\s+/).includes('badge'));
  assert.equal(status.textContent, 'failed');
});

test('case-delete-role save rejects invalid IDs instead of clearing roles', async () => {
  const calls = [];
  const cfg = { settings: { prefix: '!', bot_name: 'Guard' }, settings_override: {}, global_settings: { prefix: '/' } };
  const h = harness(async (url, options) => {
    const body = options.body ? JSON.parse(options.body) : null;
    calls.push({ url, method: options.method, body });
    if (url.endsWith('/access-roles?include_case_delete_roles=true') && options.method === 'POST') {
      return response({ roles: [], case_delete_roles: ['1'], revision: 'revision-1' });
    }
    if (url.endsWith('/case-delete-roles') && options.method === 'PUT') {
      return response({ revision: 'revision-2' });
    }
    return response(cfg);
  });
  h.app.state.config = cfg;
  h.app.state.tab = 'settings';
  h.app.tabSettings();
  await settle();

  const roleInput = h.elements.find(n => n.localName === 'input' && /role id/i.test(n.getAttribute("placeholder") || ''));
  const saveRoles = h.elements.find(n => n.localName === 'button' && n.textContent === 'Save case-removal roles');
  roleInput.value = 'moderators';
  await fire(saveRoles, 'click', {});
  assert.equal(calls.filter(c => c.method === 'PUT' && c.url.endsWith('/case-delete-roles')).length, 0);
  assert.match(h.toast().textContent, /digits, mentions, or channel URLs/);
});

test('settings keep clear-to-inherit and empty nickname distinct', async () => {
  const { calls, inputs, save } = settingsHarness();
  inputs[0].value = '';
  inputs[1].value = '';
  await fire(save, 'click', {});
  const put = calls.find((c) => c.method === 'PUT' && c.url.endsWith('/settings'));
  assert.deepEqual(put.body, { prefix: null, bot_name: '' });
});

test('partial settings actions preserve dirty sibling fields in the same card', async () => {
  const h = settingsHarness();
  h.app.renderTab();
  const prefix = h.document.querySelector('input');
  const nickname = h.document.querySelectorAll('input')[1];
  prefix.value = '?'; await fire(prefix, 'input');
  nickname.value = 'Draft nickname'; await fire(nickname, 'input');
  const inherit = h.elements.find(n => n.localName === 'button' && n.textContent === 'Use global');
  await fire(inherit, 'click');
  assert.equal(h.document.querySelectorAll('input')[1].value, 'Draft nickname');
  assert.equal(h.document.querySelector('input').value, '/');
  assert.equal(h.app.isDirty(), true);
});

function templateDraftHarness() {
  let fail = true;
  let membership = 'original';
  const config = () => ({ enrollment_id: membership, templates: [
    { event: 'join', name: 'Join', effective: 'Saved join', global: 'Saved join' },
    { event: 'leave', name: 'Leave', effective: 'Saved leave', global: 'Saved leave' },
  ] });
  const h = harness(async (url, options) => {
    if (url.endsWith('/config') && fail) throw new Error('offline');
    if (url.endsWith('/config')) return response(config());
    if (options.method === 'PUT') return response({});
    return response({});
  });
  h.app.state.config = config(); h.app.state.tab = 'templates'; h.app.renderTab();
  return { ...h, recover(next = 'original') { fail = false; membership = next; } };
}

test('unrelated drafts survive the unavailable screen and restore after Retry', async () => {
  const h = templateDraftHarness();
  const fields = h.document.querySelectorAll('textarea');
  fields[1].value = 'Unsaved leave'; await fire(fields[1], 'input');
  await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  assert.match(h.document.querySelector('#content').textContent, /Configuration unavailable/);
  assert.equal(h.app.isDirty(), true);
  await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Retry'), 'click');
  assert.match(h.document.querySelector('#content').textContent, /Configuration unavailable/);
  h.recover();
  await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Retry'), 'click');
  assert.equal(h.document.querySelectorAll('textarea')[1].value, 'Unsaved leave');
  assert.equal(h.app.isDirty(), true);
});

test('confirmed navigation clears pending drafts and prevents later replay', async () => {
  const h = templateDraftHarness();
  const draft = h.document.querySelectorAll('textarea')[1];
  draft.value = 'Unsaved leave'; await fire(draft, 'input');
  await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  h.app.navigate('templates');
  h.recover(); await h.app.loadConfig();
  h.app.navigate('templates');
  assert.equal(h.document.querySelectorAll('textarea')[1].value, 'Saved leave');
  assert.equal(h.app.isDirty(), false);
});

for (const kind of ['rule', 'command']) {
  for (const action of ['add', 'remove']) {
    test(`${kind} structural ${action} marks the editor dirty`, async () => {
      const { app, elements } = harness();
      if (kind === 'rule') await app.editRule({ name: 'Flood', rule_id: 'flood', effective: { params: {}, actions: [{ at: 1, action: 'warn' }] } });
      else await app.editCommand(null);
      assert.equal(app.isDirty(), false, 'opening the editor does not modify it');
      const panel = elements.find(n => n.classList.contains('modal-box'));
      assert.equal(Boolean(panel?.closest('.modal-overlay[role=dialog]')), true,
        'the editor is placed inside the accessible dialog');
      const button = action === 'add'
        ? elements.find(n => n.localName === 'button' && (n.textContent === '+ add step' || n.textContent === '+ add action'))
        : elements.find(n => n.localName === 'button' && /^Remove (action|step) 1$/.test(n.getAttribute('aria-label')));
      assert.ok(button);
      await fire(button, 'click', {});
      assert.equal(app.isDirty(), true);
    });
  }
}

async function ruleSaveHarness({ scope = 'global', override = false, legacyAck = false } = {}) {
  const calls = [];
  const failures = { put: false, lost: false, refresh: false };
  let receipt;
  let globalRule = { name: 'Mention spam', description: '', enabled: true, dry_run: true, params: {}, actions: [{ at: 1, action: 'warn', duration_minutes: 0, delete_days: 0, reason: '' }], whitelist_roles: [], whitelist_channels: [], whitelist_users: [], skip_moderators: false, include_channels: [], log_automod: true, open_case: true };
  let guildRule = override ? structuredClone(globalRule) : null;
  const snapshot = () => ({ rules: [{
    rule_id: 'mention_spam', name: 'Mention spam', global: globalRule,
    guild_override: guildRule, effective: guildRule || globalRule,
  }] });
  const h = harness(async (url, options) => {
    if (url.endsWith('/server-names')) return response({ roles: [], channels: [] });
    const body = options.body && JSON.parse(options.body);
    calls.push({ url, method: options.method, body, headers: options.headers });
    if (options.method === 'PUT') {
      if (options.headers['x-jmodguard-save-lookup'] === '1' && receipt) return response(receipt);
      if (failures.put) throw new Error('write refused');
      if (body.scope === 'global') globalRule = body.data;
      else guildRule = body.data;
      if (body.clear_guild_override) guildRule = null;
      receipt = legacyAck ? { ok: true } : { ok: true, config_patch: { kind: 'rule', id: 'mention_spam', scope: body.scope, value: body.data, cleared_guild_override: !!body.clear_guild_override } };
      if (failures.lost) throw new Error('lost acknowledgement');
      return response(receipt);
    } else if (options.method === 'DELETE') {
      guildRule = null;
      return response({ ok: true, config_patch: { kind: 'rule', id: 'mention_spam', scope: 'guild', value: null } });
    } else {
      if (failures.refresh) throw new Error('refresh unavailable');
      return response(snapshot());
    }
  });
  h.app.state.me.is_bot_owner = true;
  h.app.state.config = structuredClone(snapshot());
  h.app.navigate('rules');
  await h.app.editRule(h.app.state.config.rules[0]);
  const content = h.nodes.get('#content');
  const modal = h.document.querySelector('.modal-overlay');
  const scopeInput = findNode(modal, (n) => n.localName === 'select' && Array.from(n.children).some((c) => c.getAttribute("value") === 'global'));
  scopeInput.value = scope;
  const enabled = findNode(modal, (n) => n.getAttribute("type") === 'checkbox');
  const save = findNode(modal, (n) => n.localName === 'button' && n.textContent === 'Save');
  const cancel = findNode(modal, (n) => n.textContent === 'Cancel');
  return { ...h, calls, failures, content, modal, enabled, save, cancel, snapshot, replaceOverride: rule => { guildRule = rule; } };
}

test('recovered global rule save preserves a newer guild override without another mutation', async () => {
  const h = await ruleSaveHarness({override: true});
  h.failures.lost = true;
  await fire(h.enabled, 'change', { target: { checked: false } });
  await fire(h.save, 'click');
  assert.equal(h.modal.isConnected, true);
  const newer = {...h.snapshot().rules[0].global, enabled: true, name: 'newer override'};
  h.replaceOverride(newer);
  await fire(h.save, 'click');
  assert.deepEqual(h.calls.map(c => c.method), ['PUT', 'PUT', 'POST']);
  assert.equal(h.calls[1].headers['x-jmodguard-save-lookup'], '1');
  assert.equal(h.calls[1].headers['x-jmodguard-save'], h.calls[0].headers['x-jmodguard-save']);
  assert.equal(h.app.state.config.rules[0].guild_override.name, 'newer override');
  assert.equal(h.app.state.config.rules[0].effective.enabled, true);
  assert.equal(h.app.isBusy(), false);
});

test('recovered global rule save with failed reconciliation stays unavailable through Retry', async () => {
  const h = await ruleSaveHarness();
  h.failures.lost = h.failures.refresh = true;
  await fire(h.enabled, 'change', { target: { checked: false } });
  await fire(h.save, 'click');
  await fire(h.save, 'click');
  assert.deepEqual(h.calls.map(c => c.method), ['PUT', 'PUT', 'POST']);
  assert.equal(h.app.state.config, null);
  assert.match(textOf(h.content), /Configuration unavailable/);
  assert.equal(h.app.isBusy(), false);
  h.failures.refresh = false;
  const retry = findNode(h.content, n => n.textContent === 'Retry');
  assertAccessible(retry);
  await fire(retry, 'click');
  assert.equal(h.app.state.config.rules[0].effective.enabled, false);
  assert.deepEqual(h.calls.map(c => c.method), ['PUT', 'PUT', 'POST', 'POST']);
});

test('a refused rule PUT retains the checkbox draft and never deletes an override', async () => {
  const h = await ruleSaveHarness();
  h.failures.put = true;
  await fire(h.enabled, 'change', { target: { checked: false } });
  await fire(h.save, 'click', {});
  assert.deepEqual(h.calls.map((c) => c.method), ['PUT']);
  assert.equal(h.modal.isConnected, true);
  assert.match(h.toast().textContent, /write refused/);
  assertAccessible(h.toast());
  assert.equal(h.app.state.config.rules[0].effective.enabled, true);
  assert.equal(h.app.isBusy(), false);
  h.failures.put = false;
  await fire(h.save, 'click', {});
  assert.equal(h.calls.filter((c) => c.method === 'PUT')[1].body.data.enabled, false);
  assert.equal(h.app.state.config.rules[0].effective.enabled, false);
});

test('a successful global rule save acknowledges both atomic effects without a config reload', async () => {
  const h = await ruleSaveHarness({ override: true });
  await fire(h.enabled, 'change', { target: { checked: false } });
  await fire(h.save, 'click', {});
  assert.deepEqual(h.calls.map((c) => c.method), ['PUT']);
  assert.equal(h.calls[0].body.scope, 'global');
  assert.equal(h.calls[0].body.clear_guild_override, true);
  assert.equal(h.app.state.config.rules[0].guild_override, null);
  assert.equal(h.app.state.config.rules[0].effective.enabled, false);
  assert.equal(h.modal.isConnected, false);
  assert.equal(h.toast().textContent, 'Rule saved');
});

test('a rule save without config_patch reloads authoritative configuration', async () => {
  const h = await ruleSaveHarness({ scope: 'guild', legacyAck: true });
  await fire(h.enabled, 'change', { target: { checked: false } });
  await fire(h.save, 'click', {});
  assert.deepEqual(h.calls.map((c) => c.method), ['PUT', 'POST']);
  assert.ok(h.calls[1].url.endsWith('/config'));
  assert.equal(h.app.state.config.rules[0].guild_override.enabled, false);
  assert.equal(h.app.state.config.rules[0].effective.enabled, false);
  assert.equal(h.modal.isConnected, false);
  assert.equal(h.toast().textContent, 'Rule saved');
});

test('a guild-only rule save does not run global override cleanup', async () => {
  const h = await ruleSaveHarness({ scope: 'guild' });
  await fire(h.enabled, 'change', { target: { checked: false } });
  await fire(h.save, 'click', {});
  assert.deepEqual(h.calls.map((c) => c.method), ['PUT']);
  assert.equal(h.calls[0].body.scope, 'guild');
  assert.equal(h.app.state.config.rules[0].global.enabled, true);
  assert.equal(h.app.state.config.rules[0].effective.enabled, false);
});

test('a refused command save retains its checkbox value for the next save', async () => {
  const calls = [];
  let refuse = true;
  const h = harness(async (url, options) => {
    if (String(url).includes('/config') || options.method === 'GET') return response({ commands: [] });
    if (String(url).endsWith('/server-names')) return response({ roles: [], channels: [] });
    calls.push(JSON.parse(options.body));
    if (refuse) throw new Error('write refused');
    return response({ ok: true });
  });
  h.app.state.config = { commands: [] };
  h.app.navigate('commands');
  await h.app.editCommand(null);
  const content = h.nodes.get('#content');
  const modal = h.document.querySelector('.modal-overlay');
  const name = findNode(modal, (n) => n.getAttribute("placeholder") === 'command name');
  name.value = 'hello';
  await fire(name, 'input');
  const enabled = findNode(modal, (n) => n.getAttribute("type") === 'checkbox');
  const save = findNode(modal, (n) => n.localName === 'button' && n.textContent === 'Save');
  await fire(enabled, 'change', { target: { checked: false } });
  await fire(save, 'click', {});
  assert.equal(modal.isConnected, true);
  assert.equal(h.app.isBusy(), false);
  refuse = false;
  await fire(save, 'click', {});
  assert.equal(calls.length, 2);
  assert.equal(calls[0].data.enabled, false);
  assert.equal(calls[1].data.enabled, false);
  assert.equal(modal.isConnected, false);
});

test('configuration mutations retain the loaded membership without refreshing or retrying', async () => {
  const calls = [];
  const { app } = harness(async (url, opts) => {
    calls.push({ url, opts });
    return { ok: false, status: 409, headers: { get: () => null }, text: async () => JSON.stringify({ error: 'Membership changed' }) };
  });
  app.state.config = { enrollment_id: 'old-membership' };
  for (const [method, suffix] of [['PUT', 'settings'], ['PUT', 'rules/flood'], ['DELETE', 'rules/flood'], ['POST', 'badwords'], ['DELETE', 'badwords/1'], ['POST', 'commands'], ['PUT', 'commands/test'], ['DELETE', 'commands/test'], ['PUT', 'templates/edit'], ['DELETE', 'templates/edit'], ['POST', 'copy'], ['PUT', 'case-delete-roles'], ['DELETE', 'cases/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa']]) {
    const count = calls.length;
    const body = suffix === 'case-delete-roles' ? {roles: [], revision: '1'.repeat(32)} : {};
    await assert.rejects(app.api(`/api/guilds/${app.state.guildId}/${suffix}`, method, body), /Membership changed/);
    assert.equal(calls.length, count + 1);
    assert.equal(calls.at(-1).opts.headers['x-jmodguard-enrollment'], 'old-membership');
  }
  for (const path of ['/api/guilds/0/settings', `/api/guilds/${app.state.guilds[1].id}/settings`]) {
    await assert.rejects(app.api(path, 'PUT', {}));
    assert.equal(calls.at(-1).opts.headers['x-jmodguard-enrollment'], undefined);
  }
});

test('drafts survive retries only within the captured bot membership', async () => {
  for (const next of ['original', 'replacement']) {
    const h = templateDraftHarness();
    const draft = h.document.querySelectorAll('textarea')[1];
    draft.value = 'Old draft'; await fire(draft, 'input');
    await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Save'), 'click');
    h.recover(next);
    await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Retry'), 'click');
    assert.equal(h.document.querySelectorAll('textarea')[1].value, next === 'original' ? 'Old draft' : 'Saved leave');
    assert.equal(h.app.isDirty(), next === 'original');
  }
});

test('configuration reload discards live template drafts for a replacement membership', async () => {
  const h = templateDraftHarness();
  const draft = h.document.querySelectorAll('textarea')[1];
  draft.value = 'Old draft';
  await fire(draft, 'input');
  assert.equal(h.app.isDirty(), true);

  h.recover('replacement');
  assert.equal(await h.app.loadConfig(), true);
  await settle();

  assert.equal(h.app.state.config.enrollment_id, 'replacement');
  assert.equal(h.app.isDirty(), false);
  assert.equal(h.document.querySelectorAll('textarea')[1].value, 'Saved leave');
  assert.match(h.toast().textContent, /Bot membership changed/);
});

test('an async action cannot restore drafts into a replacement membership', async () => {
  const h = templateDraftHarness();
  const input = h.document.querySelectorAll('textarea')[1];
  input.value = 'Old draft'; await fire(input, 'input');
  await h.app.handleEvent(async () => {
    h.app.state.config = { ...h.app.state.config, enrollment_id: 'replacement' };
    h.app.renderTab();
  }, {});
  await settle();
  assert.equal(h.document.querySelectorAll('textarea')[1].value, 'Saved leave');
  assert.equal(h.app.isDirty(), false);
});

test('copy confirms the selected source and section before sending both page scopes', async () => {
  const calls = [];
  const prompts = [];
  let allowCopy = false;
  const cfg = { enrollment_id: 'destination', settings: { prefix: '!', bot_name: '' }, settings_override: {}, global_settings: { prefix: '!' } };
  const { app, elements } = harness(async (url, opts) => {
    calls.push({ url, opts });
    if (url.endsWith('/copy') && opts.method === 'POST') return response({ copied: ['settings'] });
    return response(url.includes('987654321098765433') ? { enrollment_id: 'selected-source' } : cfg);
  }, new Map(), new Map(), message => {
    prompts.push(message);
    return allowCopy;
  });
  app.state.config = cfg;
  app.state.tab = 'settings';
  app.renderTab();
  const source = elements.find(n => n.localName === 'select' && Array.from(n.options).some(option => option.textContent === 'Select a source server'));
  let copy = elements.find(n => n.localName === 'button' && n.textContent === 'Copy');
  source.value = app.state.guilds[1].id;
  await fire(copy, 'click', {});
  assert.equal(calls.filter((c) => c.url.endsWith('/copy')).length, 0, 'copy waits for an explicitly loaded source');
  await chooseOption(source, 'Second');
  assert.equal(calls.filter((c) => c.url.includes(app.state.guilds[1].id)).length, 1);
  const section = elements.find(n => n.localName === 'select' && Array.from(n.options).some(option => option.value === 'all'));
  section.value = 'settings'; await fire(section, 'change');
  const prefix = elements.find(n => n.localName === 'input' && n.value === '!');
  prefix.value = '?'; await fire(prefix, 'input');
  await fire(elements.find(n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  const restoredSource = elements.find(n => n.localName === 'select' && Array.from(n.options).some(option => option.textContent === 'Select a source server'));
  const restoredSection = elements.find(n => n.localName === 'select' && Array.from(n.options).some(option => option.value === 'all'));
  assert.equal(restoredSource.value, app.state.guilds[1].id);
  assert.equal(restoredSection.value, 'settings', 'unrelated save must not broaden the selected copy scope');
  copy = elements.find(n => n.localName === 'button' && n.textContent === 'Copy');
  await fire(copy, 'click', {});
  assert.equal(calls.some(c => c.opts.method === 'POST' && c.url.endsWith('/copy')), false,
    'declining the confirmation must send no copy request');
  assert.deepEqual(prompts, ['Copy settings from Second?']);

  allowCopy = true;
  await fire(copy, 'click', {});
  const sent = calls.find(c => c.opts.method === 'POST' && c.url.endsWith('/copy'));
  assert.equal(JSON.parse(sent.opts.body).from_enrollment_id, 'selected-source');
  assert.deepEqual(JSON.parse(sent.opts.body).sections, ['settings']);
  assert.equal(sent.opts.headers['x-jmodguard-enrollment'], 'destination');
  assert.equal(calls.filter(c => c.url.includes('987654321098765433')).length, 1, 'copy must not refresh the selected source token');
});

function queuedAction(state = 'pending') {
  return { id: 'job', guild_id: '987654321098765432', actor_id: '123456789012345678', enrollment_id: 'membership', state, action: {kind:'unban',user_id:'99'} };
}
const actionPath = '/api/guilds/987654321098765432/unban';

test('lost save acknowledgement retains identity across reload and only looks up the original save', async () => {
  const calls = [], session = new Map();
  const path = '/api/guilds/987654321098765432/badwords';
  const first = harness(async (_, opts) => { calls.push(opts); throw new Error('lost response'); }, new Map(), session);
  first.app.state.config = { enrollment_id: 'membership' };
  await assert.rejects(first.app.api(path, 'POST', {pattern: 'once', scope: 'guild'}), /lost response/);
  assert.equal(session.size, 1);
  const next = harness(async (_, opts) => { calls.push(opts); return response({ok: true, id: 7}); }, new Map(), session);
  next.app.state.config = { enrollment_id: 'membership' };
  const saved = await next.app.api(path, 'POST', {scope: 'guild', pattern: 'once'});
  assert.equal(saved.id, 7);
  assert.match(calls[0].headers['x-jmodguard-save'], /^[0-9a-f]{64}$/);
  assert.equal(calls[1].headers['x-jmodguard-save'], calls[0].headers['x-jmodguard-save']);
  assert.equal(calls[0].headers['x-jmodguard-save-lookup'], '0');
  assert.equal(calls[1].headers['x-jmodguard-save-lookup'], '1');
  assert.equal(session.size, 0);
});

test('pending save preserves the draft and retry queries the result', async () => {
  const calls = [];
  const word = {id: 8, guild_id: '987654321098765432', pattern: 'pending', note: null};
  const config = {enrollment_id: 'membership', settings: {}, rules: [], commands: [], log_channels: [], badwords: []};
  const h = harness(async (url, opts) => {
    if (url.endsWith('/config')) return response({...config, badwords: [word]});
    calls.push(opts);
    return calls.length === 1
      ? {ok: true, status: 202, headers: {get: () => null}, text: async () => JSON.stringify({code: 'save_pending', error: 'Save accepted and still pending. Retry to check its result.'})}
      : response({ok: true, id: 8});
  });
  h.app.state.config = config;
  h.app.state.tab = 'badwords';
  h.app.renderTab();
  const pattern = h.document.querySelector('textarea');
  pattern.value = 'pending'; await fire(pattern, 'input');
  const add = () => [...h.document.querySelectorAll('button')].find(button => button.textContent === 'Add');
  await fire(add(), 'click');
  assert.equal(h.document.querySelector('textarea').value, 'pending');
  assert.equal(h.app.isDirty(), true);
  assert.match(h.toast().textContent, /accepted and still pending/);
  assert.doesNotMatch(h.toast().textContent, /added|failed/i);
  assert.equal(h.session.size, 1);
  await fire(add(), 'click');
  assert.equal(h.app.state.config.badwords.length, 1);
  assert.equal(h.app.state.config.badwords[0].id, 8);
  assert.equal(calls[1].headers['x-jmodguard-save-lookup'], '1');
});

test('retrieved save refreshes configuration instead of appending its old patch again', async () => {
  const session = new Map(), path = '/api/guilds/987654321098765432/badwords';
  const first = harness(async () => {throw new Error('lost');}, new Map(), session);
  first.app.state.config = {enrollment_id: 'membership'};
  await assert.rejects(first.app.api(path, 'POST', {words: 'once', scope: 'guild', note: null}));
  const word = {id: 7, guild_id: '987654321098765432', pattern: 'once', note: null};
  const config = {enrollment_id: 'membership', settings: {}, rules: [], commands: [], log_channels: [], badwords: [word]};
  let reads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/config')) {reads++; return response(config);}
    return response({ok: true, id: 7, config_patch: {kind: 'badword', operation: 'add', value: word}});
  }, new Map(), session);
  h.app.state.config = structuredClone(config);
  h.app.state.tab = 'badwords';
  h.app.renderTab();
  const pattern = h.document.querySelector('textarea');
  pattern.value = 'once'; await fire(pattern, 'input');
  const add = [...h.document.querySelectorAll('button')].find(button => button.textContent === 'Add');
  await fire(add, 'click');
  await settle();
  assert.equal(reads, 1, 'a historical acknowledgement must refresh the current configuration');
  assert.equal(h.app.state.config.badwords.length, 1);
  assert.equal(h.app.state.config.badwords[0].id, 7);
});

test('retrieved pre-apply expiry settles the save identity but uncertain failures retain it', async () => {
  const calls = [], path = '/api/guilds/987654321098765432/badwords';
  const h = harness(async (_, opts) => {
    calls.push(opts);
    if (calls.length === 1) throw new Error('lost acknowledgement');
    if (calls.length === 2) return {ok: false, status: 409, headers: {get: () => null}, text: async () => JSON.stringify({code: 'save_expired', error: 'Save expired before it was applied.'})};
    return response({ok: true, id: 9});
  });
  h.app.state.config = {enrollment_id: 'membership'};
  const save = () => h.app.api(path, 'POST', {scope: 'guild', pattern: 'once'});
  await assert.rejects(save(), /lost acknowledgement/);
  assert.equal(h.session.size, 1);
  await assert.rejects(save(), /expired/);
  assert.equal(h.session.size, 0, 'the definitive non-applied result settles the identity');
  await save();
  assert.deepEqual(calls.map(c => c.headers['x-jmodguard-save-lookup']), ['0', '1', '0']);
  assert.equal(calls[0].headers['x-jmodguard-save'], calls[1].headers['x-jmodguard-save']);
  assert.notEqual(calls[1].headers['x-jmodguard-save'], calls[2].headers['x-jmodguard-save']);
});

test('an unclassified save failure retains identity even when its message says expired', async () => {
  const calls = [];
  const h = harness(async (_, opts) => {
    calls.push(opts);
    return {ok: false, status: 400, headers: {get: () => null}, text: async () => JSON.stringify({error: 'request expired'})};
  });
  const save = () => h.app.api('/api/guilds/987654321098765432/badwords', 'POST', {pattern: 'once'});
  await assert.rejects(save(), /expired/);
  await assert.rejects(save(), /expired/);
  assert.equal(h.session.size, 1);
  assert.deepEqual(calls.map(c => c.headers['x-jmodguard-save-lookup']), ['0', '1']);
  assert.equal(calls[0].headers['x-jmodguard-save'], calls[1].headers['x-jmodguard-save']);
});

test('save identity cannot move to a replacement membership or dispatch without storage', async () => {
  const session = new Map();
  const path = '/api/guilds/987654321098765432/badwords';
  const first = harness(async () => {throw new Error('lost');}, new Map(), session);
  first.app.state.config = {enrollment_id: 'old'};
  await assert.rejects(first.app.api(path, 'POST', {pattern: 'once'}));
  let calls = 0;
  const next = harness(async () => {calls++;}, new Map(), session, () => false);
  next.app.state.config = {enrollment_id: 'replacement'};
  await assert.rejects(next.app.api(path, 'POST', {pattern: 'once'}), /not submitted/);
  assert.equal(calls, 0);
  const blocked = harness(async () => {calls++;}, new Map(), {get() {throw new Error('disabled');}});
  blocked.app.state.config = {enrollment_id: 'membership'};
  await assert.rejects(blocked.app.api(path, 'POST', {pattern: 'once'}), /session storage/);
  assert.equal(calls, 0);
});

test('lost action acknowledgment reuses request and membership across reload', async () => {
  const calls = [], session = new Map();
  const first = harness(async (_,opts) => { calls.push(opts); throw new Error('lost response'); }, new Map(), session);
  first.app.state.config = { enrollment_id:'membership' };
  await assert.rejects(first.app.submitBotAction(actionPath, 'POST', {user_id:'99',reason:'test'}), /lost response/);
  assert.equal(session.size,1);
  const next = harness(async (_,opts) => { calls.push(opts); return response(queuedAction()); },new Map(),session);
  next.app.state.config = { enrollment_id:'membership' };
  await next.app.submitBotAction(actionPath,'POST',{reason:'test',user_id:'99'});
  assert.equal(JSON.parse(calls[0].body).request_id, JSON.parse(calls[1].body).request_id);
  assert.equal(calls[1].headers['x-jmodguard-enrollment'],'membership');
  assert.equal(session.size,0);
  assert.match(next.toast().textContent,/queued/);
  assert.doesNotMatch(next.toast().textContent,/completed|Unbanned/);
});

test('saved action cannot move to replacement membership; clearing never submits', async () => {
  const session = new Map();
  const first = harness(async () => { throw new Error('lost'); },new Map(),session);
  first.app.state.config = { enrollment_id:'old' };
  await assert.rejects(first.app.submitBotAction(actionPath,'POST',{user_id:'99'}));
  for (const accept of [false,true]) {
    let calls=0;
    const next=harness(async()=>{calls++; return response(queuedAction());},new Map(),session,()=>accept);
    next.app.state.config={enrollment_id:'replacement'};
    await assert.rejects(next.app.submitBotAction(actionPath,'POST',{user_id:'99'}),/not submitted/);
    assert.equal(calls,0);
    assert.equal(session.size,accept?0:1);
  }
});

test('expired or invalid action recovery clears only after explicit acknowledgment', async () => {
  for (const [status,code] of [[410,'action_request_expired'],[400,'action_request_invalid'],[409,'action_enrollment_changed']]) {
    let calls=0;
    const h=harness(async()=>{calls++;return {ok:false,status,headers:{get:()=>null},text:async()=>JSON.stringify({error:'rejected',code})};});
    h.app.state.config={enrollment_id:'membership'};
    await assert.rejects(h.app.submitBotAction(actionPath,'POST',{user_id:'99'}),/Saved request cleared/);
    assert.equal(calls,1);
    assert.equal(h.session.size,0);
  }
});

test('invalid action acknowledgments retain request identity; unavailable storage prevents dispatch', async () => {
  for (const job of [{}, {...queuedAction(),enrollment_id:'other'}, {...queuedAction(),guild_id:'other'}, {...queuedAction(),actor_id:'other'}]) {
    const h=harness(async()=>response(job));
    h.app.state.config={enrollment_id:'membership'};
    await assert.rejects(h.app.submitBotAction(actionPath,'POST',{user_id:'99'}),/acknowledgment was invalid/);
    assert.equal(h.session.size,1);
  }
  let calls=0;
  const h=harness(async()=>{calls++;},new Map(),{get(){throw new Error('disabled');}});
  h.app.state.config={enrollment_id:'membership'};
  await assert.rejects(h.app.submitBotAction(actionPath,'POST',{user_id:'99'}),/session storage/);
  assert.equal(calls,0);
});

test('actions refresh only on demand and cancellation includes membership', async () => {
  const calls=[];
  const h=harness(async(url,opts)=>{calls.push({url,opts});return response(opts.method==='DELETE'?{ok:true}:[queuedAction()]);});
  h.app.state.config={enrollment_id:'membership'};
  h.app.tabActions();
  await settle();
  assert.equal(calls.length,1);
  assert.equal(calls[0].opts.method,'POST');
  assert.equal(calls[0].opts.headers['x-jmodguard-enrollment'],'membership');
  const notes=h.elements.find(n=>n.localName==='details'&&n.classList.contains('good-to-know'));
  assert.equal(notes.open,false);
  assert.match(textOf(notes),/Cancel stops requests that haven't started/);
  assert.match(textOf(notes),/Force-cancel clears a stuck log-channel request/);
  const cancel=h.elements.find(n=>n.localName==='button'&&n.getAttribute('aria-label')==='Cancel');
  await fire(cancel, 'click', {});
  assert.equal(calls[1].opts.method,'DELETE');
  assert.equal(calls[1].opts.headers['x-jmodguard-enrollment'],'membership');
  assert.equal(calls[2].opts.method,'POST');
  const refresh=h.elements.find(n=>n.localName==='button'&&n.textContent==='Refresh');
  await fire(refresh, 'click', {});
  assert.equal(calls.length,4);
});

test('claimed and stuck log-channel actions expose recovery cancel', async () => {
  const jobs = [
    queuedAction('claimed'),
    { ...queuedAction('running'), id: 'unban-run', action: { kind: 'unban', user_id: '99' } },
    { ...queuedAction('running'), id: 'log-run', action: { kind: 'set_log_channel', event: 'member_join', channel_id: '1' } },
    { ...queuedAction('uncertain'), id: 'log-unk', action: { kind: 'set_log_channel', event: 'member_ban', channel_id: null } },
    { ...queuedAction('failed'), id: 'failed', action: { kind: 'set_log_channel', event: 'member_leave', channel_id: '1' } },
  ];
  let confirms = 0;
  const calls = [];
  const h = harness(
    async (url, opts) => { calls.push({ url, opts }); return response(opts.method === 'DELETE' ? { ok: true } : jobs); },
    new Map(),
    new Map(),
    () => { confirms += 1; return true; },
  );
  h.app.state.config = { enrollment_id: 'membership' };
  h.app.tabActions();
  await settle();
  const controls = h.elements.filter((n) => n.localName === 'button' && (n.getAttribute('aria-label') === 'Cancel' || n.getAttribute('aria-label') === 'Force cancel'));
  assert.deepEqual(controls.map((n) => n.getAttribute('aria-label')), ['Cancel', 'Force cancel', 'Force cancel']);
  await fire(controls[0], 'click', {});
  assert.equal(confirms, 0);
  assert.equal(calls[1].opts.method, 'DELETE');
  assert.match(calls[1].url, /\/actions\/job$/);
  await fire(controls[1], 'click', {});
  assert.equal(confirms, 1);
  assert.equal(calls[3].opts.method, 'DELETE');
  assert.match(calls[3].url, /\/actions\/log-run$/);
});

test('moderation and member reads send the loaded page membership including query-string routes', async () => {
  const calls = [];
  const h = harness(async (url, opts) => { calls.push({url,opts}); return response({}); });
  h.app.state.config = { enrollment_id: 'page-membership' };
  for (const suffix of ['events?event=member_ban&user=123', 'bans?limit=100', 'stats', 'cases', 'cases/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'case-delete-roles', 'members?q=test-member-1', 'members/10002/history', 'member-sync']) {
    await h.app.api(`/api/guilds/${h.app.state.guildId}/${suffix}`);
    assert.equal(calls.at(-1).opts.headers['x-jmodguard-enrollment'], 'page-membership');
  }
  await h.app.api('/api/guilds/987654321098765433/stats');
  assert.equal(calls.at(-1).opts.headers['x-jmodguard-enrollment'], undefined);
  h.app.state.config = null;
  await h.app.api(`/api/guilds/${h.app.state.guildId}/stats`);
  assert.equal(calls.at(-1).opts.headers['x-jmodguard-enrollment'], undefined);
  assert.equal(calls.length, 11, 'reads must not silently load a new membership');
});

test('individual configuration GETs retain loaded membership without rebinding global or foreign scopes', async () => {
  const calls = [];
  const h = harness(async (url, opts) => { calls.push({url, opts}); return response({}); });
  h.app.state.config = { enrollment_id: 'loaded-config-membership' };
  const routes = ['rules/spam?probe=1', 'badwords', 'commands', 'commands/test', 'templates', 'templates/message_edit', 'logchannels', 'logchannels/message_edit'];
  for (const route of routes) {
    await h.app.api(`/api/guilds/${h.app.state.guildId}/${route}`);
    assert.equal(calls.at(-1).opts.headers['x-jmodguard-enrollment'], 'loaded-config-membership');
  }
  for (const guild of ['0', '987654321098765433']) {
    await h.app.api(`/api/guilds/${guild}/commands`);
    assert.equal(calls.at(-1).opts.headers['x-jmodguard-enrollment'], undefined);
  }
  h.app.state.config = null;
  await h.app.api(`/api/guilds/${h.app.state.guildId}/commands`);
  assert.equal(calls.at(-1).opts.headers['x-jmodguard-enrollment'], undefined);
  assert.equal(calls.length, routes.length + 3);
});

test('log filter saves use the loaded guild enrollment', async () => {
  const calls = [];
  const h = harness(async (url, opts) => { calls.push({ url, opts }); return response({ ignore: { users: ['123'], channels: ['456'] } }); });
  h.app.state.config = { enrollment_id: 'loaded-config-membership' };
  await h.app.api(`/api/guilds/${h.app.state.guildId}/logfilters/message_edit`, 'PUT', { users: ['123'], channels: ['456'] });
  assert.equal(calls[0].opts.headers['x-jmodguard-enrollment'], 'loaded-config-membership');
  assert.deepEqual(JSON.parse(calls[0].opts.body), { users: ['123'], channels: ['456'] });
});


// Exercise the mounted production editor and inspect its actual configuration PUT.
for (const [id, params, fields, expected] of [
  ['mention_spam', {window_secs: 10, max_mentions_in_window: 5, max_everyone_mentions: 0},
    [['Window (seconds)', '12'], ['Maximum mentions in window', '7']],
    {window_secs: 12, max_mentions_in_window: 7}],
  ['new_member_url', {grace_secs: 120}, [['Seconds after joining', '180']], {grace_secs: 180}],
  ['badword', {legacy_setting: true}, [], {legacy_setting: true}],
  ['invite', {allowlist_codes: ['Old-Code'], allowlist_guilds: ['9007199254740993']},
    [['Allowed invite codes (comma-separated)', ' New-Code, second-code, , ']],
    {allowlist_codes: ['New-Code', 'second-code']}],
  ['velocity', {window_secs: 10, max_messages: 8},
    [['Window (seconds)', '15'], ['Maximum messages in window', '1023']],
    {window_secs: 15, max_messages: 1023}],
  ['account_age', {min_age_days: 3}, [['Minimum account age (days)', '5']], {min_age_days: 5}],
]) {
  test(`built-in ${id} saves typed detection fields without a JSON editor`, async () => {
    const calls = [];
    const h = harness(async (url, options) => {
      if (options.method === 'PUT') calls.push({url, body: JSON.parse(options.body)});
      return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: []});
    });
    const action = {at: 1, action: 'warn', duration_minutes: 0, delete_days: 0, reason: 'Keep reason'};
    const modal = await h.app.editRule({name: id, rule_id: id, effective: {
      enabled: true, dry_run: true, params, actions: [action], skip_moderators: true,
      whitelist_roles: ['9007199254740993'], whitelist_channels: ['9007199254740995'],
      whitelist_users: ['9007199254740997'], include_channels: ['9007199254740999'],
    }});
    assert.doesNotMatch(textOf(modal), /Parameters \(JSON\)/);
    assert.equal(modal.querySelector('textarea'), null);
    assert.ok(modal.querySelector('.escalation-step'), 'escalation rules show strike rows');
    const save = findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save');
    for (const [label, value] of fields) {
      const labelNode = findNode(modal, n => n.localName === 'label' && textOf(n) === label);
      const input = labelNode?.control;
      assert.ok(input, label);
      assert.equal(input.type, id === 'invite' ? 'text' : 'number');
      if (label === 'Maximum messages in window') {
        assert.equal(input.max, '1023');
        input.value = '1024';
        await fire(input, 'input');
        await fire(save, 'click');
        assert.equal(calls.length, 0, 'oversized count must not reach the API');
        assert.match(textOf(h.document.body), /Maximum messages in window must be 0–1023/);
      }
      input.value = value;
      await fire(input, 'input');
    }
    const enabled = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Enabled').control;
    await fire(enabled, 'change', {target: {checked: false}});
    const dryRun = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Dry-run (log only)').control;
    await fire(dryRun, 'change', {target: {checked: false}});
    await fire(save, 'click');
    assert.equal(calls.length, 1);
    assert.equal(calls[0].url, `/api/guilds/${h.app.state.guildId}/rules/${id}`);
    assert.equal(calls[0].body.scope, 'guild');
    assert.equal(calls[0].body.replace_velocity_limit, id === 'velocity' ? true : undefined);
    const saved = calls[0].body.data;
    assert.deepEqual(saved.params, expected);
    assert.deepEqual(saved.actions, [action]);
    assert.equal(saved.enabled, false);
    assert.equal(saved.dry_run, false);
    assert.equal(saved.skip_moderators, true);
    for (const key of ['whitelist_roles', 'whitelist_channels', 'whitelist_users', 'include_channels']) {
      assert.deepEqual(saved[key], {
        whitelist_roles: ['9007199254740993'], whitelist_channels: ['9007199254740995'],
        whitelist_users: ['9007199254740997'], include_channels: ['9007199254740999'],
      }[key]);
    }
  });
}

test('velocity editor keeps an unchanged legacy limit but refuses a new one above 1023', async () => {
  const calls = [];
  const h = harness(async (url, options) => {
    if (options.method === 'PUT') {
      calls.push({url, body: JSON.parse(options.body)});
      // The first save fails, so the server still stores the legacy limit.
      if (calls.length === 1) return {ok: false, status: 400, headers: {get: () => null}, text: async () => JSON.stringify({error: 'save failed'})};
    }
    return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: []});
  });
  const modal = await h.app.editRule({name: 'Message velocity', rule_id: 'velocity', effective: {
    enabled: true, dry_run: false, params: {window_secs: 10, max_messages: 5000},
    actions: [{at: 1, action: 'delete'}],
  }});
  const control = (label) => findNode(modal, n => n.localName === 'label' && textOf(n) === label).control;
  const save = findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save');
  const max = control('Maximum messages in window');
  max.value = '5001';
  await fire(max, 'input');
  await fire(save, 'click');
  assert.equal(calls.length, 0, 'a new oversized count must not reach the API');
  assert.match(textOf(h.document.body), /Maximum messages in window must be 0–1023/);

  // A failed save of a valid limit leaves the stored legacy limit in place.
  max.value = '1000';
  await fire(max, 'input');
  await fire(save, 'click');
  assert.equal(calls.length, 1);
  assert.equal(calls[0].body.data.params.max_messages, 1000);
  assert.equal(calls[0].body.replace_velocity_limit, true);

  max.value = '5000';
  await fire(max, 'input');
  const windowInput = control('Window (seconds)');
  windowInput.value = '15';
  await fire(windowInput, 'input');
  await fire(save, 'click');
  assert.equal(calls.length, 2);
  assert.deepEqual(calls[1].body.data.params, {window_secs: 15, max_messages: 5000});
  assert.equal(calls[1].body.replace_velocity_limit, undefined);
});

for (const legacy of [2 ** 53, 5000.5, '1', 1]) test(`velocity editor keeps an untouched legacy limit ${JSON.stringify(legacy)}`, async () => {
  const calls = [];
  const h = harness(async (url, options) => {
    if (options.method === 'PUT') calls.push({url, body: JSON.parse(options.body)});
    return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: []});
  });
  const modal = await h.app.editRule({name: 'Message velocity', rule_id: 'velocity', effective: {
    enabled: true, dry_run: false, params: {window_secs: 10, max_messages: legacy},
    actions: [{at: 1, action: 'delete'}],
  }});
  const control = (label) => findNode(modal, n => n.localName === 'label' && textOf(n) === label).control;
  const windowInput = control('Window (seconds)');
  windowInput.value = '15';
  await fire(windowInput, 'input');
  await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
  assert.equal(calls.length, 1);
  assert.deepEqual(calls[0].body.data.params, {window_secs: 15, max_messages: legacy});
  assert.equal(calls[0].body.replace_velocity_limit, undefined);
});

test('velocity promotion marks a replacement of the original browser number', async () => {
  let saved;
  const h = harness(async (_url, options) => {
    if (options.method === 'PUT') saved = JSON.parse(options.body);
    return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: []});
  });
  h.app.state.me.is_bot_owner = true;
  const effective = {
    enabled: true, dry_run: false, params: {window_secs: 10, max_messages: 1},
    actions: [{at: 1, action: 'delete'}],
  };
  const modal = await h.app.editRule({
    name: 'Message velocity', rule_id: 'velocity', effective, guild_override: effective,
  });
  const control = (label) => findNode(modal, n => n.localName === 'label' && textOf(n) === label).control;
  control('Applies to').value = 'global';
  const limit = control('Maximum messages in window');
  limit.value = '1';
  await fire(limit, 'input');
  await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
  assert.equal(saved.scope, 'global');
  assert.equal(saved.clear_guild_override, true);
  assert.equal(saved.replace_velocity_limit, true);
  assert.equal(saved.data.params.max_messages, 1);
});

for (const params of [{allowlist_guilds: ['9007199254740993']}, {allowlist_codes: []}]) {
  test(`invite editor saves an empty code list from ${Object.keys(params)[0]}`, async () => {
    let saved;
    const h = harness(async (_url, options) => {
      if (options.method === 'PUT') saved = JSON.parse(options.body).data;
      return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: []});
    });
    const modal = await h.app.editRule({name: 'Invite links', rule_id: 'invite', effective: {
      enabled: true, dry_run: true, params, actions: [{at: 1, action: 'delete'}],
    }});
    const input = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Allowed invite codes (comma-separated)')?.control;
    assert.ok(input);
    assert.equal(input.value, '', 'legacy guild IDs must never become invite codes');
    await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
    assert.deepEqual(saved.params, {allowlist_codes: []});
  });
}

for (const id of ['mention_spam', 'velocity']) {
  test(`built-in ${id} window bounds reject invalid saves and accept endpoints`, async () => {
    const calls = [];
    const h = harness(async (_url, options) => {
      if (options.method === 'PUT') calls.push(JSON.parse(options.body));
      return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: []});
    });
    for (const value of ['0', '601', '1', '600']) {
      const modal = await h.app.editRule({name: id, rule_id: id, effective: {
        enabled: true, dry_run: true, params: {}, actions: [{at: 1, action: 'log'}],
      }});
      const input = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Window (seconds)')?.control;
      assert.equal(input.min, '1');
      assert.equal(input.max, '600');
      input.value = value;
      await fire(input, 'input');
      const before = calls.length;
      await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
      if (['0', '601'].includes(value)) {
        assert.equal(calls.length, before, 'invalid window must not reach the API');
        assert.match(textOf(h.document.body), /1–600 seconds/);
        await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Cancel'), 'click');
      } else {
        assert.equal(calls.length, before + 1);
        assert.equal(calls.at(-1).data.params.window_secs, Number(value));
      }
    }
  });
}

for (const [stored, expected] of [
  ['broken', []], [true, []], [{code: 'object'}, []],
  [['keep', 123, null, false, {}, ['nested'], 'second'], ['keep', 'second']],
]) {
  test(`invite editor recovers malformed allowlist ${JSON.stringify(stored)}`, async () => {
    const calls = [];
    const h = harness(async (_url, options) => {
      if (options.method === 'PUT') calls.push(JSON.parse(options.body));
      return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: []});
    });
    const modal = await h.app.editRule({name: 'Invite links', rule_id: 'invite', effective: {
      enabled: true, dry_run: true, params: {allowlist_codes: stored}, actions: [{at: 1, action: 'log'}],
    }});
    const input = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Allowed invite codes (comma-separated)')?.control;
    assert.equal(input.value, expected.join(', '));
    await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
    assert.deepEqual(calls[0].data.params.allowlist_codes, expected);
  });
}

test('built-in numeric detection fields reject empty, negative and fractional values', async () => {
  const calls = [];
  const h = harness(async (_url, options) => {
    if (options.method === 'PUT') calls.push(JSON.parse(options.body));
    return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: []});
  });
  const modal = await h.app.editRule({name: 'Account age', rule_id: 'account_age', effective: {
    enabled: true, dry_run: true, params: {}, actions: [{at: 1, action: 'log'}],
  }});
  const input = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Minimum account age (days)')?.control;
  assert.ok(input);
  assert.equal(input.value, '3', 'missing keys use the bot default');
  for (const value of ['', '-1', '1.5', '9007199254740992']) {
    input.value = value;
    await fire(input, 'input');
    await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
    assert.equal(calls.length, 0, `invalid numeric value ${value} must not be sent`);
  }
  input.value = '0';
  await fire(input, 'input');
  await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
  assert.deepEqual(calls[0].data.params, {min_age_days: 0});
});

test('image rule UI can save test mode or delete-and-ban', async () => {
  const calls=[];
  const h=harness(async (url, options) => {
    if (options.method === 'PUT') calls.push(JSON.parse(options.body));
    return response({ settings:{}, rules:[], commands:[], log_channels:[], badwords:[] });
  });
  const legacy={ name:'Images', rule_id:'attachment_flood', effective:{ enabled:true, dry_run:false, params:{min_channels:2,min_attachments:2,window_secs:60,min_messages:2}, actions:[{at:1,action:'ban'}] } };
  assert.match(textOf(h.app.ruleCard(legacy)), /inactive/);
  const modal=await h.app.editRule(legacy);
  assert.equal(modal.querySelector('.escalation-step'), null, 'no strike ladder');
  const dryRun = findNode(modal,n=>n.localName==='label' && textOf(n).includes('Dry-run (log only)'));
  assert.equal(findNode(dryRun,n=>n.localName==='input').checked,true);
  const save=findNode(modal,n=>n.textContent === 'Save');
  await fire(save, 'click', {});
  assert.equal(calls.length,1);
  assert.equal(calls[0].data.dry_run,true);
  assert.deepEqual(calls[0].data.params,{mode:'exact_image_test',min_channels:2,min_attachments:2,window_secs:60});
  assert.deepEqual(calls[0].data.actions.map(a=>a.action),['log']);
  assert.equal(h.app.spamConfigured('attachment_flood', calls[0].data),true);
  assert.match(textOf(h.app.ruleCard({name:'Images',rule_id:'attachment_flood',effective:calls[0].data})), /dry-run/);
  assert.doesNotMatch(textOf(h.app.ruleCard({name:'Images',rule_id:'attachment_flood',effective:calls[0].data})), /log-only test/);
  calls[0].data.params.min_channels=1;
  assert.equal(h.app.spamConfigured('attachment_flood', calls[0].data),false);
  const punish=await h.app.editRule({name:'Images',rule_id:'attachment_flood',effective:{enabled:true,dry_run:true,params:{mode:'exact_image_test',min_channels:3,min_attachments:2,window_secs:60},actions:[{action:'log'}]}});
  const dryRunToggle = findNode(punish,n=>n.localName==='label' && textOf(n).includes('Dry-run (log only)'));
  findNode(dryRunToggle,n=>n.localName==='input' && n.getAttribute("type")==='checkbox').checked = false;
  await fire(findNode(punish,n=>n.textContent === 'Save'), 'click', {});
  assert.equal(calls.at(-1).data.dry_run,false);
  assert.equal(calls.at(-1).data.params.mode,'exact_image');
  assert.deepEqual(calls.at(-1).data.actions.map(a=>a.action),['delete','ban']);
  const back=await h.app.editRule({name:'Images',rule_id:'attachment_flood',effective:calls.at(-1).data});
  const backToggle = findNode(back,n=>n.localName==='label' && textOf(n).includes('Dry-run (log only)'));
  assert.equal(findNode(backToggle,n=>n.localName==='input').checked,false);
  findNode(backToggle,n=>n.localName==='input').checked=true;
  await fire(findNode(back,n=>n.textContent==='Save'), 'click', {});
  assert.equal(calls.at(-1).data.dry_run,true);
  assert.equal(calls.at(-1).data.params.mode,'exact_image_test');
  assert.deepEqual(calls.at(-1).data.actions.map(a=>a.action),['log']);
});

test('checkbox labels keep primary text color', () => {
  const css = fs.readFileSync(new URL('../frontend/style.css', import.meta.url), 'utf8');
  assert.match(css, /\.checkbox-label\s*\{[^}]*color:\s*var\(--text\)/);
});

// jsdom has no layout engine, so sidebar placement (#557) is measured in headless Firefox over
// WebDriver BiDi (no extra npm packages): the built app renders from a stub API and the test scrolls
// a tall page. CI must run it; a local host without Firefox or a WebUI build skips it.
const firefoxBinary = (process.env.PATH || '').split(path.delimiter).map(dir => path.join(dir, 'firefox'))
  .find(file => { try { fs.accessSync(file, fs.constants.X_OK); return true; } catch { return false; } });

async function serveBuiltApp(previewMode, guilds = [{ id: '200000000000000002', name: 'Guild' }], memberSync = {}, routes = () => false) {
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

async function launchFirefox(defaultFontSize, firstLaunchError) {
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'jmodguard-firefox-'));
  if (defaultFontSize) fs.writeFileSync(path.join(profile, 'user.js'), `user_pref("font.size.variable.x-western", ${defaultFontSize});\n`);
  // Own process group: Firefox's content processes are stopped with it.
  const child = spawn(firefoxBinary, ['--headless', '--no-remote', '--profile', profile, '--remote-debugging-port=0'],
    { detached: true, stdio: ['ignore', 'ignore', 'pipe'] });
  const exited = new Promise(resolve => { child.once('exit', resolve); child.once('error', resolve); });
  const stop = async () => {
    try { process.kill(-child.pid, 'SIGTERM'); } catch {}
    const timer = setTimeout(() => { try { process.kill(-child.pid, 'SIGKILL'); } catch {} }, 5000);
    await exited; clearTimeout(timer);
    fs.rmSync(profile, { recursive: true, force: true });
  };
  let endpoint;
  try {
    endpoint = await new Promise((resolve, reject) => {
      let output = '';
      // Keep the retry within the browser tests' existing timeout budgets.
      const deadline = AbortSignal.timeout(firstLaunchError ? 10000 : 30000);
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
    return launchFirefox(defaultFontSize, error);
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
    const send = (method, params) => new Promise((resolve, reject) => {
      const id = ++nextId;
      pending.set(id, { method, resolve, reject });
      socket.send(JSON.stringify({ id, method, params }));
    });
    await send('session.new', { capabilities: {} });
    // Firefox opens on privileged about:home, which current releases do not let WebDriver
    // drive without system access; an own tab starts as an ordinary about:blank page.
    const { context } = await send('browsingContext.create', { type: 'tab' });
    return {
      send, context,
      async close() {
        await new Promise(resolve => { socket.onclose = resolve; socket.close(); });
        await stop();
      },
    };
  } catch (error) {
    await stop();
    throw error;
  }
}

// Saves the theme before each new document's own scripts read it, so one navigation renders it.
const themeSeeds = {
  light: "() => localStorage.setItem('jmodguard.theme', 'light')",
  dark: "() => localStorage.setItem('jmodguard.theme', 'dark')",
};

async function seedTheme(browser, theme) {
  const functionDeclaration = themeSeeds[theme];
  assert.ok(functionDeclaration, `no preload seed for theme ${theme}`);
  const { script } = await browser.send('script.addPreloadScript', {
    functionDeclaration,
    contexts: [browser.context],
  });
  return script;
}

test('browser Back and Forward restore workspace pages, servers and case links', { timeout: 90000 }, async t => {
  const missing = !firefoxBinary ? 'Firefox is not available' : !fs.existsSync(new URL('../dist/frontend/app.js', import.meta.url)) ? 'WebUI not built' : null;
  if (missing) {
    assert.ok(!process.env.CI, `${missing}; CI requires this browser check`);
    return t.skip(missing);
  }
  const domEvent = globalThis.Event;
  globalThis.Event = NodeEvent;
  let server, browser;
  t.after(async () => {
    await browser?.close();
    if (server) await new Promise(resolve => server.close(resolve));
    globalThis.Event = domEvent;
  });
  const guilds = [
    { id: '200000000000000002', name: 'First server' },
    { id: '200000000000000003', name: 'Second server' },
  ];
  server = await serveBuiltApp(() => false, guilds, {}, (url, json, res) => {
    if (url.pathname === '/before-workspace') {
      res.writeHead(200, { 'content-type': 'text/html' });
      res.end('<title>Before workspace</title>');
    } else if (url.pathname.endsWith('/config')) {
      json({ enrollment_id: 'e1', settings: { prefix: '!' }, global_settings: { prefix: '!' },
        rules: [], commands: [], log_channels: [], badwords: [] });
    } else if (url.pathname.endsWith('/cases')) {
      json({ cases: [CASE_ID], summaries: { [CASE_ID]: caseRecord() } });
    } else if (url.pathname.endsWith(`/cases/${CASE_ID}`)) {
      json({ case: caseRecord(), names: caseNames });
    } else {
      return false;
    }
    return true;
  });
  browser = await launchFirefox();
  const origin = `http://127.0.0.1:${server.address().port}`;
  const open = url => browser.send('browsingContext.navigate', { context: browser.context, url, wait: 'complete' });
  const read = async expression => {
    const result = await browser.send('script.evaluate', {
      target: { context: browser.context }, awaitPromise: true, expression,
    });
    assert.equal(result.type, 'success', result.exceptionDetails?.text);
    return result.result.value;
  };
  const wait = async (expression, message) => assert.equal(await read(`(async () => {
    for (let frame = 0; frame < 180; frame++) {
      if (${expression}) return true;
      await new Promise(resolve => requestAnimationFrame(resolve));
    }
    return false;
  })()`), true, message);
  const node = selector => `document.querySelector(${JSON.stringify(selector)})`;
  const click = async selector => {
    await wait(node(selector), `expected ${selector}`);
    await read(`${node(selector)}.click()`);
  };
  const page = hub => `${node(`[data-hub="${hub}"]`)}?.getAttribute('aria-current')`;
  const tab = name => `${node(`[data-tab="${name}"]`)}?.getAttribute('aria-current') === 'page'`;
  const dialog = node('.case-view');
  const search = node('#content input[type="search"]');
  const query = name => `new URLSearchParams(location.search).get(${JSON.stringify(name)})`;

  await open(`${origin}/before-workspace`);
  await open(`${origin}/`);
  await click('.skip-link');
  assert.equal(await read('document.activeElement.id'), 'content', 'the skip link focuses the workspace');
  await click('[data-hub="analytics"]');
  await browser.send('browsingContext.traverseHistory', { context: browser.context, delta: -1 });
  await wait(`${page('command')} && location.pathname === '/'`, 'Back after changing pages must return to the first workspace page');
  await read('history.forward()');
  await wait(page('analytics'), 'Forward must restore Analytics');

  await click('[data-hub="records"]');
  await click('[data-tab="cases"]');
  await wait(search, 'Cases loads list filters');
  const size = '[...document.querySelectorAll("#content label")].find(label => label.firstChild?.textContent === "Rows per page")?.control';
  await wait(`(${size})?.value === '50'`, 'the first server starts at 50 rows');
  await click('[aria-label="Second server"]');
  await wait(`${query('guild')} === '${guilds[1].id}' && (${size})?.value === '50'`, 'the second server starts at the default');
  await read(`const select = ${size}; select.value = '100'; select.dispatchEvent(new Event('change', { bubbles: true }));`);
  await wait(`${query('page_size')} === '100'`, 'changing the second server size updates the URL');
  await read('history.back()');
  await wait(`${query('guild')} === '${guilds[0].id}' && (${size})?.value === '50'`, 'Back restores the first server size');
  await read('history.forward()');
  await wait(`${query('guild')} === '${guilds[1].id}' && (${size})?.value === '100'`, 'Forward restores the second server size');
  await read('history.back()');
  await wait(`${query('guild')} === '${guilds[0].id}' && (${size})?.value === '50'`, 'the first server keeps 50 rows');
  await read(`Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(${search}, 'lookup');
    ${search}.dispatchEvent(new Event('input', { bubbles: true }))`);
  await wait(`${query('q')} === 'lookup'`, 'the Cases filter updates the current URL');
  await click(`[aria-label="Open case ${CASE_ID}"]`);
  const caseQuery = `${query('case')} === '${CASE_ID}'`;
  await wait(`${dialog} && ${caseQuery}`, 'the opened case has its own URL');
  await read('history.back()');
  await wait(`${tab('cases')} && !${dialog} && ${search}?.value === 'lookup'`, 'Back closes the case and restores the Cases filter');
  await read('history.forward()');
  await wait(`${dialog} && ${caseQuery}`, 'Forward reopens the case');

  const caseUrl = await read('location.href');
  await click('[aria-label="Close case"]');
  await wait(`!${dialog} && !${query('case')}`, 'Close removes the case from the list URL');
  await read('history.back()');
  await wait(`${dialog} && ${caseQuery}`, 'Back from the list reopens the explicitly closed case');
  await read('history.forward()');
  await wait(`!${dialog} && !${query('case')}`, 'Forward returns to the list after an explicit Close');
  await click('[aria-label="Second server"]');
  const secondGuildQuery = `${query('guild')} === '${guilds[1].id}'`;
  await wait(`${secondGuildQuery} && ${search}?.value === ''`, 'the new server has its own Cases view');
  await read('history.back()');
  await wait(`${query('guild')} === '${guilds[0].id}' && ${search}?.value === 'lookup'`, 'Back restores the previous server and its filter');
  await read('history.forward()');
  await wait(secondGuildQuery, 'Forward restores the second server');

  await click('[data-hub="config"]');
  await click('[data-tab="settings"]');
  const settingsUrl = await read('location.href');
  const setting = node('#content input[type="text"]');
  await wait(setting, 'Settings has an editable field');
  await read(`window.discardDraft = false; window.leavePrompts = 0;
    window.confirm = () => (++window.leavePrompts, window.discardDraft);
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(${setting}, 'unsaved');
    ${setting}.dispatchEvent(new Event('input', { bubbles: true }))`);
  await wait(`${node('#workspace-status')}.textContent === 'Unsaved changes'`, 'editing creates a draft');
  await read('history.back()');
  await wait(`window.leavePrompts === 1 && location.href === ${JSON.stringify(settingsUrl)}`, 'declining Back restores the current history entry');
  assert.equal(await read(`${setting}.value`), 'unsaved');
  await read('window.discardDraft = true; history.back()');
  await wait(`window.leavePrompts === 2 && ${page('config')} && !(${tab('settings')})`, 'accepting Back leaves Settings');
  await read('history.forward()');
  await wait(`${tab('settings')} && ${setting} && ${setting}.value !== 'unsaved'`, 'Forward returns to Settings with the draft discarded');

  await open(caseUrl);
  await wait(`${dialog} && ${caseQuery} && ${search}.value === 'lookup'`, 'a copied case URL overrides the last saved settings page');
  await browser.send('browsingContext.reload', { context: browser.context, wait: 'complete' });
  await wait(`${dialog} && ${caseQuery}`, 'refresh reopens the case');
  await open(`${origin}/before-workspace`);
  await open(settingsUrl);
  await wait(`${tab('settings')} && ${secondGuildQuery}`, 'a non-list URL restores its page and server');
  await browser.send('browsingContext.traverseHistory', { context: browser.context, delta: -1 });
  await wait("location.pathname === '/before-workspace'", 'Back can leave the workspace from its first entry');
});

test('a fragment-only preview stays read-only on the round trip through Administration', { timeout: 60000 }, async t => {
  if (!firefoxBinary || !fs.existsSync(new URL('../dist/frontend/app.js', import.meta.url))) {
    assert.ok(!process.env.CI, 'CI requires Firefox and the built WebUI');
    return t.skip('Firefox or the built WebUI is unavailable');
  }
  const domEvent = globalThis.Event;
  globalThis.Event = NodeEvent;
  let server, browser;
  t.after(async () => {
    await browser?.close();
    if (server) await new Promise(resolve => server.close(resolve));
    globalThis.Event = domEvent;
  });
  const preview = 'fixture-preview';
  const calls = [];
  server = await serveBuiltApp(() => false, undefined, {}, (url, json, _res, req) => {
    if (url.pathname !== '/api/me' && url.pathname !== '/api/updates') return false;
    const token = req.headers['x-jmodguard-preview'];
    const previewActive = token === preview;
    calls.push([url.pathname, token]);
    if (url.pathname === '/api/updates') {
      if (previewActive) json({ error: 'preview is read-only' }, 403);
      else json({ components: [] });
    } else {
      json({
        user: { id: '42' }, guilds: [{ id: '10', name: 'Guild', access: previewActive ? 'dashboard' : 'manage' }],
        is_bot_owner: !previewActive, preview: previewActive ? { profile: 'moderator', guild_id: '10' } : null,
      });
    }
    return true;
  });
  browser = await launchFirefox();
  await browser.send('script.addPreloadScript', {
    functionDeclaration: '() => Object.defineProperty(window, "sessionStorage", { get() { throw new Error("storage disabled"); } })',
  });
  const address = server.address();
  const origin = `http://${address.address}:${address.port}`;
  const open = url => browser.send('browsingContext.navigate', { context: browser.context, url, wait: 'complete' });
  const read = async (selector, resultExpression) => {
    const { result } = await browser.send('script.evaluate', {
      target: { context: browser.context }, awaitPromise: true, expression: `(async () => {
        for (let i = 0; i < 100; i++) {
          const element = document.querySelector(${JSON.stringify(selector)});
          if (element) return ${resultExpression};
          await new Promise(resolve => setTimeout(resolve, 50));
        }
        return null;
      })()`,
    });
    return result.value;
  };
  const dashboardHubs = 'command,analytics,records';
  const hubs = () => read('#hub-nav', '[...element.querySelectorAll("[data-hub]")].map(hub => hub.dataset.hub).join(",")');
  await open(`${origin}/#preview=${preview}`);
  assert.equal(await hubs(), dashboardHubs);
  await open(`${origin}/administration/index.html#preview=${preview}`);
  const back = await read('#content section a', 'element.href');
  assert.ok(back, 'the denied Administration page offers a workspace link');
  await open(back);
  assert.equal(await hubs(), dashboardHubs, 'return opens the same Dashboard-level navigation');
  assert.ok(await read('#preview-banner', 'element.textContent'));
  assert.equal(await read('#workspace-status', 'element.textContent'), 'Preview — changes disabled');
  assert.deepEqual(calls, [['/api/me', preview], ['/api/updates', preview], ['/api/me', preview]]);
});

// Scrolls a tall workspace page, then records where the pinned navigation and rail render.
const workspaceNavigationLayoutProbe = `(async () => {
  const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  const element = async selector => {
    for (let i = 0; i < 200; i++) {
      const match = document.querySelector(selector);
      if (match) return match;
      await new Promise(resolve => setTimeout(resolve, 50));
    }
    throw new Error('Missing ' + selector);
  };
  await element('#logout-btn');
  const preview = Boolean(document.querySelector('.preview-banner'));
  const hub = await element(preview ? '#hub-nav [data-hub="records"]' : '#hub-nav [data-hub="config"]');
  hub.click();
  await element('.sf-sub-bar');
  if (!preview) (await element('.sf-workbench')).style.minHeight = '1800px';
  const content = document.querySelector('#content');
  content.style.minHeight = '3000px';
  await frame();
  const box = selector => {
    const element = document.querySelector(selector);
    if (!element) return null;
    const { top, bottom } = element.getBoundingClientRect();
    return { top, bottom };
  };
  const initial = { rail: box('.sidebar'), header: box('.sf-hub-bar'), subBar: box('.sf-sub-bar'), content: box('#content') };
  scrollTo(0, 1200);
  await frame();
  const sidebar = document.querySelector('.sidebar');
  const railGuildTops = [...document.querySelectorAll('.sf-rail-guilds .sf-srv-btn')].map(el => Math.round(el.getBoundingClientRect().top));
  const result = { viewport: innerHeight, scrollY, position: getComputedStyle(sidebar).position,
    initial, ribbon: box('.sf-ribbon'), sidebar: box('.sidebar'), banner: box('.preview-banner'),
    header: box('.sf-hub-bar'), subBar: box('.sf-sub-bar'), inspector: box('.sf-wb-inspector'),
    railGuildDir: getComputedStyle(document.querySelector('.sf-rail-guilds')).flexDirection,
    railGuildRows: new Set(railGuildTops).size };
  sidebar.scrollTop = sidebar.scrollHeight;
  await frame();
  result.reachedFleet = box('[data-rail-fleet]');
  if (!preview && innerHeight >= 480) {
    const picker = await element('#guild-select');
    picker.click();
    const list = await element('#guild-select-list');
    await frame();
    const listRect = list.getBoundingClientRect();
    result.picker = box('#guild-select-list');
    result.pickerOnTop = list.contains(document.elementFromPoint(listRect.left + 10, listRect.top + 10));
    list.dispatchEvent(new KeyboardEvent('keydown', { key: 'End', bubbles: true }));
    await frame();
    const last = list.lastElementChild.querySelector('[role="option"]').getBoundingClientRect();
    result.pickerLastVisible = last.top >= listRect.top - 0.5 && last.bottom <= listRect.bottom + 0.5;
    result.pickerPageScroll = scrollY;
    list.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    await frame();

    const add = await element('.automod-rules .page-header-actions button');
    add.click();
    const dialog = await element('[role="dialog"]');
    await frame();
    result.dialogLabel = dialog.getAttribute('aria-label');
    result.dialogOnTop = ['.sf-ribbon', '.sf-hub-bar', '.sf-sub-bar'].every(selector => {
      const { left, width, top, height } = document.querySelector(selector).getBoundingClientRect();
      const hit = document.elementFromPoint(left + width / 2, top + height / 2);
      return hit?.closest('.mantine-Modal-root');
    });
    dialog.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    await frame();
  }

  document.querySelector('.skip-link').click();
  await frame();
  result.skipTarget = box('#content').top;
  const heading = document.createElement('h2');
  heading.id = 'navigation-layout-heading';
  heading.style.marginTop = '1000px';
  heading.textContent = 'More settings';
  content.append(heading);
  const link = document.createElement('a');
  link.href = '#' + heading.id;
  link.click();
  await frame();
  result.heading = box('#navigation-layout-heading');
  return JSON.stringify(result);
})()`;

test('workspace navigation and desktop rail stay in view while a tall page scrolls', { timeout: 180000 }, async t => {
  const missing = !firefoxBinary ? 'Firefox is not on PATH'
    : !fs.existsSync(new URL('../dist/frontend/app.js', import.meta.url)) ? 'dist/frontend is not built (npm run build --prefix tools/webui)' : null;
  if (missing) {
    assert.ok(!process.env.CI, `${missing}; CI requires this browser layout check`);
    t.skip(missing);
    return;
  }
  const domEvent = globalThis.Event;
  globalThis.Event = NodeEvent;
  let preview = false, server, browser;
  t.after(async () => {
    await browser?.close();
    if (server) await new Promise(resolve => server.close(resolve));
    globalThis.Event = domEvent;
  });
  const guilds = Array.from({ length: 12 }, (_, i) => ({ id: `2000000000000000${String(i + 10)}`, name: `Guild ${i + 1}` }));
  server = await serveBuiltApp(() => preview, guilds, {}, (url, json) => {
    if (!url.pathname.endsWith('/config')) return false;
    json({
      ...ANALYTICS_CONFIG,
      rules: [{ rule_id: 'spam', name: 'Spam filter', effective: { enabled: true, dry_run: true, params: {}, actions: [] } }],
    });
    return true;
  });
  browser = await launchFirefox();
  const within = (box, top, bottom, label) =>
    assert.ok(box && box.top >= top - 0.5 && box.bottom <= bottom + 0.5, `${label} ${JSON.stringify(box)} outside ${top}-${bottom}`);

  for (const [width, height, previewMode, shortScreen] of [
    [1280, 713, false, false], [1280, 480, false, false], [1280, 713, true, false], [1280, 480, true, false],
    [1280, 300, false, true], [1280, 300, true, true], [700, 713, false, false],
    [390, 713, false, false], [390, 713, true, false],
    [390, 480, false, false], [390, 480, true, false],
  ]) {
    preview = previewMode;
    const name = `${width}x${height}${previewMode ? ' preview' : ''}`;
    await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width, height } });
    await browser.send('browsingContext.navigate', { context: browser.context, url: `http://127.0.0.1:${server.address().port}/?layout=${width}-${height}-${previewMode}`, wait: 'complete' });
    const evaluation = await browser.send('script.evaluate', { expression: workspaceNavigationLayoutProbe, target: { context: browser.context }, awaitPromise: true });
    assert.equal(evaluation.type, 'success', `${name}: ${evaluation.exceptionDetails?.text}`);
    const layout = JSON.parse(evaluation.result.value);
    assert.ok(layout.scrollY >= 1100, `${name}: the workspace page must scroll (got ${layout.scrollY})`);
    const bannerBottom = layout.banner?.bottom ?? 0;
    if (layout.banner) assert.equal(layout.banner.top, 0, `${name}: the preview banner stays at the top`);
    within(layout.ribbon, bannerBottom, layout.viewport, `${name}: telemetry ribbon below banner`);
    within(layout.header, layout.ribbon.bottom, layout.viewport, `${name}: hub bar below ribbon`);
    within(layout.subBar, layout.header.bottom, layout.viewport, `${name}: tabs below hub bar`);
    assert.ok(layout.initial.content.top >= layout.initial.subBar.bottom - 0.5, `${name}: initial content follows the navigation`);
    assert.ok(layout.skipTarget >= layout.subBar.bottom - 0.5, `${name}: skip link exposes the start of the content`);
    within(layout.heading, layout.subBar.bottom, layout.viewport, `${name}: in-page jump exposes the heading`);
    if (!previewMode && width >= 961) {
      assert.ok(layout.inspector && layout.inspector.top >= layout.subBar.bottom, `${name}: inspector starts below the tabs`);
    }
    if (!previewMode && height >= 480) {
      within(layout.picker, layout.ribbon.bottom, layout.viewport, `${name}: picker opens within the viewport`);
      assert.equal(layout.pickerOnTop, true, `${name}: picker options are pointer-accessible`);
      assert.equal(layout.pickerLastVisible, true, `${name}: the keyboard can scroll to the last option`);
      assert.equal(layout.pickerPageScroll, layout.scrollY, `${name}: navigating the picker leaves the page where it was`);
      assert.equal(layout.dialogLabel, 'Configuration editor');
      assert.equal(layout.dialogOnTop, true, `${name}: dialog blocks interaction with the navigation`);
    }
    if (width <= 720) {
      assert.ok(layout.initial.rail.bottom <= layout.initial.header.top + 0.5, `${name}: mobile rail is above the header at page start`);
      assert.equal(layout.position, 'static', `${name}: the stacked layout keeps a static rail`);
      assert.equal(layout.railGuildDir, 'row', `${name}: mobile server rail stays horizontal`);
      assert.equal(layout.railGuildRows, 1, `${name}: all 12 mobile server icons stay in one row`);
      continue;
    }
    assert.equal(layout.position, 'sticky', name);
    const railTop = layout.ribbon.bottom;
    within(layout.sidebar, railTop - 1, layout.viewport, `${name}: server rail below ribbon and inside viewport`);
    if (!previewMode && !shortScreen) {
      within(layout.reachedFleet, railTop - 1, layout.viewport, `${name}: fleet rail shortcut reachable`);
    }
  }
});

const ROOT_UI_SCALE = 1.0625;

test('server rail enlarges icons, toggles via keyboard, persists across reload, and expands cleanly on desktop and mobile', { timeout: 180000 }, async t => {
  const missing = !firefoxBinary ? 'Firefox is not on PATH'
    : !fs.existsSync(new URL('../dist/frontend/app.js', import.meta.url)) ? 'dist/frontend is not built (npm run build --prefix tools/webui)' : null;
  if (missing) {
    assert.ok(!process.env.CI, `${missing}; CI requires this browser rail check`);
    t.skip(missing);
    return;
  }
  const domEvent = globalThis.Event;
  globalThis.Event = NodeEvent;
  let server, browser;
  t.after(async () => {
    await browser?.close();
    if (server) await new Promise(resolve => server.close(resolve));
    globalThis.Event = domEvent;
  });
  const guilds = [
    { id: '200000000000000010', name: 'Operations Command', enrollment_status: 'set_up' },
    { id: '200000000000000011', name: 'Super Long Community Server Name Designed To Test Ellipsis Truncation Without Overflow', enrollment_status: 'pending' },
    ...Array.from({ length: 10 }, (_, i) => ({
      id: `2000000000000000${String(i + 12)}`,
      name: `Guild ${i + 3}`,
      enrollment_status: i % 2 === 0 ? 'set_up' : 'pending',
    })),
  ];
  server = await serveBuiltApp(() => false, guilds, {}, (url, json) => {
    if (!url.pathname.endsWith('/config')) return false;
    json({
      ...ANALYTICS_CONFIG,
      rules: [{ rule_id: 'spam', name: 'Spam filter', effective: { enabled: true, dry_run: false, params: {}, actions: [] } }],
    });
    return true;
  });
  browser = await launchFirefox();
  const evalJson = async expression => {
    const res = await browser.send('script.evaluate', { expression, target: { context: browser.context }, awaitPromise: true });
    assert.equal(res.type, 'success', res.exceptionDetails?.text);
    return JSON.parse(res.result.value);
  };
  const pressKey = key => browser.send('input.performActions', {
    context: browser.context,
    actions: [{ type: 'key', id: 'kbd', actions: [{ type: 'keyDown', value: key }, { type: 'keyUp', value: key }] }],
  });
  const waitReady = `(async () => {
    const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    for (let i = 0; i < 200; i++) {
      if (document.querySelector('[data-rail-toggle]') && document.querySelector('#guild-select')) break;
      await new Promise(resolve => setTimeout(resolve, 50));
    }
    await frame();
    return JSON.stringify({ ready: true });
  })()`;
  const measureRail = `(async () => {
    const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    await frame();
    const rail = document.querySelector('#server-rail');
    const toggle = document.querySelector('[data-rail-toggle]');
    const guildsEl = document.querySelector('.sf-rail-guilds');
    const buttons = [...document.querySelectorAll('.sf-rail-guilds .sf-srv-btn')];
    const iconRect = buttons[0].querySelector('.server-icon').getBoundingClientRect();
    const pickerIconRect = document.querySelector('#guild-select .server-icon').getBoundingClientRect();
    const railRect = rail.getBoundingClientRect();
    const headerRect = document.querySelector('.sf-hub-bar').getBoundingClientRect();
    const ribbonRect = document.querySelector('.sf-ribbon').getBoundingClientRect();
    const longName = buttons[1].querySelector('.sf-srv-name');
    const fleetBtn = document.querySelector('[data-rail-fleet]');
    const tops = buttons.map(b => Math.round(b.getBoundingClientRect().top));
    return JSON.stringify({
      expanded: rail.classList.contains('sf-rail-expanded'),
      ariaExpanded: toggle.getAttribute('aria-expanded'),
      position: getComputedStyle(rail).position,
      railWidth: railRect.width,
      railBottom: railRect.bottom,
      headerTop: headerRect.top,
      ribbonBottom: ribbonRect.bottom,
      railIconWidth: iconRect.width,
      railIconHeight: iconRect.height,
      pickerIconWidth: pickerIconRect.width,
      guildDir: getComputedStyle(guildsEl).flexDirection,
      guildRows: new Set(tops).size,
      guildsHeight: guildsEl.getBoundingClientRect().height,
      guildsScrollHeight: guildsEl.scrollHeight,
      firstName: buttons[0].querySelector('.sf-srv-name')?.textContent ?? null,
      firstStatus: buttons[0].querySelector('.sf-srv-status')?.textContent ?? null,
      secondStatus: buttons[1].querySelector('.sf-srv-status')?.textContent ?? null,
      longTruncated: longName ? longName.scrollWidth > longName.clientWidth : false,
      fleetLabel: fleetBtn?.querySelector('.sf-srv-name')?.textContent ?? null,
      pageOverflowX: document.documentElement.scrollWidth > window.innerWidth,
      stored: localStorage.getItem('jmodguard.railExpanded'),
    });
  })()`;

  // Desktop: collapsed enlarged icons, keyboard Enter expand, truncation, persistence across reload, sticky scroll.
  await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width: 1280, height: 800 } });
  await browser.send('browsingContext.navigate', { context: browser.context, url: `http://127.0.0.1:${server.address().port}/`, wait: 'complete' });
  await evalJson(waitReady);
  const desktopCollapsed = await evalJson(measureRail);
  assert.equal(desktopCollapsed.expanded, false);
  assert.equal(desktopCollapsed.ariaExpanded, 'false');
  assert.ok(desktopCollapsed.railIconWidth >= 31 && desktopCollapsed.railIconHeight >= 31, `expected >24px rail icon, got ${desktopCollapsed.railIconWidth}x${desktopCollapsed.railIconHeight}`);
  assert.ok(desktopCollapsed.pickerIconWidth <= 22, `picker icon stays compact (got ${desktopCollapsed.pickerIconWidth})`);
  assert.equal(desktopCollapsed.firstName, null);
  assert.equal(desktopCollapsed.pageOverflowX, false);

  await evalJson(`(() => { document.querySelector('[data-rail-toggle]').focus(); return JSON.stringify({ focused: document.activeElement?.matches('[data-rail-toggle]') }); })()`);
  await pressKey('\uE007');
  const desktopExpanded = await evalJson(measureRail);
  assert.equal(desktopExpanded.expanded, true, 'Enter on focused rail toggle expands rail');
  assert.equal(desktopExpanded.ariaExpanded, 'true');
  assert.ok(desktopExpanded.railWidth >= desktopCollapsed.railWidth + 120, `expanded rail widens (${desktopCollapsed.railWidth} -> ${desktopExpanded.railWidth})`);
  assert.equal(desktopExpanded.firstName, 'Operations Command');
  assert.equal(desktopExpanded.firstStatus, 'Set up');
  assert.equal(desktopExpanded.secondStatus, 'Pending');
  assert.equal(desktopExpanded.longTruncated, true, 'long server name truncates cleanly inside expanded rail');
  assert.equal(desktopExpanded.fleetLabel, 'Fleet & Access');
  assert.equal(desktopExpanded.stored, 'true');
  assert.equal(desktopExpanded.pageOverflowX, false);

  // Real browser reload preserves expanded rail.
  await browser.send('browsingContext.reload', { context: browser.context, wait: 'complete' });
  await evalJson(waitReady);
  const desktopReloaded = await evalJson(measureRail);
  assert.equal(desktopReloaded.expanded, true, 'expanded rail persists across reload');
  assert.equal(desktopReloaded.firstName, 'Operations Command');

  // Mobile (390x713): expanded state renders bounded vertical list above sticky header without clipping or horizontal overflow, and Space collapses back to 1-row icon rail.
  await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width: 390, height: 713 } });
  const mobileExpanded = await evalJson(measureRail);
  assert.equal(mobileExpanded.expanded, true);
  assert.equal(mobileExpanded.position, 'static', 'mobile expanded rail stays in normal flow above sticky header');
  assert.equal(mobileExpanded.guildDir, 'column', 'mobile expanded rail switches to vertical list');
  assert.ok(mobileExpanded.guildRows > 1, 'mobile expanded list stacks server rows vertically');
  assert.ok(mobileExpanded.railBottom <= mobileExpanded.headerTop + 0.5, 'mobile expanded rail does not cover sticky header');
  assert.ok(mobileExpanded.guildsHeight <= 325, `mobile expanded server list height stays bounded (got ${mobileExpanded.guildsHeight})`);
  assert.ok(mobileExpanded.guildsScrollHeight > mobileExpanded.guildsHeight, '12 guilds scroll internally inside bounded mobile list');
  assert.equal(mobileExpanded.pageOverflowX, false, 'mobile expanded rail causes no horizontal overflow');

  // Scroll down on mobile while expanded: sticky header pins cleanly below ribbon.
  const mobileScrolled = await evalJson(`(async () => {
    const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    document.querySelector('#content').style.minHeight = '2400px';
    scrollTo(0, 900);
    await frame();
    return JSON.stringify({
      scrollY,
      ribbonBottom: document.querySelector('.sf-ribbon').getBoundingClientRect().bottom,
      headerTop: document.querySelector('.sf-hub-bar').getBoundingClientRect().top,
      headerBottom: document.querySelector('.sf-hub-bar').getBoundingClientRect().bottom,
    });
  })()`);
  assert.ok(mobileScrolled.scrollY >= 800);
  assert.ok(mobileScrolled.headerTop >= mobileScrolled.ribbonBottom - 0.5 && mobileScrolled.headerBottom <= 713.5, 'sticky hub bar pins below ribbon when scrolling past expanded mobile rail');

  // Scroll back to top and collapse with keyboard Space: returns to 1-row horizontal icon rail.
  await evalJson(`(async () => {
    const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    scrollTo(0, 0);
    await frame();
    document.querySelector('[data-rail-toggle]').focus();
    return JSON.stringify({ ok: true });
  })()`);
  await pressKey(' ');
  const mobileCollapsed = await evalJson(measureRail);
  assert.equal(mobileCollapsed.expanded, false, 'Space collapses mobile rail');
  assert.equal(mobileCollapsed.ariaExpanded, 'false');
  assert.equal(mobileCollapsed.guildDir, 'row', 'collapsed mobile rail returns to horizontal row');
  assert.equal(mobileCollapsed.guildRows, 1, 'all 12 collapsed mobile icons sit on one row');
  assert.ok(mobileCollapsed.railBottom <= mobileCollapsed.headerTop + 0.5);
  assert.equal(mobileCollapsed.stored, 'false');
  assert.equal(mobileCollapsed.pageOverflowX, false);
});

test('wrapped navigation leaves content and picker options reachable at enlarged text', { timeout: 90000 }, async t => {
  if (!firefoxBinary || !fs.existsSync(new URL('../dist/frontend/app.js', import.meta.url))) {
    assert.ok(!process.env.CI, 'CI requires Firefox and the built WebUI');
    return t.skip('Firefox or the built WebUI is unavailable');
  }
  const domEvent = globalThis.Event;
  globalThis.Event = NodeEvent;
  let server, browser, preview = false;
  t.after(async () => {
    await browser?.close();
    if (server) await new Promise(resolve => server.close(resolve));
    globalThis.Event = domEvent;
  });
  const guilds = Array.from({ length: 12 }, (_, i) => ({ id: String(i + 10), name: `Server ${i + 1}` }));
  server = await serveBuiltApp(() => preview, guilds, {}, (url, json) => {
    if (!url.pathname.endsWith('/config')) return false;
    json({
      ...ANALYTICS_CONFIG,
      rules: [{ rule_id: 'spam', name: 'Spam filter', effective: { enabled: true, dry_run: true, params: {}, actions: [] } }],
    });
    return true;
  });
  browser = await launchFirefox(24);
  for (const [width, height, checkPicker, previewMode = false] of [
    [320, 640, false], [360, 640, true], [844, 390, false], [780, 275, true], [720, 275, true, true],
  ]) {
    preview = previewMode;
    await t.test(`${width}×${height}${preview ? ' preview' : ''}`, async () => {
      await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width, height } });
      await browser.send('browsingContext.navigate', { context: browser.context,
        url: `http://127.0.0.1:${server.address().port}/?stress=${width}`, wait: 'complete' });
      const { type, result, exceptionDetails } = await browser.send('script.evaluate', {
        target: { context: browser.context }, awaitPromise: true, expression: `(async () => {
          const find = async selector => {
            for (let i = 0; i < 180; i++) {
              const node = document.querySelector(selector);
              if (node) return node;
              await new Promise(resolve => requestAnimationFrame(resolve));
            }
            throw new Error('Missing ' + selector);
          };
          const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
          const numericFont = parseFloat(getComputedStyle(document.documentElement).fontSize);
          const hub = await find('[data-hub="${preview ? 'records' : 'config'}"]');
          hub.click();
          const content = await find('#content');
          content.style.minHeight = '3000px';
          await find('.sf-sub-bar');
          if (${checkPicker}) {
            const trigger = await find('#guild-select');
            trigger.click();
            const list = await find('#guild-select-list');
            await frame();
            const reachable = option => {
              const rect = option.getBoundingClientRect();
              const hit = document.elementFromPoint(rect.left + rect.width / 2, rect.top + rect.height / 2);
              return option.contains(hit);
            };
            const first = list.firstElementChild.querySelector('[role="option"]');
            const last = list.lastElementChild.querySelector('[role="option"]');
            const firstOnOpen = reachable(first);
            list.dispatchEvent(new KeyboardEvent('keydown', { key: 'End', bubbles: true }));
            await frame();
            const bounds = list.getBoundingClientRect();
            const lastBounds = last.getBoundingClientRect();
            const fullOption = lastBounds.top >= bounds.top - 0.5 && lastBounds.bottom <= bounds.bottom + 0.5;
            const lastAfterEnd = reachable(last);
            list.dispatchEvent(new KeyboardEvent('keydown', { key: 'Home', bubbles: true }));
            await frame();
            return JSON.stringify({
              numericFont, dropdown: bounds.toJSON(), viewport: innerHeight, viewportWidth: innerWidth,
              scrollWidth: document.documentElement.scrollWidth, fullOption,
              firstOnOpen, lastAfterEnd, firstAfterHome: reachable(first),
              above: list.hasAttribute('data-picker-above'),
            });
          }
          const add = await find('.automod-rules .page-header-actions button');
          scrollTo(0, 1200);
          await frame();
          add.scrollIntoView({ block: 'start' });
          await frame();
          const button = add.getBoundingClientRect();
          const hit = document.elementFromPoint(button.left + button.width / 2, button.top + button.height / 2);
          return JSON.stringify({ numericFont, button: button.toJSON(), viewport: innerHeight, reachable: add.contains(hit) });
        })()`,
      });
      assert.equal(type, 'success', exceptionDetails?.text);
      const layout = JSON.parse(result.value);
      assert.equal(layout.numericFont, 24 * ROOT_UI_SCALE);
      if (checkPicker) {
        if (previewMode) assert.equal(layout.above, true, 'the preview picker opens above the trigger');
        assert.ok(layout.fullOption && layout.dropdown.bottom <= layout.viewport + 0.5, JSON.stringify(layout));
        assert.ok(layout.dropdown.left >= -0.5 && layout.dropdown.right <= layout.viewportWidth + 0.5,
          `open picker stays within viewport inline edges: ${JSON.stringify(layout)}`);
        assert.ok(layout.scrollWidth <= layout.viewportWidth + 0.5,
          `open picker causes no horizontal page overflow: ${JSON.stringify(layout)}`);
        assert.ok(layout.firstOnOpen && layout.lastAfterEnd && layout.firstAfterHome, JSON.stringify(layout));
      } else {
        assert.ok(layout.reachable, JSON.stringify(layout));
      }
    });
  }
  await t.test('360×640 at 32px font keeps configuration dialog actions unclipped', async () => {
    preview = false;
    const dialogBrowser = await launchFirefox(32);
    try {
      await dialogBrowser.send('browsingContext.setViewport', { context: dialogBrowser.context, viewport: { width: 360, height: 640 } });
      await dialogBrowser.send('browsingContext.navigate', { context: dialogBrowser.context,
        url: `http://127.0.0.1:${server.address().port}/?stress=dialog360`, wait: 'complete' });
      const { type, result, exceptionDetails } = await dialogBrowser.send('script.evaluate', {
        target: { context: dialogBrowser.context }, awaitPromise: true, expression: `(async () => {
          const find = async selector => {
            for (let i = 0; i < 180; i++) {
              const node = document.querySelector(selector);
              if (node) return node;
              await new Promise(resolve => requestAnimationFrame(resolve));
            }
            throw new Error('Missing ' + selector);
          };
          const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
          const hub = await find('[data-hub="config"]');
          hub.click();
          const add = await find('.automod-rules .page-header-actions button');
          add.click();
          const modal = await find('.modal-box');
          await frame();
          const modalRect = modal.getBoundingClientRect();
          const actions = [...modal.querySelectorAll('.modal-action button')].filter(b => !b.hidden && b.offsetParent).map(button => {
            const rect = button.getBoundingClientRect();
            const label = button.querySelector('.mantine-Button-label') ?? button;
            return {
              text: button.textContent.trim(),
              left: rect.left, right: rect.right,
              scrollWidth: label.scrollWidth, clientWidth: label.clientWidth,
            };
          });
          return JSON.stringify({ modalRect: modalRect.toJSON(), viewportWidth: innerWidth, actions });
        })()`,
      });
      assert.equal(type, 'success', exceptionDetails?.text);
      const data = JSON.parse(result.value);
      assert.ok(data.actions.length >= 2, JSON.stringify(data));
      assert.ok(data.modalRect.width >= 300, `narrow dialog retains usable width: ${JSON.stringify(data)}`);
      for (const action of data.actions) {
        assert.ok(action.right <= data.modalRect.right + 0.5, `action fits inside dialog: ${JSON.stringify(action)}`);
        assert.ok(action.scrollWidth <= action.clientWidth + 1, `action label is not clipped: ${JSON.stringify(action)}`);
      }
    } finally {
      await dialogBrowser.close();
    }
  });
  await t.test('wheel chaining preserves the open picker scroll position', async () => {
    preview = false;
    await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width: 1280, height: 700 } });
    await browser.send('browsingContext.navigate', { context: browser.context,
      url: `http://127.0.0.1:${server.address().port}/?stress=wheel`, wait: 'complete' });
    const evaluate = async expression => {
      const evaluation = await browser.send('script.evaluate', {
        target: { context: browser.context }, awaitPromise: true, expression,
      });
      assert.equal(evaluation.type, 'success', evaluation.exceptionDetails?.text);
      return JSON.parse(evaluation.result.value);
    };
    const pickerState = (condition) => evaluate(`(async () => {
      const frame = () => new Promise(resolve => requestAnimationFrame(resolve));
      for (let i = 0; i < 180; i++) {
        const list = document.querySelector('#guild-select-list');
        if (list && !list.hidden && (${condition})) {
          await frame();
          const { top, left, width, height } = list.getBoundingClientRect();
          return JSON.stringify({ top, left, width, height, page: scrollY, scroll: list.scrollTop,
            end: list.scrollHeight - list.clientHeight, active: list.getAttribute('aria-activedescendant') });
        }
        await frame();
      }
      throw new Error('picker scroll condition not reached');
    })()`);
    await evaluate(`(async () => {
      for (let i = 0; i < 180; i++) {
        const button = document.querySelector('#guild-select');
        if (button && document.querySelector('.sf-sub-bar')) {
          document.querySelector('#content').style.minHeight = '3000px';
          scrollTo(0, 600);
          button.click();
          return JSON.stringify(true);
        }
        await new Promise(resolve => requestAnimationFrame(resolve));
      }
      throw new Error('picker trigger not ready');
    })()`);
    const start = await pickerState('scrollY >= 590');
    const wheel = deltaY => browser.send('input.performActions', { context: browser.context, actions: [{
      type: 'wheel', id: 'server-picker-wheel',
      actions: [{ type: 'scroll', x: Math.round(start.left + start.width / 2),
        y: Math.round(start.top + start.height / 2), deltaX: 0, deltaY }],
    }] });
    assert.ok(start.end > 0, 'the list must overflow');
    await wheel(Math.ceil(start.end));
    const end = await pickerState('list.scrollTop >= list.scrollHeight - list.clientHeight - 1');
    assert.equal(end.page, start.page, 'the first wheel gesture scrolls the list');
    await wheel(200);
    const chained = await pickerState(`scrollY > ${end.page}`);
    assert.equal(chained.top, end.top, 'the sticky picker stays in place when the page scrolls');
    assert.equal(chained.height, end.height, 'chaining does not resize the picker');
    assert.equal(chained.active, end.active, 'wheel gestures do not change the keyboard-active option');
    assert.equal(chained.scroll, end.scroll, 'document scrolling preserves the user’s position in the list');
  });
});

// Measures the dashboard and the compact control sizes in the real layout engine (#590).
const densityProbe = `(async () => {
  const wait = () => new Promise(resolve => setTimeout(resolve, 50));
  const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  for (let i = 0; i < 200 && !document.querySelector('.dashboard-stats'); i++) await wait();
  for (let i = 0; i < 200 && /Loading/.test(document.querySelector('.dashboard-stats').textContent); i++) await wait();
  await frame();
  const rect = element => { const { left, top, bottom, width, height } = element.getBoundingClientRect(); return { left, top, bottom, width, height }; };
  const statBoxes = [...document.querySelectorAll('.dashboard-stats .stat')].map(rect);
  const lastStatTop = Math.max(...statBoxes.map(stat => stat.top));
  const result = { theme: document.documentElement.dataset.theme, viewport: innerHeight, scrollY,
    rootFont: parseFloat(getComputedStyle(document.documentElement).fontSize),
    bodyFont: parseFloat(getComputedStyle(document.body).fontSize),
    statFont: parseFloat(getComputedStyle(document.querySelector('.stat-value')).fontSize),
    pageOverflow: document.documentElement.scrollWidth - innerWidth,
    workspace: rect(document.querySelector('.workspace')), content: rect(document.querySelector('#content')),
    stats: rect(document.querySelector('.dashboard-stats')), header: rect(document.querySelector('.page-header')),
    statRows: new Set(statBoxes.map(stat => Math.round(stat.top))).size,
    lastStatWidths: statBoxes.filter(stat => stat.top === lastStatTop).map(stat => stat.width),
    gettingStarted: Boolean(document.querySelector('.getting-started')),
    tabs: Math.min(...[...document.querySelectorAll('#hub-nav button, #tabs button')].map(button => rect(button).height)) };
  const probes = document.createElement('div');
  probes.style.cssText = 'position:absolute;top:0;left:0;visibility:hidden';
  probes.innerHTML = '<button class="mantine-Button-root" data-size="md">B</button><button class="mantine-Button-root" data-size="sm">B</button><button class="mantine-Button-root" data-size="xs">B</button>' +
    '<button class="mantine-ActionIcon-root" data-size="sm">B</button>' +
    '<div class="mantine-Input-wrapper" data-size="md"><input class="mantine-Input-input"></div>' +
    '<div class="mantine-Input-wrapper" data-size="md"><select class="mantine-Input-input"><option>x</option></select></div>' +
    '<div class="mantine-Checkbox-root"><input type="checkbox" class="mantine-Checkbox-input"></div>' +
    '<div class="mantine-Switch-root"><span class="mantine-Switch-track" style="display:inline-flex"></span></div>';
  document.body.append(probes);
  await frame();
  result.controls = Object.fromEntries(['btn', 'sm', 'xs', 'square', 'input', 'select', 'checkbox', 'switch']
    .map((name, index) => {
      const node = probes.children[index];
      const target = node.querySelector('input, select, .mantine-Switch-track') ?? node;
      return [name, rect(target)];
    }));
  probes.remove();
  const trigger = document.querySelector('.tooltip-trigger');
  result.trigger = rect(trigger);
  trigger.focus();
  await frame();
  const style = getComputedStyle(trigger);
  const tip = document.getElementById(trigger.getAttribute('aria-describedby'));
  Object.assign(result, { outline: style.outlineStyle + ' ' + style.outlineWidth, tipShown: Boolean(tip && !tip.hidden), tip: tip ? rect(tip) : { width: 0 }, width: innerWidth });
  return JSON.stringify(result);
})()`;

test('dashboard density fits 1280x800 and keeps 24px targets in both themes', { timeout: 180000 }, async t => {
  const missing = !firefoxBinary ? 'Firefox is not on PATH'
    : !fs.existsSync(new URL('../dist/frontend/app.js', import.meta.url)) ? 'dist/frontend is not built (npm run build --prefix tools/webui)' : null;
  if (missing) {
    assert.ok(!process.env.CI, `${missing}; CI requires this browser layout check`);
    t.skip(missing);
    return;
  }
  const domEvent = globalThis.Event;
  globalThis.Event = NodeEvent;
  let server, browser;
  t.after(async () => {
    await browser?.close();
    if (server) await new Promise(resolve => server.close(resolve));
    globalThis.Event = domEvent;
  });
  // The stub configuration has no rules, commands or log channels, so Getting started is shown too.
  server = await serveBuiltApp(() => false);
  browser = await launchFirefox();
  const url = `http://127.0.0.1:${server.address().port}/`;
  for (const theme of ['light', 'dark']) {
    const preload = await seedTheme(browser, theme);
    for (const [width, height] of [[1280, 800], [1920, 1080], [700, 800]]) {
      const name = `${theme} ${width}x${height}`;
      await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width, height } });
      await browser.send('browsingContext.navigate', { context: browser.context, url, wait: 'complete' });
      const { result } = await browser.send('script.evaluate', { expression: densityProbe, target: { context: browser.context }, awaitPromise: true });
      const m = JSON.parse(result.value);
      const expectedWidth = Math.min(m.workspace.width, 1440);
      assert.equal(m.content.width, expectedWidth, `${name}: workspace content width`);
      const expectedLeft = m.workspace.left + (m.workspace.width - expectedWidth) / 2;
      assert.ok(Math.abs(m.content.left - expectedLeft) < 1, `${name}: workspace content is centered`);
      assert.equal(m.theme, theme, name);
      assert.ok(m.gettingStarted, `${name}: incomplete setup shows Getting started`);
      assert.ok(m.pageOverflow <= 0, `${name}: no horizontal page overflow (${m.pageOverflow}px)`);
      assert.equal(m.rootFont, 16 * ROOT_UI_SCALE, `${name}: root font scale`);
      assert.ok(Math.abs(m.bodyFont - 16 * ROOT_UI_SCALE * 0.875) <= 0.05, `${name}: body text (${m.bodyFont}px)`);
      assert.ok(m.bodyFont > 14 && m.bodyFont <= 16, `${name}: body text scaled slightly above 14px (${m.bodyFont}px)`);
      assert.ok(m.statFont > 20 && m.statFont <= 22, `${name}: stat numeral ${m.statFont}px`);
      for (const control of ['sm', 'xs', 'square', 'checkbox', 'switch'])
        assert.ok(m.controls[control].height >= 24 && m.controls[control].width >= 24, `${name}: ${control} ${JSON.stringify(m.controls[control])}`);
      assert.ok(m.trigger.height >= 24 && m.trigger.width >= 24, `${name}: tooltip trigger ${JSON.stringify(m.trigger)}`);
      assert.ok(m.tabs >= 24, `${name}: navigation targets ${m.tabs}px`);
      assert.equal(m.outline, 'solid 2px', `${name}: focus ring`);
      assert.ok(m.tipShown && m.tip.width > 0, `${name}: focus shows the tooltip`);
      const lastRowTiles = width > 1100 ? 3 : 1;
      assert.equal(m.lastStatWidths.length, lastRowTiles, `${name}: final row tile count`);
      const lastTileWidth = (m.stats.width - 2) / lastRowTiles; // Exclude the two 1px borders.
      for (const tileWidth of m.lastStatWidths)
        assert.ok(Math.abs(tileWidth - lastTileWidth) < 1, `${name}: final row shares the available width evenly`);
      if (width <= 720) {
        // Narrow screens scale fields back up to the touch size.
        for (const control of ['btn', 'input', 'select'])
          assert.ok(Math.abs(m.controls[control].height - 40 * ROOT_UI_SCALE) <= 0.75, `${name}: ${control} ${m.controls[control].height}px`);
        continue;
      }
      for (const control of ['btn', 'input', 'select'])
        assert.ok(m.controls[control].height > 30 && m.controls[control].height <= 33, `${name}: ${control} ${m.controls[control].height}px`);
      assert.ok(m.header.height <= 40, `${name}: one-line page header ${m.header.height}px`);
      // Protection, activity and configuration each occupy one desktop row.
      assert.equal(m.statRows, 3, `${name}: stat grid rows`);
      // Acceptance: every stat is visible without scrolling.
      assert.equal(m.scrollY, 0, name);
      assert.ok(m.stats.bottom <= m.viewport, `${name}: stat grid ends at ${m.stats.bottom}px of ${m.viewport}px`);
    }
    await browser.send('script.removePreloadScript', { script: preload });
  }
});

// Opens the sidebar server switcher and measures the rendered list, rows and names (#589).
const switcherProbe = `(async () => {
  const wait = () => new Promise(resolve => setTimeout(resolve, 50));
  const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  for (let i = 0; i < 200 && !document.querySelector('#guild-select:enabled'); i++) await wait();
  const trigger = document.querySelector('#guild-select');
  trigger.click();
  await frame();
  const list = document.getElementById(trigger.getAttribute('aria-controls'));
  const size = element => ({ client: element.clientWidth, scroll: element.scrollWidth, width: element.getBoundingClientRect().width });
  const name = element => ({ ...size(element), textOverflow: getComputedStyle(element).textOverflow, text: element.textContent });
  const options = [...list.querySelectorAll('[role=option]')];
  return JSON.stringify({ expanded: trigger.getAttribute('aria-expanded'), list: size(list),
    options: options.map(size), names: options.map(option => name(option.querySelector('.server-picker-name'))),
    icons: options.map(option => size(option.querySelector('.server-icon'))),
    trigger: name(trigger.querySelector('.server-picker-name')) });
})()`;

test('open server switcher keeps long names inside the list with an ellipsis', { timeout: 180000 }, async t => {
  const missing = !firefoxBinary ? 'Firefox is not on PATH'
    : !fs.existsSync(new URL('../dist/frontend/app.js', import.meta.url)) ? 'dist/frontend is not built (npm run build --prefix tools/webui)' : null;
  if (missing) {
    assert.ok(!process.env.CI, `${missing}; CI requires this browser layout check`);
    t.skip(missing);
    return;
  }
  const domEvent = globalThis.Event;
  globalThis.Event = NodeEvent;
  let server, browser;
  t.after(async () => {
    await browser?.close();
    if (server) await new Promise(resolve => server.close(resolve));
    globalThis.Event = domEvent;
  });
  const longName = 'Charlie has a very long server name that cannot fit in the sidebar';
  server = await serveBuiltApp(() => false, [
    { id: '200000000000000002', name: longName, icon: null, manage: true, access: 'manage' },
    { id: '200000000000000003', name: 'Bravo', icon: null, manage: true, access: 'manage' },
  ]);
  browser = await launchFirefox();
  for (const [width, height] of [[1280, 800], [390, 800]]) {
    const name = `${width}x${height}`;
    await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width, height } });
    await browser.send('browsingContext.navigate', { context: browser.context, url: `http://127.0.0.1:${server.address().port}/`, wait: 'complete' });
    const { result } = await browser.send('script.evaluate', { expression: switcherProbe, target: { context: browser.context }, awaitPromise: true });
    const m = JSON.parse(result.value);
    assert.equal(m.expanded, 'true', `${name}: the switcher opens`);
    assert.equal(m.options.length, 2, name);
    assert.ok(m.list.scroll <= m.list.client + 1, `${name}: list scrolls horizontally ${JSON.stringify(m.list)}`);
    for (const [index, option] of m.options.entries()) {
      assert.ok(option.scroll <= option.client + 1, `${name}: option ${index} overflows ${JSON.stringify(option)}`);
      assert.ok(option.width <= m.list.client + 1, `${name}: option ${index} wider than the list ${JSON.stringify(option)}`);
      assert.ok(m.icons[index].width >= 19.5, `${name}: option ${index} icon shrank ${JSON.stringify(m.icons[index])}`);
    }
    // The long name is visibly truncated with an ellipsis, open and closed; the short one is not.
    for (const [label, element] of [['open option', m.names[0]], ['closed control', m.trigger]]) {
      assert.equal(element.text, longName, `${name}: ${label}`);
      assert.equal(element.textOverflow, 'ellipsis', `${name}: ${label}`);
      assert.ok(element.scroll > element.client, `${name}: ${label} is not truncated ${JSON.stringify(element)}`);
    }
    assert.ok(m.names[1].scroll <= m.names[1].client + 1, `${name}: short name ${JSON.stringify(m.names[1])}`);
  }
});

// Dense analytics data for the real-browser layout check: large and sparse counts together.
function browserAnalytics(days) {
  const series = Array.from({ length: days }, (_, i) => {
    const day = new Date(Date.UTC(2026, 10, 12 - (days - 1 - i))).toISOString().slice(0, 10);
    return { day, warns: i % 3, bans: i % 5 === 0 ? 1 : 0, automod: (i * 7) % 11, mod_actions: i % 4, timeouts: i % 6 === 0 ? 2 : 0, joins: 1234567 + i, leaves: 987654 };
  });
  return { window_days: days, series,
    previous: { warns: 10, bans: 1, automod: 300, mod_actions: 20, timeouts: 3, joins: 99, leaves: 12 },
    top_rules: [{ key: 'a_very_long_custom_rule_identifier_that_must_truncate', count: 123456 }, { key: 'spam', count: 2 }],
    mod_action_kinds: [{ key: 'ban', count: 9 }, { key: 'warnclear', count: 1 }],
    moderators: [{ moderator_id: '9007199254740993', count: 9876543 }],
    heatmap: [[1, 14, 5], [3, 2, 1], [6, 23, 2]],
    members: { current: 10417, banned: 1, known: 10500, coverage: 'uncertain' } };
}

const analyticsLayoutProbe = `(async () => {
  const wait = () => new Promise(resolve => setTimeout(resolve, 50));
  const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  for (let i = 0; i < 200 && !document.querySelector('#hub-nav [data-hub="analytics"]'); i++) await wait();
  document.querySelector('#hub-nav [data-hub="analytics"]').click();
  for (let i = 0; i < 200 && !document.querySelector('.an-kpis'); i++) await wait();
  for (let i = 0; i < 200 && !document.querySelector('.an-heatmap'); i++) await wait();
  await frame();
  const rect = element => { const { top, bottom, left, right, width, height } = element.getBoundingClientRect(); return { top, bottom, left, right, width, height }; };
  const values = [...document.querySelectorAll('.an-kpi-value')];
  const metric = document.querySelector('select[aria-label="Enforcement metric"]');
  metric.focus({ preventScroll: true });
  const metricStyle = getComputedStyle(metric);
  return JSON.stringify({
    theme: document.documentElement.dataset.theme, viewport: innerHeight, width: innerWidth,
    metricControl: { height: rect(metric).height, outline: metricStyle.outlineStyle, outlineWidth: parseFloat(metricStyle.outlineWidth) },
    pageOverflow: document.documentElement.scrollWidth - innerWidth,
    header: rect(document.querySelector('.page-header')),
    kpis: rect(document.querySelector('.an-kpis')),
    kpiRows: new Set([...document.querySelectorAll('.an-kpi')].map(tile => Math.round(tile.getBoundingClientRect().top))).size,
    wrapped: values.filter(value => value.getBoundingClientRect().height > parseFloat(getComputedStyle(value).lineHeight) * 1.5).map(value => value.textContent),
    clipped: [...document.querySelectorAll('.an-kpi')].filter(tile => tile.scrollWidth > tile.clientWidth + 1).map(tile => tile.textContent),
    valueFont: parseFloat(getComputedStyle(values[0]).fontSize),
    panels: [...document.querySelectorAll('.an-panel')].map(panel => ({ title: panel.querySelector('.an-panel-title').textContent, ...rect(panel) })),
    bar: getComputedStyle(document.querySelector('.an-row.an-warns .an-bar')).fill,
    rankOverflow: [...document.querySelectorAll('.an-rank-row')].some(row => row.scrollWidth > row.clientWidth + 1),
  });
})()`;

test('Mantine metrics, Automod actions, and editor focus work in the built workspace', { timeout: 180000 }, async t => {
  const missing = !firefoxBinary ? 'Firefox is not on PATH'
    : !fs.existsSync(new URL('../dist/frontend/app.js', import.meta.url)) ? 'dist/frontend is not built (npm run build --prefix tools/webui)' : null;
  if (missing) {
    assert.ok(!process.env.CI, `${missing}; CI requires this browser check`);
    t.skip(missing);
    return;
  }
  const domEvent = globalThis.Event;
  globalThis.Event = NodeEvent;
  let server, browser;
  t.after(async () => {
    await browser?.close();
    if (server) await new Promise(resolve => server.close(resolve));
    globalThis.Event = domEvent;
  });
  server = await serveBuiltApp(() => false);
  browser = await launchFirefox();
  await browser.send('browsingContext.navigate', { context: browser.context, url: `http://127.0.0.1:${server.address().port}/`, wait: 'complete' });
  const { result } = await browser.send('script.evaluate', { expression: `(async () => {
    async function element(selector) {
      for (let i = 0; i < 200; i++) {
        const match = document.querySelector(selector);
        if (match) return match;
        await new Promise(resolve => setTimeout(resolve, 50));
      }
      throw new Error("Missing " + selector);
    }
    const prompts = [];
    window.confirm = message => { prompts.push(message); return false; };
    (await element('#hub-nav [data-hub="analytics"]')).click();
    const metric = await element('select[aria-label="Enforcement metric"]');
    metric.value = 'bans';
    metric.dispatchEvent(new Event('change', { bubbles: true }));
    (await element('#hub-nav [data-hub="config"]')).click();
    if (prompts.length) return JSON.stringify({ prompts });
    await element('#tabs [data-tab="rules"][aria-current="page"]');
    const actions = [...document.querySelectorAll('.automod-rules .page-header-actions button')].map(button => {
      const style = getComputedStyle(button);
      return {
        text: button.textContent, padding: parseFloat(style.paddingInlineStart) > 0,
        filled: style.backgroundColor !== 'rgba(0, 0, 0, 0)', border: parseFloat(style.borderInlineStartWidth) > 0,
      };
    });
    const add = await element('.automod-rules .page-header-actions button');
    add.focus();
    add.click();
    const focused = await element('[role="dialog"] :focus');
    const dialogLabel = focused.closest('[role="dialog"]').getAttribute('aria-label');
    focused.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    await element('.automod-rules .page-header-actions button:focus');
    return JSON.stringify({ prompts, actions, dialogLabel, dialogClosed: !document.querySelector('[role="dialog"]') });
  })()`, target: { context: browser.context }, awaitPromise: true });
  const state = JSON.parse(result.value);
  assert.deepEqual(state.prompts, [], 'a metric change must not trigger a discard prompt');
  assert.deepEqual(state.actions, [
    { text: 'Add custom rule', padding: true, filled: true, border: true },
    { text: 'No links or media', padding: true, filled: true, border: true },
  ]);
  assert.equal(state.dialogLabel, 'Configuration editor');
  assert.equal(state.dialogClosed, true, 'Escape closes the editor and returns focus to its opener');
});

test('analytics dashboard shows enforcement and membership above the fold in both themes without wrapping numbers', { timeout: 180000 }, async t => {
  const missing = !firefoxBinary ? 'Firefox is not on PATH'
    : !fs.existsSync(new URL('../dist/frontend/app.js', import.meta.url)) ? 'dist/frontend is not built (npm run build --prefix tools/webui)' : null;
  if (missing) {
    assert.ok(!process.env.CI, `${missing}; CI requires this browser layout check`);
    t.skip(missing);
    return;
  }
  const domEvent = globalThis.Event;
  globalThis.Event = NodeEvent;
  let server, browser;
  t.after(async () => {
    await browser?.close();
    if (server) await new Promise(resolve => server.close(resolve));
    globalThis.Event = domEvent;
  });
  server = await serveBuiltApp(() => false);
  browser = await launchFirefox();
  const url = `http://127.0.0.1:${server.address().port}/`;
  const bars = new Set();
  for (const theme of ['light', 'dark']) {
    const preload = await seedTheme(browser, theme);
    for (const [width, height] of [[1280, 800], [1920, 1080], [700, 800]]) {
      const name = `${theme} ${width}x${height}`;
      await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width, height } });
      await browser.send('browsingContext.navigate', { context: browser.context, url, wait: 'complete' });
      const { result } = await browser.send('script.evaluate', { expression: analyticsLayoutProbe, target: { context: browser.context }, awaitPromise: true });
      const m = JSON.parse(result.value);
      assert.equal(m.theme, theme, name);
      assert.ok(m.metricControl.height >= 24, `${name}: metric selector has a 24px target`);
      assert.equal(m.metricControl.outline, 'solid', `${name}: the metric selector has visible focus`);
      assert.ok(m.metricControl.outlineWidth >= 2, `${name}: 2px focus ring`);
      bars.add(m.bar);
      assert.ok(m.pageOverflow <= 0, `${name}: no horizontal page scroll (${m.pageOverflow}px)`);
      assert.deepEqual(m.wrapped, [], `${name}: KPI numbers stay on one line`);
      assert.deepEqual(m.clipped, [], `${name}: KPI tiles fit their content`);
      assert.equal(m.rankOverflow, false, `${name}: long rule names truncate inside their row`);
      assert.ok(m.valueFont <= 20, `${name}: no oversized headline numbers (${m.valueFont}px)`);
      assert.equal(m.panels.length, 6, name);
      const [enforcement, membership] = m.panels;
      if (width <= 720) {
        // One column: every panel starts at the same left edge, stacked.
        assert.equal(new Set(m.panels.map(panel => Math.round(panel.left))).size, 1, `${name}: single column`);
        continue;
      }
      assert.ok(m.header.height <= 40, `${name}: one-line header ${m.header.height}px`);
      assert.ok(m.kpiRows <= 2, `${name}: compact KPI strip (${m.kpiRows} rows)`);
      // Acceptance: enforcement and membership trends visible together without scrolling or toggling.
      assert.equal(Math.round(enforcement.top), Math.round(membership.top), `${name}: side by side`);
      assert.ok(enforcement.bottom <= m.viewport && membership.bottom <= m.viewport,
        `${name}: both trend panels above the fold (${enforcement.bottom}/${membership.bottom} of ${m.viewport})`);
    }
    await browser.send('script.removePreloadScript', { script: preload });
  }
  assert.equal(bars.size, 2, 'series colors follow the theme');
});

const heatmapGeometryProbe = `(async () => {
  await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  const plot = document.querySelector('.an-heatmap');
  const box = node => {
    const { x, y, width, height } = node.getBBox();
    return { x, y, width, height };
  };
  return JSON.stringify({
    font: parseFloat(getComputedStyle(document.body).fontSize),
    width: plot.clientWidth, height: plot.clientHeight,
    cells: [...plot.querySelectorAll('.an-heat')].map(box),
    labels: [...plot.querySelectorAll('text')].map(node => ({ ...box(node), text: node.textContent,
      name: node.getAttribute('aria-label'), center: Number(node.getAttribute('y')), anchorX: Number(node.getAttribute('x')),
      markX: node.parentElement.querySelector('line')?.x1.baseVal.value ?? null })),
  });
})()`;

function assertHeatmapGeometry(m, defaultFontSize) {
  const expectedFont = defaultFontSize * ROOT_UI_SCALE * 0.875;
  assert.ok(Math.abs(m.font - expectedFont) <= 0.05,
    `browser font preference applied: expected ~${expectedFont}, got ${m.font}`);
  assert.ok(m.height > 0 && m.height <= 280, 'heatmap stays within the height cap');
  assert.equal(m.cells.length, 168, 'seven weekdays have 24 cells each');
  const fits = ({ x, y, width, height }) => width > 0 && height > 0 && x >= -0.01 && y >= -0.01
    && x + width <= m.width + 0.01 && y + height <= m.height + 0.01;
  const outside = m.cells.find(cell => !fits(cell));
  assert.equal(outside, undefined, `all cells fit the ${m.width}px plot, including the first and last hour`);
  assert.ok(m.cells[0].x <= m.width / 2, 'at least half the width is reserved for cells');
  const rows = [...new Map(m.cells.map(cell => [cell.y, cell.height]))];
  assert.equal(rows.length, 7, 'seven rows are visible');
  const weekdays = m.labels.filter(({ text }) => /^[A-Z][a-z]{0,2}$/.test(text));
  const names = ['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday'];
  const compact = ['U', 'M', 'T', 'W', 'R', 'F', 'S'];
  assert.equal(weekdays.length, 7, 'all rows have visible weekday labels');
  assert.equal(new Set(weekdays.map(({ text }) => text)).size, 7, 'labels distinguish every weekday');
  weekdays.forEach(({ text, name, center, x, width }, i) => {
    assert.ok([names[i].slice(0, 3), names[i].slice(0, 2), compact[i]].includes(text), `${text} identifies ${names[i]}`);
    if (text.length < 3) assert.equal(name, names[i], 'compact labels carry the full weekday name');
    assert.ok(rows[i][0] < center && center < rows[i][0] + rows[i][1], `${text} aligns with its row`);
    assert.ok(x + width <= m.cells[0].x, `${text} stays in the gutter`);
  });
  assert.ok(m.labels.some(({ text }) => text === '00:00' || text === '00'), 'midnight is labeled');
  assert.ok(m.labels.some(({ text }) => text === '18:00' || text === '18'), '18:00 is labeled');
  for (const { text, anchorX, markX } of m.labels.filter(({ text }) => /^\d{2}(:00)?$/.test(text)).reverse()) {
    const column = m.cells[parseInt(text, 10)].x;
    assert.ok(Math.abs(anchorX - column) < 0.01, `${text} anchors at ${anchorX}px for its column at ${column}px`);
    assert.ok(markX !== null && Math.abs(markX - column) < 0.01, `${text} has a tick at its column`);
  }
  for (const [i, a] of m.labels.entries()) {
    assert.ok(fits({ ...a, y: a.y + 1, height: a.height - 2 }), `${a.text} fits the chart`);
    for (const b of m.labels.slice(i + 1)) {
      const overlaps = a.x < b.x + b.width - 1 && b.x < a.x + a.width - 1
        && a.y < b.y + b.height - 1 && b.y < a.y + a.height - 1;
      assert.equal(overlaps, false, `${a.text} and ${b.text} have separate space`);
    }
  }
}

for (const { defaultFontSize, heatmapOnly, resourceOnly, widths } of [
  { defaultFontSize: 16, widths: [2560, 1280, 1920, 3440, 320] },
  { defaultFontSize: 24, heatmapOnly: true, widths: [360, 320, 390, 480, 1280] },
  { defaultFontSize: 32, widths: [1280, 320] },
  { defaultFontSize: 48, heatmapOnly: true, widths: [1280, 320] },
  { defaultFontSize: 64, resourceOnly: true, widths: [308, 320, 418, 419] },
]) test(`${heatmapOnly ? 'heatmap cells and labels' : 'chart plots and labels'} fit with a ${defaultFontSize}px browser default font`, { timeout: 120000 }, async t => {
  if (!firefoxBinary || !fs.existsSync(new URL('../dist/frontend/app.js', import.meta.url))) {
    assert.ok(!process.env.CI, 'CI requires Firefox and the built WebUI');
    return t.skip('Firefox or the built WebUI is unavailable');
  }
  const domEvent = globalThis.Event;
  globalThis.Event = NodeEvent;
  let server, browser;
  t.after(async () => {
    await browser?.close();
    if (server) await new Promise(resolve => server.close(resolve));
    globalThis.Event = domEvent;
  });
  server = await serveBuiltApp(() => false, undefined, {}, (url, json) => {
    const days = Number(url.searchParams.get('days')) || 30;
    if (url.pathname === '/api/owner/resources') json(resourceSnapshot());
    else if (url.pathname === platformMembersPath) json(platformSnapshot().members);
    else if (url.pathname.endsWith('/analytics')) {
      const analytics = browserAnalytics(days);
      const series = days === 90 ? analytics.series.map((day, i) => ({ ...day, warns: 9900 + i })) : analytics.series;
      if (url.pathname === '/api/platform/analytics') {
        // A positive bar for every day lets the test match bars and hit targets in order.
        json({ ...platformSnapshot(days), series: days === 90 ? series : series.map((day, i) => ({ ...day, joins: i % 5, leaves: 1 })) });
      } else json({ ...analytics, series });
    }
    else if (url.pathname === '/api/database-usage') json(usageOverview([usageDatabase(), usageDatabase({ id: 'shared', kind: 'guild' })]));
    else return false;
    return true;
  });
  browser = await launchFirefox(defaultFontSize);
  const evaluate = async (expression) => {
    const result = await browser.send('script.evaluate', {
      expression, target: { context: browser.context }, awaitPromise: true,
    });
    assert.equal(result.type, 'success', result.exceptionDetails?.text);
    return result.result.value;
  };
  await browser.send('browsingContext.navigate', {
    context: browser.context, url: `http://${server.address().address}:${server.address().port}/`, wait: 'complete',
  });

  const chartPages = [
    ['resources', '.br-legend', '#resources-cards > .br-card'],
    ['analytics', '.an-heatmap', '.an-grid > .an-span-7, .an-grid > .an-span-5'],
    ['platform-analytics', '#an-membership-readout', '.an-grid > .an-span-7, .an-grid > .an-span-5'],
    ['usage', '.du-gauge-scale', '#usage-cards > .du-card'],
  ];
  for (const [tab, ready, cards] of chartPages) {
    if ((heatmapOnly && tab !== 'analytics') || (resourceOnly && tab !== 'resources')) continue;
    await evaluate(`(async () => {
      const waitFor = async selector => {
        for (let i = 0; i < 100; i++) {
          const node = document.querySelector(selector);
          if (node) return node;
          await new Promise(resolve => setTimeout(resolve, 50));
        }
        throw new Error('Missing ' + selector);
      };
      (await waitFor('#hub-nav [data-hub="analytics"]')).click();
      (await waitFor('#tabs [data-tab="${tab}"]')).click();
      await waitFor('${ready}');
    })()`);
    let heights;
    for (const width of widths) {
      const name = `${tab} at ${width}px`;
      await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width, height: 900 } });
      if (tab === 'analytics' && defaultFontSize > 16) await t.test(`${name}: heatmap cells and labels fit`, async () => {
        assertHeatmapGeometry(JSON.parse(await evaluate(heatmapGeometryProbe)), defaultFontSize);
      });
      if (heatmapOnly) continue;
      const m = JSON.parse(await evaluate(`(async () => {
        await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
        const main = document.querySelector('#content');
        const all = selector => [...main.querySelectorAll(selector)];
        const box = node => node.getBoundingClientRect();
        const font = node => parseFloat(getComputedStyle(node).fontSize);
        const resourcePlots = all('.br-chart svg');
        const plots = ${resourceOnly === true}
          ? resourcePlots
          : all('.br-chart svg, .an-figure svg, .an-spark, .du-gauge-track, .du-share');
        const labels = ${resourceOnly === true}
          ? plots.flatMap(plot => [...plot.querySelectorAll('text')])
          : all('.br-chart svg text, .an-figure svg text, .br-legend-item, .an-readout-item, .du-legend, .du-gauge-scale span');
        const fontLabels = ${resourceOnly === true}
          ? labels.filter(node => node.matches('.an-axis-day') || (${width >= 340} && node.closest('svg').getAttribute('aria-label').startsWith('Bot CPU,')))
          : labels;
        const overlaps = (a, b) => a.left < b.right - 1 && b.left < a.right - 1 && a.top < b.bottom - 1 && b.top < a.bottom - 1;
        const collision = groups => groups.flatMap(group => group.flatMap((a, i) =>
          group.slice(i + 1).filter(b => overlaps(box(a), box(b))).map(b => a.textContent + ' / ' + b.textContent)));
        return JSON.stringify({
          bodyFont: font(document.body),
          labels: fontLabels.map(node => {
            const transform = node.getScreenCTM?.();
            return [node.textContent, font(node) * (transform?.a ?? 1), font(node) * (transform?.d ?? 1)];
          }),
          clipped: labels.flatMap(node => {
            const bounds = node.closest('svg, .du-gauge-scale');
            if (!bounds) return [];
            const a = box(node), b = box(bounds);
            const overflow = Math.max(b.left - a.left, a.right - b.right, b.top - a.top, a.bottom - b.bottom);
            return overflow > 1 ? [node.textContent + ' by ' + overflow.toFixed(1) + 'px'] : [];
          }),
          collisions: collision(plots.map(plot => [...plot.querySelectorAll('text')])
            .concat(all('.du-gauge-scale').map(scale => [...scale.querySelectorAll('span')]))),
          resourceRanges: resourcePlots.map(plot => {
            const axis = plot.querySelector('.an-gridline line');
            return { chart: plot.getAttribute('aria-label').split(',')[0], endpoints: [axis.x1.baseVal.value, axis.x2.baseVal.value],
              valueLabels: [...plot.querySelectorAll('.an-gridline text')].map(node => {
                const { top, bottom } = box(node);
                return { top, bottom };
              }),
              labels: [...plot.querySelectorAll('.an-axis-day')].map(node => ({ text: node.textContent,
                anchor: node.x.baseVal.getItem(0).value, mark: node.parentElement.querySelector('line').x1.baseVal.value,
                top: box(node).top })) };
          }),
          heights: plots.map(plot => box(plot).height),
          sparks: all('.an-spark').length,
          contentWidth: box(main).width,
          overflow: document.documentElement.scrollWidth - innerWidth,
          cardTops: all('${cards}').map(card => Math.round(box(card).top)),
        });
      })()`));
      const expectedBody = defaultFontSize * ROOT_UI_SCALE * 0.875;
      assert.ok(Math.abs(m.bodyFont - expectedBody) <= 0.05,
        `${name}: browser font preference applied (expected ~${expectedBody}, got ${m.bodyFont})`);
      assert.ok(m.labels.length > 0, `${name}: chart labels rendered`);
      const labelTolerance = (defaultFontSize * ROOT_UI_SCALE) / 16 + 0.1;
      for (const [label, horizontal, vertical] of m.labels) {
        assert.ok(Math.abs(horizontal - m.bodyFont) <= labelTolerance && Math.abs(vertical - m.bodyFont) <= labelTolerance,
          `${name}: ${label} renders at ${horizontal.toFixed(1)} × ${vertical.toFixed(1)} CSS px near ${m.bodyFont}px body text`);
      }
      if (resourceOnly) {
        const botCpu = m.resourceRanges.find(({ chart }) => chart === 'Bot CPU');
        assert.ok(botCpu, 'bot CPU chart rendered');
        assert.ok(m.heights.every(height => height === 280), `${name}: plots reach the height cap`);
        for (const { chart, valueLabels, labels } of m.resourceRanges) {
          assert.equal(valueLabels.length, 2, `${chart} shows both value labels`);
          const [upper, lower] = valueLabels;
          const overlap = upper.bottom - lower.top;
          assert.ok(overlap <= 1, `${chart} value labels overlap by ${overlap.toFixed(1)}px`);
          assert.ok(labels.length > 0, `${chart} shows a date label`);
          assert.ok(labels.every(({ top }) => lower.bottom <= top + 1), `${chart} value labels stay above the date rows`);
        }
        assert.equal(new Set(botCpu.labels.map(({ top }) => top)).size, 2, 'Bot CPU uses two date rows at the cap');
      }
      assert.deepEqual(m.clipped, [], `${name}: labels fit the plot`);
      assert.deepEqual(m.collisions, [], `${name}: axis labels have space`);
      if (tab === 'resources' && (resourceOnly || (width === 320 && defaultFontSize === 32))) {
        assert.ok(m.resourceRanges.some(({ chart }) => chart === 'Bot memory'), 'bot memory chart rendered');
        assert.ok(m.resourceRanges.some(({ chart }) => chart === 'API memory'), 'API memory chart rendered');
        for (const { chart, endpoints, labels } of m.resourceRanges) {
          const plotWidth = endpoints[1] - endpoints[0];
          const minimumPlotWidth = resourceOnly ? 32 : 1;
          assert.ok(plotWidth >= minimumPlotWidth, `${chart} needs a usable plot width at ${name}, got ${plotWidth}px`);
          assert.deepEqual(labels.map(({ text }) => text.slice(0, 6)), ['Nov 17', 'Nov 18'], `${chart} shows both dates`);
          labels.forEach(({ anchor, mark }, i) => {
            assert.equal(anchor, endpoints[i], `${chart} date stays at its endpoint`);
            assert.equal(mark, endpoints[i], `${chart} tick stays at its endpoint`);
          });
        }
      }
      assert.ok(m.heights.length > 0 && m.heights.every(height => height > 0 && height <= 280), `${name}: bounded plots`);
      heights ??= m.heights;
      assert.deepEqual(m.heights, heights, `${name}: plot heights are independent of width`);
      if (tab.includes('analytics')) assert.ok(m.sparks > 0, `${name}: KPI sparklines are covered`);
      assert.ok(m.contentWidth <= 1440, `${name}: capped content`);
      if (defaultFontSize === 16 && width === 2560) {
        // The previous stylesheet capped chart pages only when the app supplied chart-page.
        const legacyWidth = await evaluate(`(() => {
          const style = document.createElement('style');
          style.textContent = '#content { max-width: none; } #content:has(> .chart-page) { max-width: 1440px; }';
          document.head.append(style);
          try {
            return document.querySelector('#content').getBoundingClientRect().width;
          } finally {
            style.remove();
          }
        })()`);
        assert.equal(legacyWidth, 1440, `${name}: capped content with the previous stylesheet's width rules`);
      }
      assert.equal(m.cardTops.length, 2, `${name}: both cards present`);
      if (defaultFontSize === 16) {
        assert.ok(m.overflow <= 0, `${name}: no horizontal page overflow`);
        assert.equal(m.cardTops[0] === m.cardTops[1], width >= 1280, `${name}: desktop cards align and mobile cards stack`);
      }
    }
    if (tab.includes('analytics') && defaultFontSize === 32) await t.test(`${tab} at 320px: 90-day bars stay inside their hover columns`, async () => {
      const probes = JSON.parse(await evaluate(`(async () => {
        const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
        document.querySelector('[aria-label="Last 90 days"]').click();
        const charts = [
          ['enforcement', '.an-warns .an-bar'],
          ['membership', '.an-joins.an-bar'],
        ];
        const plot = kind => document.querySelector('svg[aria-describedby="an-' + kind + '-readout"]');
        for (let i = 0; i < 100 && charts.some(([kind]) => plot(kind)?.querySelectorAll('.an-hit').length !== 90); i++) await frame();
        const results = [];
        for (const [kind, selector] of charts) {
          const svg = plot(kind);
          const bars = [...svg.querySelectorAll(selector)];
          const hits = [...svg.querySelectorAll('.an-hit')];
          const escaped = bars.flatMap((bar, i) => {
            const target = hits[i]?.getBBox();
            const mark = bar.getBBox();
            const fits = target && mark.width > 0 && mark.x >= target.x - 0.001 && mark.x + mark.width <= target.x + target.width + 0.001
              && mark.y >= target.y - 0.01 && mark.y + mark.height <= target.y + target.height + 0.01;
            return fits ? [] : [i];
          });
          const bar = bars[0];
          svg.scrollIntoView({block: 'center'});
          await frame();
          const box = bar.getBoundingClientRect();
          const hovered = document.elementFromPoint(box.x + box.width / 2, box.y + box.height / 2);
          hovered?.dispatchEvent(new MouseEvent('mouseover', {bubbles: true}));
          await frame();
          const target = hits[0].getBBox();
          const cursor = svg.querySelector('.an-cursor')?.getBBox();
          results.push({ kind, bars: bars.length, hits: hits.length, slotWidth: hits[0].getBBox().width, escaped,
            hoveredIndex: hits.indexOf(hovered), day: document.querySelector('#an-' + kind + '-readout strong')?.textContent,
            cursorAligned: cursor?.x === target.x && cursor?.width === target.width });
        }
        return JSON.stringify(results);
      })()`));
      for (const { kind, bars, hits, slotWidth, escaped, hoveredIndex, day, cursorAligned } of probes) {
        assert.equal(hits, 90, `${kind}: every day has a hover column`);
        assert.equal(bars, hits, `${kind}: every day has a bar in the tested series`);
        assert.ok(slotWidth < 1, `${kind}: exercises subpixel day slots (${slotWidth}px)`);
        assert.deepEqual(escaped, [], `${kind}: every bar lies inside its own day column`);
        assert.equal(hoveredIndex, 0, `${kind}: hit testing the first bar selects the first day`);
        assert.equal(day, 'Aug 15', `${kind}: hover readout reports the first day`);
        assert.ok(cursorAligned, `${kind}: cursor matches the hovered day column`);
      }
    });
  }
});

// Opens the Members partial-import explanation, which sits mid-line after the status badge (#620).
const memberHelpProbe = `(async () => {
  const wait = () => new Promise(resolve => setTimeout(resolve, 50));
  const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  for (let i = 0; i < 200 && !document.querySelector('#hub-nav [data-hub="records"]'); i++) await wait();
  document.querySelector('#hub-nav [data-hub="records"]').click();
  for (let i = 0; i < 200 && !document.querySelector('#tabs [data-tab="members"]'); i++) await wait();
  document.querySelector('#tabs [data-tab="members"]').click();
  // A reload reopens the saved tab, so Members may already show the explanation; the click
  // then remounts it. Wait for that render before looking, not at the page it replaces.
  await frame();
  for (let i = 0; i < 200 && !document.querySelector('[aria-label="About partial results"]'); i++) await wait();
  await frame();
  const trigger = document.querySelector('[aria-label="About partial results"]');
  const before = document.documentElement.scrollWidth;
  trigger.focus();
  await frame();
  const tip = document.getElementById(trigger.getAttribute('aria-describedby'));
  const { left, right } = tip.getBoundingClientRect();
  return JSON.stringify({ shown: Boolean(tip && !tip.hidden), text: tip.textContent, left, right, viewport: document.documentElement.clientWidth,
    before, after: document.documentElement.scrollWidth, trigger: trigger.getBoundingClientRect().left });
})()`;

test('Members partial-import explanation opens inside narrow screens', { timeout: 180000 }, async t => {
  const missing = !firefoxBinary ? 'Firefox is not on PATH'
    : !fs.existsSync(new URL('../dist/frontend/app.js', import.meta.url)) ? 'dist/frontend is not built (npm run build --prefix tools/webui)' : null;
  if (missing) {
    assert.ok(!process.env.CI, `${missing}; CI requires this browser layout check`);
    t.skip(missing);
    return;
  }
  const domEvent = globalThis.Event;
  globalThis.Event = NodeEvent;
  let server, browser;
  t.after(async () => {
    await browser?.close();
    if (server) await new Promise(resolve => server.close(resolve));
    globalThis.Event = domEvent;
  });
  server = await serveBuiltApp(() => false, undefined,
    { status: 'running', phase: 'members', run_id: 'one', progress_revision: 2, processed: 42, total_estimate: 100, percent: 42, as_of: 1790000000000 });
  browser = await launchFirefox();
  const url = `http://127.0.0.1:${server.address().port}/`;
  for (const width of [320, 390, 1280]) {
    await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width, height: 800 } });
    await browser.send('browsingContext.navigate', { context: browser.context, url, wait: 'complete' });
    const { result } = await browser.send('script.evaluate', { expression: memberHelpProbe, target: { context: browser.context }, awaitPromise: true });
    const m = JSON.parse(result.value);
    assert.ok(m.shown, `${width}px: focus shows the explanation`);
    assert.equal(m.text, 'Results stay partial until the import finishes. Older join or ban dates may be missing.');
    assert.ok(m.left >= 0 && m.right <= m.viewport, `${width}px: explanation ${m.left}-${m.right} outside 0-${m.viewport} (trigger at ${m.trigger})`);
    assert.equal(m.after, m.before, `${width}px: opening the explanation widens the page`);
  }
});

// #624: in the real layout engine, viewing the last case of a full page opens its file on screen.
const caseFileProbe = `(async () => {
  const wait = () => new Promise(resolve => setTimeout(resolve, 50));
  const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  for (let i = 0; i < 200 && !document.querySelector('#hub-nav [data-hub="records"]'); i++) await wait();
  document.querySelector('#hub-nav [data-hub="records"]').click();
  for (let i = 0; i < 200 && !document.querySelector('#tabs [data-tab="cases"]'); i++) await wait();
  document.querySelector('#tabs [data-tab="cases"]').click();
  for (let i = 0; i < 200 && document.querySelectorAll('tbody tr').length < 50; i++) await wait();
  const buttons = [...document.querySelectorAll('button[aria-label^="Open case"]')];
  const pageHeight = document.documentElement.scrollHeight;
  buttons.at(-1).click();
  for (let i = 0; i < 200 && !document.querySelector('.case-view .case-who'); i++) await wait();
  for (let i = 0; i < 100 && !document.querySelector('.case-file img')?.naturalWidth; i++) await wait();
  await frame();
  const rect = element => { const { top, bottom, left, right } = element.getBoundingClientRect(); return { top, bottom, left, right }; };
  const view = document.querySelector('.case-view');
  const cards = [...document.querySelectorAll('.case-person-card')].map(rect);
  return JSON.stringify({ rows: buttons.length, pageHeight, viewport: { width: innerWidth, height: innerHeight },
    dialog: rect(view), header: document.querySelector('.case-header h2').textContent, cards,
    overflow: view.scrollWidth - view.clientWidth, image: document.querySelector('.case-file img')?.naturalWidth || 0,
    actions: rect(document.querySelector('.case-actions')) });
})()`;

test('the last case of a full page opens on screen and its file stacks on narrow screens', { timeout: 180000 }, async t => {
  const missing = !firefoxBinary ? 'Firefox is not on PATH'
    : !fs.existsSync(new URL('../dist/frontend/app.js', import.meta.url)) ? 'dist/frontend is not built (npm run build --prefix tools/webui)' : null;
  if (missing) {
    assert.ok(!process.env.CI, `${missing}; CI requires this browser layout check`);
    t.skip(missing);
    return;
  }
  const domEvent = globalThis.Event;
  globalThis.Event = NodeEvent;
  let server, browser;
  t.after(async () => {
    await browser?.close();
    if (server) await new Promise(resolve => server.close(resolve));
    globalThis.Event = domEvent;
  });
  const ids = Array.from({ length: 50 }, (_, i) => (i + 1).toString(16).padStart(32, '0'));
  const names = { '300000000000000001': { display_name: 'Spammy', username: 'spammer' }, '300000000000000002': { display_name: 'Kit Mod', username: 'kit.mod' } };
  const summary = { action: 'ban', outcome: 'succeeded', subject_id: '300000000000000001', actor_id: '300000000000000002', occurred_at_ms: 1790000000000 };
  // A 1x1 PNG: the evidence preview recognises it by its signature.
  const png = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC', 'base64');
  server = await serveBuiltApp(() => false, undefined, {}, (url, json, res) => {
    if (url.pathname.endsWith('/cases')) return json({ cases: ids, names, can_delete: true, summaries: Object.fromEntries(ids.map(id => [id, summary])) }), true;
    if (/\/evidence\/[0-9a-f]{32}$/.test(url.pathname)) { res.writeHead(200, { 'content-type': 'application/octet-stream' }); res.end(png); return true; }
    if (url.pathname.endsWith('/evidence')) return json({ evidence: [{ id: 'e'.repeat(32), bytes: png.length, channel_id: '400', message_id: '500', attachment_id: '600' }] }), true;
    if (url.pathname.endsWith('/history')) return json({ history: [{ id: 'h1', sequence: '1', entry: { actor_id: '300000000000000002', recorded_at_ms: 1790000100000, body: { note: { text: 'Checked.' } } } }], names }), true;
    if (/\/cases\/[0-9a-f]{32}$/.test(url.pathname)) return json({ case: { ...summary, source: { application: { operation_id: 'd'.repeat(32) } }, reason: 'Phishing link',
      evidence: { text: [{ channel_id: '400', message_id: '500', author_id: '300000000000000001', occurred_at_ms: 1789999990000, text: 'free nitro' }] } }, can_delete: true, names }), true;
    return false;
  });
  browser = await launchFirefox();
  const url = `http://127.0.0.1:${server.address().port}/`;
  for (const [width, height] of [[1280, 800], [390, 800]]) {
    await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width, height } });
    await browser.send('browsingContext.navigate', { context: browser.context, url, wait: 'complete' });
    const { result } = await browser.send('script.evaluate', { expression: caseFileProbe, target: { context: browser.context }, awaitPromise: true });
    assert.ok(result?.value, `${width}px: probe failed ${JSON.stringify(result)}`);
    const m = JSON.parse(result.value);
    assert.equal(m.rows, 50);
    assert.ok(m.pageHeight > m.viewport.height * 2, `${width}px: the full page scrolls, so a card below it would be off screen`);
    assert.equal(m.header, `Case ${ids.at(-1).slice(0, 8)}`);
    assert.ok(m.dialog.top >= 0 && m.dialog.bottom <= m.viewport.height && m.dialog.left >= 0 && m.dialog.right <= m.viewport.width,
      `${width}px: case file ${JSON.stringify(m.dialog)} outside the viewport ${JSON.stringify(m.viewport)}`);
    assert.ok(m.actions.bottom <= m.viewport.height, `${width}px: the action bar stays reachable`);
    assert.ok(m.overflow <= 0, `${width}px: the case file scrolls sideways by ${m.overflow}px`);
    assert.ok(m.image > 0, `${width}px: the image evidence shows a preview`);
    const [subject, moderator] = m.cards;
    if (width < 720) assert.ok(moderator.top >= subject.bottom, `${width}px: Who cards stack`);
    else assert.equal(Math.round(moderator.top), Math.round(subject.top), `${width}px: Who cards sit side by side`);
  }
});

test('text rule UI can save independent thresholds without generic escalation', async () => {
  const calls=[];
  const h=harness(async (url, options) => {
    if (options.method === 'PUT') calls.push(JSON.parse(options.body));
    return response({ settings:{}, rules:[], commands:[], log_channels:[], badwords:[] });
  });
  let modal=await h.app.editRule({name:'Text',rule_id:'repeat_text',effective:{enabled:true,dry_run:true,params:{mode:'exact_text',min_channels:3,window_secs:60,min_length:20},actions:[{action:'log'}]}});
  assert.equal(modal.querySelector('.escalation-step'), null, 'no strike ladder');
  assert.match(textOf(modal), /Minimum length/);
  await fire(findNode(modal,n=>n.textContent === 'Save'), 'click', {});
  assert.equal(calls[0].data.params.mode,'exact_text');
  assert.equal(calls[0].data.params.min_length,20);
  assert.equal(h.app.spamConfigured('repeat_text', calls[0].data),true);
  assert.match(textOf(h.app.ruleCard({name:'Text',rule_id:'repeat_text',effective:calls[0].data})), /dry-run/);
  modal = await h.app.editRule({name:'Text',rule_id:'repeat_text',effective:calls.at(-1).data});
  const toggle=findNode(modal,n=>n.localName==='label' && textOf(n).includes('Dry-run (log only)'));
  findNode(toggle,n=>n.localName==='input').checked=false;
  await fire(findNode(modal,n=>n.textContent==='Save'), 'click', {});
  assert.equal(calls.at(-1).data.dry_run,false);
  assert.deepEqual(calls.at(-1).data.actions.map(a=>a.action),['delete','ban']);
  const back=await h.app.editRule({name:'Text',rule_id:'repeat_text',effective:calls.at(-1).data});
  const backToggle=findNode(back,n=>n.localName==='label' && textOf(n).includes('Dry-run (log only)'));
  assert.equal(findNode(backToggle,n=>n.localName==='input').checked,false);
  findNode(backToggle,n=>n.localName==='input').checked=true;
  await fire(findNode(back,n=>n.textContent==='Save'), 'click', {});
  assert.equal(calls.at(-1).data.dry_run,true);
  assert.deepEqual(calls.at(-1).data.actions.map(a=>a.action),['log']);
});

test('image test UI rejects invalid thresholds before the API request', async () => {
  let sent=0;
  // Opening the editor reads picker names; only a save would mutate.
  const h=harness(async(url)=>{if (!url.endsWith('/server-names')) sent++;return response({});});
  const modal=await h.app.editRule({name:'Images',rule_id:'attachment_flood',effective:{enabled:true,params:{min_channels:1},actions:[]}});
  await fire(findNode(modal,n=>n.textContent === 'Save'), 'click', {});
  assert.equal(sent,0);
  assert.match(h.toast().textContent,/Channels must be/);
});


// #624: case details open in the shared dialog, outside the Cases list's own container.
const caseDialog = h => h.document.querySelector('.case-view');
// The dialog belongs to the application's main view, so these tests open Cases the way the sidebar does.
async function casesView(h) {
  h.app.state.config ??= { enrollment_id: 'membership' };
  h.app.navigate('cases');
  await settle();
  return h.document.querySelector('#content');
}

test('case administration reaches later pages, all admitted history and inline evidence', async () => {
  const ids = Array.from({length: 51}, (_, i) => (i + 1).toString(16).padStart(32, '0'));
  const calls = [];
  const h = harness(async (url) => {
    calls.push(url);
    const u = new URL(url, 'https://fixture.test');
    if (u.pathname.endsWith('/history')) {
      // The history contract admits 64 entries, so a full first page is the whole case.
      const start = Number(u.searchParams.get('after'));
      const count = Math.max(0, Math.min(Number(u.searchParams.get('limit')), 64 - start));
      return response({history: Array.from({length: count}, (_, i) => ({id: `n${start + i + 1}`, sequence: String(start + i + 1), entry: {recorded_at_ms: 1, body: {note: {text: `note ${start + i + 1}`}}}}))});
    }
    if (u.pathname.endsWith('/evidence')) return response({evidence: []});
    if (u.pathname.endsWith('/cases')) return u.searchParams.has('after')
      ? response({cases: ids.slice(50), can_delete: true, next_cursor: null})
      : response({cases: ids.slice(0, 50), can_delete: true, next_cursor: 'opaque%2Fcursor'});
    return response({can_delete: true, case: {action: 'warning', evidence: {text: [{text: '<script>literal excerpt</script>', message_id: '9', channel_id: '8', author_id: '7'}]}}});
  });
  const root = await casesView(h);
  await settle();
  const next = findNode(root, n => n.localName === 'button' && n.textContent === 'Next page');
  assert.equal(next.disabled, false);
  fire(next, 'click');
  await settle();
  assert.ok(calls.some(url => new URL(url, 'https://fixture.test').searchParams.get('after') === 'opaque%2Fcursor'));
  const caseButton = findNode(root, n => n.localName === 'button' && n.getAttribute('aria-label') === `Open case ${ids[50]}`);
  fire(caseButton, 'click');
  await settle();
  const dialog = caseDialog(h);
  assert.ok(dialog, 'the case opens in a dialog');
  assert.ok(textOf(dialog).includes('note 1'));
  assert.ok(textOf(dialog).includes('note 64'));
  assert.deepEqual(calls.filter(url => url.includes('/history')).map(url => new URL(url, 'https://fixture.test').searchParams.get('after')), ['0']);
  const excerpt = findNode(dialog, n => n.localName === 'pre');
  assert.equal(excerpt.textContent, '<script>literal excerpt</script>');
  assert.equal(next.disabled, true);
});

test('removed case recovery survives opening a new dashboard view and retries the exact identity', async () => {
  const id = 'a'.repeat(32);
  const calls = [];
  const h = harness(async (url, options) => {
    calls.push({url, method: options.method});
    if (options.method === 'DELETE') return response({removed: false, cleanup_pending: false});
    const u = new URL(url, 'https://fixture.test');
    return response({cases: u.searchParams.get('removed') === 'true' ? [id] : [], can_delete: true});
  });
  const root = h.app.tabCases();
  await settle();
  fire(findNode(root, n => n.textContent === 'Removed records / retry cleanup'), 'click');
  await settle();
  assert.ok(textOf(root).includes(id));
  await fire(findNode(root, n => n.localName === 'button' && n.getAttribute('aria-label') === 'Retry cleanup'), 'click');
  assert.ok(calls.some(c => c.method === 'DELETE' && c.url.endsWith('/cases/' + id)));
});

test('note retry retains intent after a lost response and blocks overlapping submits', async () => {
  const id = 'a'.repeat(32), posts = [];
  let resolveFirst;
  const h = harness(async (url, options) => {
    if (options?.method === 'POST' && options.body) {
      posts.push(JSON.parse(options.body));
      if (posts.length === 1) return await new Promise((resolve, reject) => { resolveFirst = () => reject(new Error('response lost')); });
      throw new Error('response lost');
    }
    if (url.includes('/history')) return response({history: []});
    if (url.includes('/evidence')) return response({evidence: []});
    if (url.endsWith('/cases?limit=50')) return response({cases: [id]});
    if (url.includes('/cases?')) return response({cases: [id]});
    return response({case: {action: 'warning', evidence: {}}, can_delete: true});
  });
  const root = await casesView(h);
  await settle();
  fire(findNode(root, n => n.localName === 'button' && n.getAttribute('aria-label') === `Open case ${id}`), 'click');
  await settle();
  const note = findNode(caseDialog(h), n => n.localName === 'textarea');
  const submit = findNode(caseDialog(h), n => n.localName === 'button' && n.textContent === 'Add note');
  assert.ok(note, textOf(root));
  note.value = 'same note';
  const first = fire(submit, 'click');
  await fire(submit, 'click');
  assert.equal(posts.length,1);
  resolveFirst(); await first; await settle();
  await fire(submit, 'click');
  assert.deepEqual(posts[1],posts[0]);
  note.value = 'different note';
  await fire(submit, 'click');
  assert.notEqual(posts[2].entry_id,posts[0].entry_id);
});

test('acknowledged case note no longer leaves a false unsaved warning', async () => {
  const id = 'b'.repeat(32);
  const h = harness(async (url, options) => {
    if (options?.method === 'POST' && options.body) return response({ ok: true });
    if (url.includes('/history')) return response({ history: [] });
    if (url.includes('/evidence')) return response({ evidence: [] });
    if (url.includes('/cases?')) return response({ cases: [id] });
    return response({ case: { action: 'warning', evidence: {} }, can_delete: true });
  });
  const root = await casesView(h);
  await settle();
  fire(findNode(root, n => n.localName === 'button' && n.getAttribute('aria-label') === `Open case ${id}`), 'click');
  await settle();
  const note = findNode(caseDialog(h), n => n.localName === 'textarea');
  note.value = 'saved note';
  h.app.markDirty();
  const submit = findNode(caseDialog(h), n => n.localName === 'button' && n.textContent === 'Add note');
  await fire(submit, 'click', {});
  assert.equal(h.app.isDirty(), false);
  assert.equal(findNode(caseDialog(h), n => n.localName === 'textarea').value, '', 'acknowledged note must not remain as a fresh draft');
});

// Exercise the mounted template preview, including draft edits, through its real renderer.
function markdownPreview(text) {
  const h = harness();
  h.app.state.config = {templates: [{event: 'automod', effective: text}]};
  h.app.navigate('templates');
  return {h, panel: h.document.querySelector('.template-preview .log-embed-description')};
}

for (const [name, input, selector, expected] of [
  ['heading 1', '# One', 'h1', 'One'],
  ['heading 2', '## Two', 'h2', 'Two'],
  ['heading 3', '### Three', 'h3', 'Three'],
  ['subtext', '-# Small **note**', 'small strong', 'note'],
  ['subtext links', '-# [Docs](https://example.test)', 'small a[href="https://example.test"]', 'Docs'],
  ['single-line quotes', '> **quoted**\n> second\nafter', 'blockquote strong', 'quoted'],
  ['multiline quotes', '>>> first\nsecond\n**third**', 'blockquote strong', 'third'],
  ['bullet lists', '- first\n* **second**', 'ul > li strong', 'second'],
  ['numbered lists', '3. first\n4. **second**', 'ol[start="3"] > li strong', 'second'],
  ['underline', '__under__', 'u', 'under'],
  ['strikethrough', '~~gone~~', 's', 'gone'],
  ['bold', '**bold**', 'strong', 'bold'],
  ['star italics', '*italic*', 'em', 'italic'],
  ['underscore italics', '_italic_', 'em', 'italic'],
  ['bold italics', '***both***', 'strong em', 'both'],
  ['nested emphasis and code', '__**bold `**literal**` end**__', 'u strong code', '**literal**'],
  ['bold inside italics', '*italic **bold** italic*', 'em > strong', 'bold'],
  ['italics closing with bold', '**bold *italic***', 'strong > em', 'italic'],
  ['underline inside underscore italics', '_italic __under__ italic_', 'em > u', 'under'],
  ['multiple-backtick code', '``literal `tick``', 'code', 'literal `tick'],
  ['spoilers', '||secret **bold**||', 'details summary', 'Spoiler'],
  ['inline code', '`**literal** <b>`', 'code', '**literal** <b>'],
  ['fenced code', '```js\n**literal** <b>\n```', 'pre code', '**literal** <b>'],
  ['masked links', '[**Docs**](https://example.test/a?x=1&y=2)', 'a strong', 'Docs'],
]) {
  test(`Markdown preview renders ${name}`, () => {
    const {panel} = markdownPreview(input);
    assert.equal(panel.querySelector(selector)?.textContent, expected);
  });
}

test('Markdown preview keeps escaping, code and unsafe URLs inert', () => {
  const input = String.raw`\# literal
\> literal
\- literal
\*\*literal\*\* \_\_literal\_\_ \~\~literal\~\~ \|\|literal\|\| \[label](https://example.test)
` + '\n<script>alert(1)</script><img src=x onerror=alert(1)>&lt;b&gt;\n'
    + '[bad](javascript:alert(1)) [bad](JaVaScRiPt:alert(1)) [bad](data:text/html,x) [bad](//example.test) [bad](https:\n//example.test)\n'
    + '`[bad](https://example.test) **literal**`';
  const {panel} = markdownPreview(input);
  assert.equal(panel.querySelector('script,img,b,a,blockquote,ul,h1,u,s,details'), null);
  assert.match(panel.textContent, /# literal/);
  assert.match(panel.textContent, /\*\*literal\*\*/);
  assert.match(panel.textContent, /<script>alert\(1\)<\/script>/);
  assert.match(panel.textContent, /&lt;b&gt;/);
  assert.ok(panel.innerHTML.includes('&lt;script&gt;'));
  assert.equal(panel.querySelector('code')?.textContent, '[bad](https://example.test) **literal**');
});

test('Markdown preview handles safe link attributes, nested lists and literal code blocks', () => {
  const {panel} = markdownPreview('[link](HTTP://example.test/a_(b)?x="&y=1)\n- parent\n  - nested\n```html\n<script> & **literal**\n# no heading\n```');
  assert.equal(panel.querySelector('a')?.getAttribute('href'), 'HTTP://example.test/a_(b)?x="&y=1');
  assert.equal(panel.querySelector('a')?.getAttribute('rel'), 'noreferrer noopener');
  assert.equal(panel.querySelector('a')?.getAttribute('onclick'), null);
  assert.equal(panel.querySelector('ul ul li')?.textContent, 'nested');
  assert.equal(panel.querySelector('pre code')?.textContent, '<script> & **literal**\n# no heading');
  assert.equal(panel.querySelector('script,h1'), null);
});

test('Markdown preview updates unsaved edits and preserves sample substitutions', async () => {
  const {h, panel} = markdownPreview('**Hello {user}**');
  assert.equal(panel.querySelector('strong')?.textContent, 'Hello Alice');
  const input = h.document.querySelector('.template-card textarea');
  input.value = '## Changed\n__under__ and ||secret||';
  await fire(input, 'input');
  assert.equal(panel.querySelector('h2')?.textContent, 'Changed');
  assert.equal(panel.querySelector('u')?.textContent, 'under');
  assert.equal(panel.querySelector('details')?.open, false);
});

// Use the production parser without the embed description's existing 4096-unit
// clipping. Instrument only string reads/searches, so CI load cannot hide a
// repeated suffix scan or make the regression depend on a wall-clock deadline.
function previewParser(maxWork = Infinity) {
  let work = 0;
  const charge = amount => {
    work += amount;
    assert.ok(work <= maxWork, `preview scan work ${work} exceeds ${maxWork}`);
  };
  const trackText = text => new Proxy({}, {
    get(_target, key) {
      if (typeof key === 'string' && /^\d+$/.test(key)) charge(1);
      const value = text[key];
      if (typeof value !== 'function') return value;
      return (...args) => {
        const result = value.apply(text, args);
        if (key === 'startsWith') charge(args[0].length);
        if (key === 'indexOf') charge((result < 0 ? text.length : result + args[0].length) - (args[1] || 0));
        if (key === 'slice') charge(result.length);
        return result;
      };
    },
  });
  const parserSource = source.slice(source.indexOf('function previewInline('));
  const instrumented = parserSource.replace('  const out = [];', '  text = trackText(text);\n  const out = [];');
  assert.notEqual(instrumented, parserSource, 'the production parser must be instrumented');
  const render = vm.runInNewContext(instrumented + '\npreviewMarkdown', {h: React.createElement, trackText});
  const plain = vm.runInNewContext(parserSource + '\npreviewMarkdown', {h: React.createElement});
  return {render, plain, work: () => work};
}

for (const [name, input, literal = true] of [
  ['unmatched brackets', '['.repeat(64000)],
  ['unmatched link destinations', '[a]('.repeat(16000)],
  ['labels without destinations', '[a]'.repeat(21333)],
  ['closers without labels', ']('.repeat(32000)],
  ['mixed brackets', '[[[]'.repeat(16000)],
  ['one late bracket', '['.repeat(63999) + ']'],
  ['one late link marker', '['.repeat(63998) + ']('],
  ['inner balanced destination after unmatched openers', '[a]('.repeat(15999) + '[b](x)'],
  ['unmatched backticks', 'a' + '`'.repeat(63999)],
  ['emphasis across unmatched backticks', '*' + '`'.repeat(63998) + 'a'],
  ['unmatched stars', '*'.repeat(64000)],
  ['unmatched underscores', '_'.repeat(64000)],
  ['unmatched tildes', '~'.repeat(64000)],
  ['unmatched pipes', '|'.repeat(64000)],
  // Each run is one tick longer than every later run, so it has no closer.
  ['shrinking backtick runs', Array.from({length: 357}, (_, i) => '`'.repeat(357 - i)).join('a'), false],
]) {
  test(`Markdown preview bounds scan work for ${name}`, t => {
    const parser = previewParser(input.length * 64);
    const result = parser.render(input);
    const start = performance.now();
    const plain = parser.plain(input);
    const elapsed = performance.now() - start;
    t.diagnostic(`${input.length} characters: ${parser.work()} string operations; uninstrumented parser ${elapsed.toFixed(3)} ms`);
    assert.equal(result.length, 1);
    assert.ok(parser.work() > 0);
    if (literal) {
      assert.equal(result[0].props.children.join(''), input);
      assert.equal(plain[0].props.children.join(''), input);
    } else {
      const markup = renderToStaticMarkup(React.createElement(React.Fragment, null, plain));
      assert.equal(renderToStaticMarkup(React.createElement(React.Fragment, null, result)), markup);
      assert.match(markup, /<code>/);
    }
  });
}

// Captured from main 3d80be82d020ee6c31244377a04abb6afe73f88f before
// changing the parser. These include #487/#504 fixtures; the nested-emphasis
// row uses Discord's result from #515.
const previewBaseline = [
  [
    "[**Docs**](https://example.test/a?x=1&y=2)",
    "<div><a href=\"https://example.test/a?x=1&amp;y=2\" target=\"_blank\" rel=\"noreferrer noopener\"><strong>Docs</strong></a></div>"
  ],
  [
    "[outer [inner]](https://example.test/a_(b))",
    "<div><a href=\"https://example.test/a_(b)\" target=\"_blank\" rel=\"noreferrer noopener\">outer [inner]</a></div>"
  ],
  [
    "[a]([b](https://example.test)",
    "<div>[a](<a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">b</a></div>"
  ],
  [
    "[a](unclosed [b](https://example.test)",
    "<div>[a](unclosed <a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">b</a></div>"
  ],
  [
    "[[[a](https://example.test)",
    "<div><a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">[[a</a></div>"
  ],
  [
    "[a](",
    "<div>[a](</div>"
  ],
  [
    "[a]",
    "<div>[a]</div>"
  ],
  [
    "](",
    "<div>](</div>"
  ],
  [
    "[[[]",
    "<div>[[[]</div>"
  ],
  [
    "[[[[late]",
    "<div>[[[[late]</div>"
  ],
  [
    "[[[[late](x)",
    "<div>[[[[late](x)</div>"
  ],
  [
    "[a](https://example.test/a_(b)) tail",
    "<div><a href=\"https://example.test/a_(b)\" target=\"_blank\" rel=\"noreferrer noopener\">a</a> tail</div>"
  ],
  [
    "[a](https://example.test/a_(b) tail",
    "<div>[a](https://example.test/a_(b) tail</div>"
  ],
  [
    "[a](javascript:alert(1)) **next**",
    "<div>[a](javascript:alert(1)) <strong>next</strong></div>"
  ],
  [
    "[a](//example.test) [b](https://example.test)",
    "<div>[a](//example.test) <a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">b</a></div>"
  ],
  [
    "[a](https://exa mple.test) [b](",
    "<div>[a](https://exa mple.test) [b](</div>"
  ],
  [
    "\\\\[escaped](https://example.test) [a\\\\](https://example.test)",
    "<div>\\<a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">escaped</a> <a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">a\\</a></div>"
  ],
  [
    "[a\\\\\\\\](https://example.test/a\\\\(b\\\\))",
    "<div>[a\\\\\\\\](https://example.test/a\\\\(b\\\\))</div>"
  ],
  [
    "[a\\\\\\\\\\\\](x) [b](https://example.test)",
    "<div>[a\\\\\\\\\\\\](x) <a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">b</a></div>"
  ],
  [
    "[a](https://example.test/a\\\\\\\\(b)) [b](https://example.test)",
    "<div>[a](https://example.test/a\\\\\\\\(b)) <a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">b</a></div>"
  ],
  [
    "[a `](literal)`](https://example.test)",
    "<div>[a `](literal)`](https://example.test)</div>"
  ],
  [
    "`[a](https://example.test)` [b]",
    "<div><code>[a](https://example.test)</code> [b]</div>"
  ],
  [
    "**[a](https://example.test)** _[b]_ __[c](bad)__",
    "<div><strong><a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">a</a></strong> <em>[b]</em> <u>[c](bad)</u></div>"
  ],
  [
    "*italic **bold** italic*",
    "<div><em>italic <strong>bold</strong> italic</em></div>"
  ],
  [
    "__**bold `**literal**` end**__",
    "<div><u><strong>bold <code>**literal**</code> end</strong></u></div>"
  ],
  [
    "***[a](https://example.test)*** ||[b](bad)||",
    "<div><strong><em><a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">a</a></em></strong> <details class=\"preview-spoiler\"><summary>Spoiler</summary>[b](bad)</details></div>"
  ],
  [
    "# [title](https://example.test)\r\n> [quote]\r\n- [[item]\n  - `[code]`",
    "<h1><a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">title</a></h1><blockquote><div>[quote]</div></blockquote><ul><li><div>[[item]</div><ul><li><div><code>[code]</code></div></li></ul></li></ul>"
  ],
  [
    ">>> [a](https://example.test)\n[b](",
    "<blockquote><div><a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">a</a></div><div>[b](</div></blockquote>"
  ],
  [
    "```md\n[a](https://example.test) **literal**\n```\n[a]",
    "<pre><code>[a](https://example.test) **literal**</code></pre><div>[a]</div>"
  ],
  [
    "[a](https://example.test) [b](https://example.test/(c))",
    "<div><a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">a</a> <a href=\"https://example.test/(c)\" target=\"_blank\" rel=\"noreferrer noopener\">b</a></div>"
  ],
  [
    "[a](https://example.test/a\\)b) [b](https://example.test)",
    "<div><a href=\"https://example.test/a)b\" target=\"_blank\" rel=\"noreferrer noopener\">a</a> <a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">b</a></div>"
  ],
  [
    "[a](https://example.test)\\[b](",
    "<div><a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">a</a>[b](</div>"
  ],
  [
    "[a](https://example.test) **[** [b](https://example.test)",
    "<div><a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">a</a> <strong>[</strong> <a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">b</a></div>"
  ],
  [
    "[a]([[[[x](bad)) [good](https://example.test)",
    "<div>[a]([[[[x](bad)) <a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">good</a></div>"
  ],
  [
    "[a](https://example.test/a_(b)) [x]([y](https://example.test)",
    "<div><a href=\"https://example.test/a_(b)\" target=\"_blank\" rel=\"noreferrer noopener\">a</a> [x](<a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">y</a></div>"
  ],
  [
    "Message deleted\n\n**Channel:** #general\n**Author:** @alice\n**Time:** `Nov 09, 2026 • 22:35:54 UTC`\n**Last observed text:** FREE NITRO https://example.test",
    "<div>Message deleted</div><div><br/></div><div><strong>Channel:</strong> #general</div><div><strong>Author:</strong> @alice</div><div><strong>Time:</strong> <code>Nov 09, 2026 • 22:35:54 UTC</code></div><div><strong>Last observed text:</strong> FREE NITRO https://example.test</div>"
  ],
  [
    "[link](HTTP://example.test/a_(b)?x=\"&y=1)\n- parent\n  - nested\n```html\n<script> & **literal**\n# no heading\n```",
    "<div><a href=\"HTTP://example.test/a_(b)?x=&quot;&amp;y=1\" target=\"_blank\" rel=\"noreferrer noopener\">link</a></div><ul><li><div>parent</div><ul><li><div>nested</div></li></ul></li></ul><pre><code>&lt;script&gt; &amp; **literal**\n# no heading</code></pre>"
  ],
  [
    "\\# literal\n\\> literal\n\\- literal\n<script>alert(1)</script>&lt;b&gt;\n[bad](https:\n//example.test)",
    "<div># literal</div><div>&gt; literal</div><div>- literal</div><div>&lt;script&gt;alert(1)&lt;/script&gt;&amp;lt;b&amp;gt;</div><div>[bad](https:</div><div>//example.test)</div>"
  ],
  // Code-span closers, captured from main 4c406d8ed6b3067bbb47a81410fc445122f7d5ae
  // before indexing backtick runs.
  [
    "a ``code` with tick`` b",
    "<div>a <code>code` with tick</code> b</div>"
  ],
  [
    "a ```x`` y````z",
    "<div>a <code>x`` y</code>`z</div>"
  ],
  [
    "a ```x`y`",
    "<div>a ``<code>x</code>y`</div>"
  ],
  [
    "a `x\\` y` z",
    "<div>a <code>x\\</code> y` z</div>"
  ],
  [
    "*a `*` b* _c ``_`` d_",
    "<div><em>a <code>*</code> b</em> <em>c <code>_</code> d</em></div>"
  ],
  [
    "**a ``**`` b `c**",
    "<div><strong>a <code>**</code> b `c</strong></div>"
  ],
  [
    "~~a `~~` ~~ ||b ```||``` c||",
    "<div><s>a <code>~~</code> </s> <details class=\"preview-spoiler\"><summary>Spoiler</summary>b <code>||</code> c</details></div>"
  ]
];

test('Markdown preview preserves main output for valid and malformed syntax', () => {
  const parser = previewParser();
  for (const [input, expected] of previewBaseline) {
    const html = renderToStaticMarkup(React.createElement(React.Fragment, null, parser.plain(input)));
    assert.equal(html, expected, JSON.stringify(input));
  }
});

test('Markdown preview preserves the complete long template on edit and save', async () => {
  let stored = '['.repeat(64000), saved;
  const config = () => ({enrollment_id: 'original', templates: [{event: 'automod', effective: stored}]});
  const h = harness(async (url, options) => {
    if (options.method === 'PUT' && url.endsWith('/templates/automod')) {
      saved = JSON.parse(options.body).template;
      stored = saved;
    }
    return response(url.endsWith('/config') ? config() : {});
  });
  h.app.state.config = config();
  h.app.navigate('templates');
  const input = h.document.querySelector('.template-card textarea');
  assert.equal(input.value, stored);
  assert.equal(input.hasAttribute('maxlength'), false);
  input.value = '[a]('.repeat(16000);
  await fire(input, 'input');
  assert.equal(input.value.length, 64000);
  await fire(findNode(h.document.querySelector('.template-card'), n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  assert.equal(saved, '[a]('.repeat(16000));
  assert.equal(h.app.state.config.templates[0].effective, saved);
  assert.equal(h.document.querySelector('.template-card textarea').value, saved);
});

test('preview token is sent on API requests from this tab', async () => {
  let headers;
  const { app, session } = harness(async (_url, options) => {
    headers = options.headers;
    return { ok: true, headers: { get: () => null }, text: async () => '{}' };
  });
  session.set('jmodguard_preview', 'preview-token');
  await app.api('/api/me');
  assert.equal(headers['x-jmodguard-preview'], 'preview-token');
});

test('preview fragment remains fail-closed when session storage is blocked', async () => {
  let headers;
  const blocked = {
    get() { throw new Error('blocked'); },
    set() { throw new Error('blocked'); },
    delete() { throw new Error('blocked'); },
  };
  const h = harness(async (_url, options) => {
    headers = options.headers;
    return { ok: true, headers: { get: () => null }, text: async () => '{}' };
  }, new Map(), blocked);
  h.location.hash = '#preview=fragment-token';
  h.app.capturePreviewToken();
  assert.equal(h.app.currentPreviewToken(), 'fragment-token');
  await h.app.api('/api/me');
  assert.equal(headers['x-jmodguard-preview'], 'fragment-token');
  assert.equal(h.historyUrls.length, 0);

  let reloadHeaders;
  const reloaded = harness(async (_url, options) => {
    reloadHeaders = options.headers;
    return { ok: true, headers: { get: () => null }, text: async () => '{}' };
  }, new Map(), blocked);
  reloaded.location.hash = h.location.hash;
  reloaded.app.capturePreviewToken();
  await reloaded.app.api('/api/me');
  assert.equal(reloadHeaders['x-jmodguard-preview'], 'fragment-token');
});

test('preview fragment survives later storage loss and is removed on explicit return', async () => {
  const session = new Map();
  const first = harness(async () => ({
    ok: true,
    headers: { get: () => null },
    text: async () => '{}',
  }), new Map(), session);
  first.location.hash = '#preview=durable-token&tab=cases';
  first.app.capturePreviewToken();
  assert.equal(session.get('jmodguard_preview'), 'durable-token');
  assert.equal(first.historyUrls.length, 0);

  session.clear();
  let headers;
  const reloaded = harness(async (_url, options) => {
    headers = options.headers;
    return { ok: true, headers: { get: () => null }, text: async () => '{}' };
  }, new Map(), session);
  reloaded.location.hash = first.location.hash;
  reloaded.app.capturePreviewToken();
  await reloaded.app.api('/api/me');
  assert.equal(headers['x-jmodguard-preview'], 'durable-token');

  reloaded.app.returnFromPreview();
  assert.equal(reloaded.app.currentPreviewToken(), null);
  assert.deepEqual(reloaded.historyUrls, ['/#tab=cases']);
});

test('preview bearer is not accepted from a query string', async () => {
  let headers;
  const h = harness(async (_url, options) => {
    headers = options.headers;
    return { ok: true, headers: { get: () => null }, text: async () => '{}' };
  });
  h.location.search = '?preview=query-token';
  h.app.capturePreviewToken();
  assert.equal(h.app.currentPreviewToken(), null);
  await h.app.api('/api/me');
  assert.equal(headers['x-jmodguard-preview'], undefined);
});

test('expired preview clears the bearer and leaves the preview tab', async () => {
  const h = harness(async () => ({
    ok: false,
    status: 410,
    headers: { get: () => null },
    text: async () => JSON.stringify({ error: 'preview expired', code: 'preview_expired' }),
  }));
  h.session.set('jmodguard_preview', 'expired-token');
  await assert.rejects(h.app.api('/api/me'), /preview expired/);
  assert.equal(h.session.has('jmodguard_preview'), false);
  assert.equal(h.location.replaced, '/');
});

test('View as hands the preview bearer through a URL fragment', async () => {
  const h = harness(async () => ({
    ok: true,
    headers: { get: () => null },
    text: async () => JSON.stringify({ token: 'new-preview-token' }),
  }));
  h.app.state.me.is_bot_owner = true;
  h.app.bindOwnerTools();
  const button = findNode(h.nodes.get('#owner-tools'), n => n.textContent === 'View as…');
  await fire(button, 'click');
  assert.equal(h.opened[0][0], '/#preview=new-preview-token');
  assert.equal(h.opened[0][1], '_blank');
  assert.equal(h.opened[0][2], 'noopener');
});

test('only the owner sees the same-origin Administration link', () => {
  const h = harness();
  h.app.state.me.is_bot_owner = false;
  h.app.bindOwnerTools();
  assert.equal(findNode(h.nodes.get('#owner-tools'), n => n.textContent === 'Administration'), null);
  h.app.state.me.is_bot_owner = true;
  h.app.bindOwnerTools();
  const link = findNode(h.nodes.get('#owner-tools'), n => n.textContent === 'Administration');
  assert.equal(link.getAttribute('href'), '/administration/index.html');
});

test('unauthenticated blocked-storage preview never exposes owner login', async () => {
  const blocked = {
    get() { throw new Error('blocked'); },
    set() { throw new Error('blocked'); },
    delete() { throw new Error('blocked'); },
  };
  const h = harness(async () => ({
    ok: false,
    status: 401,
    headers: { get: () => null },
    text: async () => JSON.stringify({ error: 'not authenticated' }),
  }), new Map(), blocked);
  h.location.hash = '#preview=still-read-only';
  h.app.capturePreviewToken();

  await h.app.init();

  assert.equal(h.nodes.get('#startup-view').classList.contains('hidden'), false);
  assert.equal(h.nodes.get('#login-view'), null);
  assert.equal(h.nodes.get('#preview-return-link').classList.contains('hidden'), false);
  assert.match(h.nodes.get('#startup-status').textContent, /preview is no longer signed in/i);
  assert.equal(h.app.currentPreviewToken(), 'still-read-only');

  h.app.returnFromPreview();
  assert.equal(h.app.currentPreviewToken(), null);
});

test('post-boot preview authentication loss enters the unavailable state', async () => {
  const session = new Map([['jmodguard_preview', 'preview-token']]);
  const h = harness(async () => ({
    ok: false,
    status: 401,
    headers: { get: () => null },
    text: async () => JSON.stringify({ error: 'not authenticated' }),
  }), new Map(), session);

  await assert.rejects(h.app.api('/api/guilds/10/cases'), /not authenticated/);

  assert.equal(h.nodes.get('#startup-view').classList.contains('hidden'), false);
  assert.equal(h.nodes.get('#login-view'), null);
  assert.equal(h.nodes.get('#preview-return-link').classList.contains('hidden'), false);
});

test('production session-expired response enters preview unavailable state', async () => {
  const session = new Map([['jmodguard_preview', 'preview-token']]);
  const h = harness(async () => ({
    ok: false,
    status: 400,
    headers: { get: () => null },
    text: async () => JSON.stringify({ error: 'session expired' }),
  }), new Map(), session);

  await h.app.init();

  assert.equal(h.nodes.get('#startup-view').classList.contains('hidden'), false);
  assert.equal(h.nodes.get('#login-view'), null);
  assert.equal(h.nodes.get('#preview-return-link').classList.contains('hidden'), false);
});

test('private downloads share preview authentication-loss handling', async () => {
  for (const [status, message] of [[401, 'not authenticated'], [400, 'session expired']]) {
    const session = new Map([['jmodguard_preview', 'preview-token']]);
    const h = harness(async () => ({
      ok: false,
      status,
      text: async () => JSON.stringify({ error: message }),
    }), new Map(), session);

    await assert.rejects(h.app.downloadPrivate('/api/guilds/10/cases/1/evidence/2'), new RegExp(message));

    assert.equal(h.nodes.get('#startup-view').classList.contains('hidden'), false);
    assert.equal(h.nodes.get('#login-view'), null);
    assert.equal(h.nodes.get('#preview-return-link').classList.contains('hidden'), false);
  }
});

test('parseSnowflake keeps IDs as digit strings', () => {
  const h = harness();
  assert.equal(h.app.parseSnowflake('9007199254740993'), '9007199254740993');
  assert.equal(h.app.parseSnowflake('<#9007199254740993>'), '9007199254740993');
  assert.equal(h.app.parseSnowflake('https://discord.com/channels/10/9007199254740993'), '9007199254740993');
  assert.equal(h.app.parseSnowflake('general'), '');
  assert.equal(h.app.parseSnowflake('<@&9007199254740993>'), '9007199254740993');
  assert.equal(h.app.parseSnowflake('<@!9007199254740993>'), '9007199254740993');
  const roles = h.app.splitIds('<@&9007199254740993>, 11');
  assert.equal(roles.length, 2);
  assert.equal(roles[0], '9007199254740993');
  assert.equal(roles[1], '11');
  const empty = h.app.splitIds('');
  assert.equal(empty.length, 0);
  assert.throws(
    () => h.app.splitIds('not-an-id, 22'),
    /digits, mentions, or channel URLs/,
  );
});

test('loadConfig reads guild config with POST', async () => {
  const calls = [];
  const { app } = harness(async (url, opts) => {
    calls.push({ url, method: opts.method });
    return response({ settings: { prefix: '!' } });
  });
  await app.loadConfig();
  assert.deepEqual(calls[0], { url: `/api/guilds/${app.state.guildId}/config`, method: 'POST' });
});

test('cross-origin dashboard config loads and saves use credentialed fetches', async () => {
  const calls = [];
  const h = harness(async (url, { method, credentials }) => {
    calls.push({ url, method, credentials });
    return response({ enrollment_id: 'membership', settings: { prefix: '!' } });
  });
  h.window.JMODGUARD_API_BASE = 'https://api.example.test';
  const path = `/api/guilds/${h.app.state.guildId}`;

  assert.equal(await h.app.loadConfig(), true);
  await h.app.api(`${path}/settings`, 'PUT', { prefix: '?' });

  assert.deepEqual(calls.map(({ url, method }) => `${method} ${url}`), [
    `POST https://api.example.test${path}/config`,
    `PUT https://api.example.test${path}/settings`,
  ]);
  assert.deepEqual(calls.map(({ credentials }) => credentials), ['include', 'include']);
});

test('signed-out landing footer links to public policies on the page origin', async () => {
  const dashboard = fs.readFileSync(new URL('../dist/frontend/index.html', import.meta.url), 'utf8');
  const stylesheet = fs.readFileSync(new URL('../dist/frontend/style.css', import.meta.url), 'utf8');
  assert.match(dashboard, /id="app"/);
  assert.match(stylesheet, /\.legal-links\b/);
  for (const splitOrigin of [false, true]) {
    const h = harness(async () => ({
      ok: false,
      status: 401,
      headers: { get: () => null },
      text: async () => JSON.stringify({ error: 'not authenticated' }),
    }));
    const apiOrigin = new URL(h.document.URL);
    apiOrigin.hostname = `api.${apiOrigin.hostname}`;
    h.window.JMODGUARD_API_BASE = splitOrigin ? apiOrigin.origin : '';
    await h.app.init();
    await settle();
    const links = h.document.querySelectorAll('#login-view footer nav[aria-label="Policies"] a');
    assert.deepEqual(Array.from(links, link => [link.textContent, link.href]), [
      ['Privacy Policy', `${h.window.location.origin}/privacy`],
      ['Terms of Service', `${h.window.location.origin}/terms`],
    ]);
  }
});

test('signed-in dashboard footer links to public policies on the page origin', async () => {
  const h = harness(async () => response({ user: { id: '123456789012345678' }, guilds: [] }));
  h.window.JMODGUARD_API_BASE = 'https://api.example.test';
  await h.app.init();
  await settle();
  const links = h.document.querySelectorAll('#main-view footer.workspace-footer nav[aria-label="Policies"] a');
  assert.deepEqual(Array.from(links, link => [link.textContent, link.href]), [
    ['Privacy Policy', `${h.window.location.origin}/privacy`],
    ['Terms of Service', `${h.window.location.origin}/terms`],
  ]);
});

test('unauthenticated settings save returns to login', async () => {
  const h = harness(async () => ({
    ok: false,
    status: 400,
    headers: { get: () => null },
    text: async () => JSON.stringify({ error: 'not authenticated' }),
  }));
  h.app.state.config = { settings: { prefix: '!', bot_name: 'Guard' }, settings_override: {}, global_settings: { prefix: '/' } };
  h.app.state.tab = 'settings';
  h.app.tabSettings();
  const inputs = h.elements.filter(n => n.localName === 'input');
  const save = h.elements.find(n => n.localName === 'button' && n.textContent === 'Save');
  inputs[0].value = '?';
  await fire(save, 'click', {});
  assert.equal(h.nodes.get('#login-view').classList.contains('hidden'), false);
});


test('workspace assets use local sources and shared package tooling', () => {
  const html = fs.readFileSync(new URL('../frontend/index.html', import.meta.url), 'utf8');
  const js = fs.readFileSync(new URL('../frontend/app.js', import.meta.url), 'utf8');
  assert.doesNotMatch(html, /https?:\/\//);
  assert.doesNotMatch(js, /esm\.sh|cdn\.jsdelivr\.net|JMODGUARD_ESM_BASE|JMODGUARD_DAISYUI_HREF/);
  assert.equal(fs.existsSync(new URL('../frontend/package.json', import.meta.url)), false);
  assert.equal(fs.existsSync(new URL('../frontend/node_modules', import.meta.url)), false);
});

test('unauthenticated log-channel mutation returns to login', async () => {
  const h = harness(async () => ({
    ok: false,
    status: 400,
    headers: { get: () => null },
    text: async () => JSON.stringify({ error: 'not authenticated' }),
  }));
  const err = Object.assign(new Error('not authenticated'), { status: 400 });
  assert.equal(h.app.handleAuthLoss(err), true);
  await settle();
  assert.equal(h.nodes.get('#login-view').classList.contains('hidden'), false);
});

test('rule badges separate status from heading and preserve distinct semantic variants', () => {
  const { app } = harness();
  for (const [enabled, dry_run, variant] of [[true, false, 'rule-badge-on'], [true, true, 'rule-badge-dry'], [false, false, 'rule-badge-off']]) {
    const card = app.ruleCard({ name: 'Mention spam', rule_id: 'mention_spam', global: {}, guild_override: {}, effective: { enabled, dry_run } });
    assert.equal(textOf(findNode(card, n => n.localName === 'h3')), 'Mention spam');
    const badge = findNode(card, n => String(n.className).split(/\s+/).includes(variant));
    assert.ok(badge, variant);
    assert.equal(badge.getAttribute('data-variant'), 'outline');
    assert.ok(findNode(card, n => String(n.className).split(/\s+/).includes('scope-tag')));
    assert.ok(findNode(card, n => String(n.className).split(/\s+/).includes('override-tag')));
  }
});

test('escalation editor labels numeric fields and saves edited threshold, duration and reason values', async () => {
  let submitted;
  const h = harness(async (url, options) => {
    if (options.method === 'PUT') submitted = JSON.parse(options.body);
    return response({ settings: {}, rules: [], commands: [], log_channels: [], badwords: [] });
  });
  const modal = await h.app.editRule({ name: 'Mention spam', rule_id: 'mention_spam', effective: { enabled: true, dry_run: true, params: {}, actions: [{ at: 1, action: 'warn', duration_minutes: 0, delete_days: 1, reason: 'spam' }] } });
  const label = (text) => findNode(modal, n => n.localName === 'label' && textOf(n).startsWith(text));
  // #621: each step shows only its own action's setting.
  assert.equal(label('Timeout (minutes)'), null, 'warn has no minutes');
  assert.equal(label('Ban behavior'), null, 'warn has no ban behavior');
  await chooseOption(modal.querySelector('.escalation-step select'), 'Timeout');
  assert.ok(label('Timeout (minutes)'));
  assert.equal(label('Timeout (minutes)').control.value, '0', 'an escalation step keeps its saved minutes');
  assert.equal(label('Ban behavior'), null);
  for (const [text, value] of [['Strike count', '3'], ['Timeout (minutes)', '15'], ['Reason template', 'Updated reason']]) {
    const wrapper = label(text);
    assert.ok(wrapper, text);
    const input = wrapper.control;
    assert.equal(input?.localName, 'input');
    input.value = value;
    await fire(input, 'change');
  }
  assert.match(textOf(modal.querySelector('.rule-summary')), /: Strike 3: Timeout 15 min\. Dry-run: only logs\.$/);
  await chooseOption(modal.querySelector('.escalation-step select'), 'Ban');
  assert.equal(label('Timeout (minutes)'), null, 'ban hides minutes');
  assert.equal(label('Ban behavior').control.value, 'legacy', 'existing day count stays selected');
  await fire(findNode(modal, n => n.localName === 'button' && n.textContent === 'Save'), 'click', {});
  assert.equal(submitted.data.actions[0].at, 3);
  assert.equal(submitted.data.actions[0].action, 'ban');
  assert.equal(submitted.data.actions[0].duration_minutes, 15);
  assert.equal(submitted.data.actions[0].delete_days, 1, 'editing other fields preserves legacy days');
  assert.equal(submitted.data.actions[0].reason, 'Updated reason');
});

// #621: one plain-language summary per rule, in the bot's own terms (automod.rs).
test('rule editor summary describes every built-in rule and custom rule and updates live', async () => {
  const h = harness(async () => response({ roles: [], channels: [] }));
  const summary = (modal) => textOf(modal.querySelector('.rule-summary'));
  const ban = { at: 1, action: 'ban', delete_days: 0, purge_last_hour: false };
  for (const [rule_id, effective, expected] of [
    ['mention_spam', { enabled: true, dry_run: true, params: { window_secs: 10, max_mentions_in_window: 5 }, actions: [ban] },
      'When someone sends more than 5 @everyone, @here or role mentions within 10 seconds: Ban (keep messages). Dry-run: only logs.'],
    ['velocity', { enabled: true, dry_run: false, params: {}, actions: [{ at: 1, action: 'delete' }, { at: 2, action: 'timeout', duration_minutes: 30 }, { at: 4, action: 'kick' }] },
      'When someone sends more than 8 messages within 10 seconds: Strike 1: Delete the message · Strike 2: Timeout 30 min · Strike 4: Kick.'],
    ['new_member_url', { enabled: true, dry_run: false, params: { grace_secs: 120 }, actions: [{ at: 1, action: 'kick' }] },
      'When a member posts a link or invite within 120 seconds of joining: Kick.'],
    ['account_age', { enabled: false, dry_run: false, params: { min_age_days: 3 }, actions: [{ at: 1, action: 'log' }] },
      'When an account younger than 3 days posts a message: Log only. Off: the rule is ignored.'],
    ['invite', { enabled: true, dry_run: false, params: { allowlist_codes: ['ok'] }, actions: [{ at: 1, action: 'delete' }] },
      "When someone posts a Discord invite that isn't on the allowed list: Delete the message."],
    ['badword', { enabled: true, dry_run: false, params: {}, actions: [{ ...ban, purge_last_hour: true }] },
      'When a message matches your Badwords list: Ban (delete last hour).'],
    ['attachment_flood', { enabled: true, dry_run: false, params: { mode: 'exact_image', min_channels: 3, min_attachments: 2, window_secs: 60 }, actions: [{ at: 1, action: 'delete' }, ban] },
      'When someone posts the same 2 or more images in 3 or more channels within 60 seconds: Delete the messages and ban (keep messages).'],
    ['repeat_text', { enabled: true, dry_run: true, params: { mode: 'exact_text', min_channels: 3, min_length: 20, window_secs: 60 }, actions: [{ at: 1, action: 'log' }] },
      'When someone posts the same text (at least 20 characters) in 3 or more channels within 60 seconds: Delete the messages and ban (keep messages). Dry-run: only logs.'],
    ['known_spam', { enabled: true, dry_run: false, params: {}, actions: [{ ...ban, purge_last_hour: true }] },
      'When a message matches Known spam: Ban and delete the last hour of messages.'],
    ['custom:0123456789abcdef', { name: 'Links', enabled: true, dry_run: true, params: { kind: 'channel_content', links: true, attachments: false }, actions: [{ at: 1, action: 'timeout', duration_minutes: 10 }] },
      'When someone posts a link: Timeout 10 min. Dry-run: only logs.'],
  ]) {
    const modal = await h.app.editRule({ name: rule_id, rule_id, effective });
    assert.equal(summary(modal), expected, rule_id);
    // Every rule uses the same sections; only Trigger differs.
    assert.deepEqual([...modal.querySelectorAll('.editor-section-title')].map(textOf),
      ['Trigger', 'Actions', 'Exceptions', 'Scope'], rule_id);
    assert.ok(modal.querySelector('details.editor-advanced'), `${rule_id} keeps advanced options collapsed`);
    await fire(findNode(modal, n => n.localName === 'button' && n.textContent === 'Cancel'), 'click');
  }

  const modal = await h.app.editRule({ name: 'Mention spam', rule_id: 'mention_spam', effective: { enabled: true, dry_run: true, params: {}, actions: [ban] } });
  const input = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Maximum mentions in window').control;
  input.value = '7'; await fire(input, 'input');
  assert.match(summary(modal), /^When someone sends more than 7 @everyone/);
  input.value = ''; await fire(input, 'input');
  assert.match(summary(modal), /more than … @everyone/);
  await fire(findNode(modal, n => n.localName === 'label' && textOf(n) === 'Dry-run (log only)').control, 'change', { target: { checked: false } });
  assert.match(summary(modal), /Ban \(keep messages\)\.$/);
  await chooseOption(modal.querySelector('.ban-behavior select'), 'Delete last hour');
  assert.match(summary(modal), /Ban \(delete last hour\)\.$/);
  await fire(findNode(modal, n => n.localName === 'label' && textOf(n) === 'Enabled').control, 'change', { target: { checked: false } });
  assert.match(summary(modal), /Off: the rule is ignored\.$/);
});

test('rule exception pickers show server names and save only the chosen IDs', async () => {
  const requests = [];
  let saved;
  const names = {
    roles: [
      { id: '987654321098765432', name: '@everyone', color: 0, position: 0, managed: false },
      { id: '9007199254740993', name: 'Moderators', color: 0x3498db, position: 3, managed: false },
      { id: '9007199254740994', name: 'Helpers', color: 0, position: 2, managed: false },
    ],
    channels: [
      { id: '50', name: 'Staff', kind: 'category', parent_id: null, position: 0 },
      { id: '9007199254740995', name: 'mod-chat', kind: 'text', parent_id: '50', position: 1 },
      { id: '9007199254740996', name: 'Lounge', kind: 'voice', parent_id: null, position: 2 },
    ],
  };
  const h = harness(async (url, options) => {
    requests.push({ url, method: options.method, enrollment: options.headers['x-jmodguard-enrollment'] });
    if (url.endsWith('/server-names')) return response(names);
    if (url.endsWith('/members/names')) return response({ '9007199254740997': 'Known Member' });
    if (url.includes('/members?')) return response({ members: [{ user_id: '9007199254740998', display_name: 'Searched Member' }] });
    if (options.method === 'PUT') saved = JSON.parse(options.body).data;
    return response({ settings: {}, rules: [], commands: [], log_channels: [], badwords: [] });
  });
  h.app.state.config = { enrollment_id: 'page-membership', rules: [] };
  const modal = await h.app.editRule({ name: 'Mention spam', rule_id: 'mention_spam', effective: {
    enabled: true, dry_run: true, params: {}, actions: [{ at: 1, action: 'warn' }],
    whitelist_roles: ['9007199254740993'], whitelist_channels: [], whitelist_users: ['9007199254740997'], include_channels: [],
  } });
  await settle();
  assert.ok(requests.every((r) => r.method === 'POST'), 'picker reads use POST so a CDN cannot reuse them');
  // The API refuses scoped reads without the loaded page's membership.
  assert.deepEqual(requests.filter((r) => r.url.endsWith('/server-names')).map((r) => r.enrollment), ['page-membership']);
  assert.deepEqual(requests.filter((r) => r.url.endsWith('/members/names')).map((r) => r.enrollment), ['page-membership']);
  const chips = (label) => [...modal.querySelectorAll(`ul.picker-chips[aria-label="${label}"] .picker-chip-text`)].map(textOf);
  assert.deepEqual(chips('Skip roles'), ['@Moderators']);
  assert.deepEqual(chips('Skip users'), ['Known Member']);
  const control = (label) => findNode(modal, n => n.localName === 'label' && textOf(n) === label).control;
  const roleOptions = [...control('Skip roles').options].map((o) => o.textContent);
  assert.deepEqual(roleOptions, ['Add a role…', '@Moderators', '@Helpers'], '@everyone is not offered');
  assert.equal(h.app.isDirty(), false);
  await chooseOption(control('Skip roles'), '@Helpers');
  assert.equal(h.app.isDirty(), true);
  const channels = control('Skip channels');
  assert.deepEqual([...channels.querySelectorAll('optgroup')].map((g) => g.label), ['Staff']);
  await chooseOption(channels, '#mod-chat');
  assert.deepEqual(chips('Skip channels'), ['#mod-chat']);
  // IDs the snapshot lacks, such as a thread, can still be added by ID.
  const channelId = findNode(modal, n => n.getAttribute?.('aria-label') === 'Add a channel by ID');
  channelId.value = 'https://discord.com/channels/987654321098765432/9007199254741000'; await fire(channelId, 'input');
  await fire(channelId, 'keydown', { key: 'Enter' });
  assert.deepEqual(chips('Skip channels'), ['#mod-chat', 'Channel 9007199254741000']);
  await fire(findNode(modal, n => n.localName === 'button' && n.getAttribute('aria-label') === 'Remove @Moderators'), 'click');
  const search = control('Skip users');
  search.value = 'sear'; await fire(search, 'input');
  await settleMemberSearch(h);
  assert.match(requests.at(-1).url, /\/members\?q=sear&limit=8&status=current$/);
  await fire(findNode(modal, n => n.localName === 'button' && textOf(n).startsWith('Searched Member')), 'click');
  assert.deepEqual(chips('Skip users'), ['Known Member', 'Searched Member']);
  await fire(findNode(modal, n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  assert.deepEqual(saved.whitelist_roles, ['9007199254740994']);
  assert.deepEqual(saved.whitelist_channels, ['9007199254740995', '9007199254741000']);
  assert.deepEqual(saved.whitelist_users, ['9007199254740997', '9007199254740998']);
  assert.deepEqual(saved.include_channels, []);
});

// Picker boxes that are replaced by named choices when the snapshot arrives.
const pickerNames = {
  roles: [
    { id: '9007199254740993', name: 'Moderators', color: 0, position: 3, managed: false },
  ],
  channels: [
    { id: '9007199254740995', name: 'mod-chat', kind: 'text', parent_id: null, position: 1 },
  ],
};
const pickerRule = { name: 'Mention spam', rule_id: 'mention_spam', effective: {
  enabled: true, dry_run: true, params: {}, actions: [{ at: 1, action: 'warn' }],
  whitelist_roles: [], whitelist_channels: [], whitelist_users: [], include_channels: [],
} };
const pickerLabelled = (modal, label) => findNode(modal, n => n.localName === 'label' && textOf(n) === label).control;
const pickerByName = (modal, label) => findNode(modal, n => n.getAttribute?.('aria-label') === label);

test('both rule editors batch saved user exception labels and keep missing member fallbacks', async () => {
  const custom = {
    ...pickerRule, name: 'Custom pattern', rule_id: 'custom:0123456789abcdef',
    effective: { ...pickerRule.effective, name: 'Custom pattern', params: { kind: 'pattern', pattern: 'spam' } },
  };
  const ids = Array.from({ length: 25 }, (_, i) => String(9007199254740993n + BigInt(i)));
  for (const rule of [pickerRule, custom]) {
    for (const saved of [[], [ids[0]], ids, [ids[0], ids[0], ids[1]]]) {
      const calls = [];
      const h = harness(async (url, options) => {
        calls.push({ url, options });
        if (url.endsWith('/server-names')) return response(pickerNames);
        if (url.endsWith('/members/names')) return response({ [ids[0]]: 'Stored name', [ids[1]]: ids[1] });
        return response({});
      });
      h.app.state.config = { enrollment_id: 'page-membership' };
      const modal = await h.app.editRule({ ...rule, effective: { ...rule.effective, whitelist_users: saved } });
      await settle();
      const names = calls.filter(({ url }) => url.endsWith('/server-names'));
      assert.equal(names.length, 1, rule.rule_id);
      const members = calls.filter(({ url }) => /\/members\//.test(url));
      const uniqueIds = [...new Set(saved)];
      assert.equal(members.length, uniqueIds.length ? 1 : 0, rule.rule_id);
      if (saved.length) {
        const { url, options } = members[0];
        assert.equal(url, `/api/guilds/${h.app.state.guildId}/members/names`);
        assert.equal(options.method, 'POST');
        assert.equal(options.headers['x-jmodguard-enrollment'], 'page-membership');
        assert.deepEqual(JSON.parse(options.body), { user_ids: uniqueIds });
      }
      if (uniqueIds.length === saved.length) {
        const chips = [...modal.querySelectorAll('ul.picker-chips[aria-label="Skip users"] .picker-chip-text')].map(textOf);
        assert.deepEqual(chips, saved.map(id => id === ids[0] ? 'Stored name' : id === ids[1] ? id : `User ${id}`));
      }
      assert.equal(h.app.isDirty(), false);
    }
  }
});

test('ID text typed before server names arrive is still saved or refused once names replace the boxes', async () => {
  let release;
  let saved;
  const h = harness(async (url, options) => {
    if (url.endsWith('/server-names')) return new Promise(resolve => { release = () => resolve(response(pickerNames)); });
    if (options.method === 'PUT') saved = JSON.parse(options.body).data;
    return response({ settings: {}, rules: [], commands: [], log_channels: [], badwords: [] });
  });
  h.app.state.config = { enrollment_id: 'page-membership', rules: [] };
  for (const [rule, honeypot] of [
    [pickerRule, false],
    [{ name: 'Live pattern', rule_id: 'custom:0123456789abcdef', effective: { name: 'Live pattern', enabled: true, dry_run: false, params: { kind: 'honeypot_role' }, actions: [{ at: 1, action: 'kick' }] } }, true],
  ]) {
    saved = undefined;
    const modal = await h.app.editRule(rule);
    await settle();
    const save = () => findNode(modal, n => n.localName === 'button' && n.textContent === 'Save');
    const typeInto = async (control, value) => { control.value = value; await fire(control, 'input'); };
    const labels = honeypot ? ['Honeypot role'] : ['Skip roles', 'Skip channels', 'Only check these channels'];
    const typed = { 'Honeypot role': '111', 'Skip roles': '111', 'Skip channels': '222', 'Only check these channels': '333' };
    for (const label of labels) await typeInto(pickerLabelled(modal, label), typed[label]);
    release(); await settle();
    // The select replaced the text box: the pending text moved to the ID box beside it.
    const roleBox = pickerByName(modal, 'Add a role by ID');
    assert.equal(roleBox.value, typed[labels[0]], `${labels[0]} keeps its pending text when names arrive`);
    assert.ok(roleBox.isConnected);
    await typeInto(roleBox, 'oops');
    await fire(save(), 'click');
    assert.equal(saved, undefined, 'an invalid leftover ID still blocks the save');
    await typeInto(roleBox, typed[labels[0]]);
    await fire(save(), 'click');
    if (honeypot) assert.equal(saved.params.role_id, '111');
    else {
      assert.deepEqual(saved.whitelist_roles, ['111']);
      assert.deepEqual(saved.whitelist_channels, ['222']);
      assert.deepEqual(saved.include_channels, ['333']);
    }
  }
});

test('member search results only select for the query they answer', async () => {
  const pending = new Map();
  let saved;
  const members = { alice: { user_id: '9007199254740998', display_name: 'Alice' }, bob: { user_id: '9007199254740999', display_name: 'Bob' } };
  const h = harness(async (url, options) => {
    if (url.endsWith('/server-names')) return response(pickerNames);
    const query = new URL(url, 'https://ui.example.test').searchParams.get('q');
    if (query) return new Promise(resolve => { pending.set(query, () => resolve(response({ members: [members[query.toLowerCase()]] }))); });
    if (options.method === 'PUT') saved = JSON.parse(options.body).data;
    return response({ settings: {}, rules: [], commands: [], log_channels: [], badwords: [] });
  });
  h.app.state.config = { enrollment_id: 'page-membership', rules: [] };
  const modal = await h.app.editRule(pickerRule);
  await settle();
  const search = pickerLabelled(modal, 'Skip users');
  const chips = () => [...modal.querySelectorAll('ul.picker-chips[aria-label="Skip users"] .picker-chip-text')].map(textOf);
  const results = () => modal.querySelector('ul.picker-results');
  const typeQuery = async (value) => { search.value = value; await fire(search, 'input'); await settleMemberSearch(h); };
  await typeQuery('Alice'); pending.get('Alice')(); await settle();
  assert.match(textOf(results()), /Alice/);
  await typeQuery('Bob');
  assert.ok(!results(), 'old rows are not selectable while the new query is pending');
  await fire(search, 'keydown', { key: 'Enter' });
  assert.deepEqual(chips(), [], 'Enter never adds the previous query\'s only result');
  assert.equal(search.value, 'Bob');
  // A response for text that was since discarded must not bring its rows back.
  await typeQuery('Alice');
  pending.get('Alice')(); await settle();
  assert.match(textOf(results()), /Alice/);
  await fire(findNode(results(), n => n.localName === 'button' && textOf(n).startsWith('Alice')), 'click');
  assert.deepEqual(chips(), ['Alice']);
  pending.get('Bob')(); await settle();
  assert.ok(!results(), 'a late response for a discarded query shows nothing');
  await typeQuery('Bob'); pending.get('Bob')(); await settle();
  await fire(search, 'keydown', { key: 'Enter' });
  assert.deepEqual(chips(), ['Alice', 'Bob']);
  await fire(findNode(modal, n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  assert.deepEqual(saved.whitelist_users, ['9007199254740998', '9007199254740999']);
});

test('picker chip removal stays locked while the rule saves', async () => {
  let acknowledge;
  const h = harness(async (url, options) => {
    if (url.endsWith('/server-names')) return response(pickerNames);
    if (options.method === 'PUT') return new Promise(resolve => { acknowledge = () => resolve(response({ ok: true })); });
    return response({ settings: {}, rules: [], commands: [], log_channels: [], badwords: [] });
  });
  h.app.state.config = { enrollment_id: 'page-membership', rules: [] };
  const modal = await h.app.editRule({ ...pickerRule, effective: { ...pickerRule.effective, whitelist_roles: ['9007199254740993'] } });
  await settle();
  const remove = () => findNode(modal, n => n.localName === 'button' && n.getAttribute('aria-label') === 'Remove @Moderators');
  assert.equal(remove().disabled, false);
  await fire(findNode(modal, n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  try {
    assert.equal(h.app.isBusy(), true);
    assert.equal(remove().disabled, true, 'a chip cannot be removed while the old list is saving');
    await fire(remove(), 'click');
    assert.ok(remove(), 'the chip stays');
  } finally {
    acknowledge(); await settle();
  }
  assert.equal(h.app.isBusy(), false);
});

test('global rules take exception IDs without server name reads', async () => {
  const requests = [];
  let saved;
  const h = harness(async (url, options) => {
    requests.push(url);
    if (options.method === 'PUT') saved = JSON.parse(options.body).data;
    return response({ settings: {}, rules: [], commands: [], log_channels: [], badwords: [] });
  });
  h.app.state.guildId = '0';
  h.app.state.me.is_bot_owner = true;
  const modal = await h.app.editRule({ name: 'Mention spam', rule_id: 'mention_spam', effective: { enabled: true, dry_run: true, params: {}, actions: [{ at: 1, action: 'warn' }] } });
  assert.deepEqual(requests, []);
  assert.match(textOf(modal), /Global rules use IDs/);
  const users = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Skip users').control;
  users.value = '<@9007199254740997>, nope'; await fire(users, 'input'); await fire(users, 'keydown', { key: 'Enter' });
  assert.match(textOf(modal), /Enter IDs as digits, mentions or links/);
  users.value = '<@9007199254740997>'; await fire(users, 'input'); await fire(users, 'keydown', { key: 'Enter' });
  assert.equal(requests.length, 0, 'no member search for global rules');
  assert.equal(h.app.isDirty(), true);
  // Text left in an ID box is saved, or stops the save, never dropped silently.
  const roles = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Skip roles').control;
  const save = findNode(modal, n => n.localName === 'button' && n.textContent === 'Save');
  roles.value = '111, oops'; await fire(roles, 'input');
  await fire(save, 'click');
  assert.equal(saved, undefined, 'an invalid leftover ID blocks the save');
  assert.match(h.toast().textContent, /Fix the ID fields/);
  roles.value = '111, <@&222>'; await fire(roles, 'input');
  await fire(save, 'click');
  assert.deepEqual(saved.whitelist_users, ['9007199254740997']);
  assert.deepEqual(saved.whitelist_roles, ['111', '222']);
});

async function chooseOption(select, label) {
  const option = Array.from(select.options).find(node => node.textContent === label);
  assert.ok(option, label);
  select.value = option.value;
  await fire(select, 'input');
  await fire(select, 'change');
}

test('changing only a rule action in the configuration dialog marks unsaved edits', async () => {
  const h = harness();
  const modal = await h.app.editRule({name: 'Mentions', rule_id: 'mention_spam', effective: {enabled: true, dry_run: true, params: {}, actions: [{at: 1, action: 'warn'}]}});
  assert.equal(h.app.isDirty(), false);
  await chooseOption(modal.querySelector('.escalation-step select'), 'Ban');
  assert.equal(modal.querySelector('.escalation-step select').value, 'ban');
  assert.equal(h.app.isDirty(), true);
});

test('activity-log events from the config payload render template and log-channel cards', async () => {
  const h = harness();
  h.app.state.config = {
    templates: [
      { event: 'voice_join', effective: '**:loud_sound: {user} joined voice**\n\n**Channel:** {channel}\n**Time:** `{time}`' },
      { event: 'member_role_update', effective: '**:label: {user} roles updated**\n\n**Added:** {added}\n**Removed:** {removed}' },
    ],
    log_channels: [
      { event: 'voice_join', effective: '0', guild_override: null, global: null, ignore: { users: [], channels: [] } },
      { event: 'thread_create', effective: '222', guild_override: '222', global: null, ignore: { users: ['42'], channels: [] } },
    ],
  };
  h.app.navigate('templates');
  await settle();
  const reference = h.document.querySelector('.reference-panel');
  assert.match(reference.textContent, /\{added\}/);
  assert.match(reference.textContent, /don't include message text/);
  const cards = [...h.document.querySelectorAll('.template-card')];
  assert.equal(cards.length, 2);
  assert.match(cards[0].textContent, /Voice join/);
  assert.match(cards[0].textContent, /voice_join/);
  assert.match(cards[0].querySelector('.log-embed-description').textContent, /Alice/);
  assert.match(cards[0].querySelector('.log-embed-description').textContent, /#general/);
  assert.match(cards[1].textContent, /Member role update/);
  assert.match(cards[1].querySelector('.log-embed-description').textContent, /@Member/);
  h.app.navigate('logchannels');
  await settle();
  const logs = [...h.document.querySelectorAll('.log-channel-card')];
  assert.equal(logs.length, 2);
  assert.match(logs[0].textContent, /Voice join/);
  assert.equal(logs[0].querySelector('input').value, '');
  assert.match(logs[1].textContent, /Thread create/);
  assert.equal(logs[1].querySelector('input').value, '222');
  assert.match(logs[1].querySelector('textarea').value, /^42$/);
});

// Sidebar server switcher (#589): a listbox with server icons replaces the native select.
const switcherGuilds = [
  { id: '111111111111111111', name: 'Alpha', icon: 'a1b2c3', manage: true, access: 'manage' },
  { id: '222222222222222222', name: 'Bravo', icon: null, manage: true, access: 'manage' },
  { id: '333333333333333333', name: 'Charlie has a very long server name that cannot fit in the sidebar', icon: 'ffee00', manage: true, access: 'manage' },
];
async function switcherHarness(guilds, confirm = () => true, read) {
  const calls = [];
  const h = harness(async (url, options) => {
    calls.push(`${options?.method || 'GET'} ${url}`);
    if (url.endsWith('/api/me')) return response({ user: { id: '123456789012345678' }, guilds });
    if (url.endsWith('/config')) return response({ enrollment_id: 'membership', settings: { prefix: '!' }, rules: [], commands: [], log_channels: [], badwords: [], templates: [] });
    return read?.(url, options) ?? response({});
  }, new Map(), new Map(), confirm);
  await h.app.init(); await settle();
  const trigger = () => h.document.querySelector('#guild-select');
  const list = () => h.document.getElementById(trigger().getAttribute('aria-controls'));
  const options = () => [...h.document.querySelectorAll('#guild-select-list [role=option]')];
  const key = (element, name) => fire(element, 'keydown', { key: name });
  return { h, calls, trigger, list, options, key };
}
const iconUrl = guild => `https://cdn.discordapp.com/icons/${guild.id}/${guild.icon}.png`;

test('server switcher shows each server icon or letter avatar, with the selected icon on the closed control', async () => {
  const { h, calls, trigger, list, options } = await switcherHarness(switcherGuilds);
  // The closed control shows the selected server's CDN icon (hash from /api/me) beside its name.
  const closedIcon = trigger().querySelector('img.server-icon');
  assert.ok(closedIcon, 'selected server icon on the closed control');
  assert.equal(closedIcon.getAttribute('src'), iconUrl(switcherGuilds[0]));
  assert.equal(closedIcon.getAttribute('alt'), '');
  assert.equal(trigger().querySelector('.server-picker-name').textContent, 'Alpha');
  const label = h.document.querySelector('label[for="guild-select"]');
  assert.equal(label.textContent, 'Your server');
  assert.equal(trigger().localName, 'button');
  assert.deepEqual(trigger().getAttribute('aria-labelledby').split(' ').map(id => h.document.getElementById(id).textContent), ['Your server', 'Alpha']);
  assert.equal(trigger().getAttribute('aria-haspopup'), 'listbox');
  assert.equal(trigger().getAttribute('aria-expanded'), 'false');
  assert.equal(list().hidden, true);
  assert.equal(options().length, 0);

  const before = calls.length;
  await fire(trigger(), 'click');
  assert.equal(trigger().getAttribute('aria-expanded'), 'true');
  assert.equal(list().hidden, false);
  assert.equal(list().getAttribute('role'), 'listbox');
  assert.equal(h.document.getElementById(list().getAttribute('aria-labelledby')).textContent, 'Your server');
  assert.equal(h.document.activeElement, list());
  assert.deepEqual(options().map(option => option.querySelector('.server-picker-name').textContent), switcherGuilds.map(guild => guild.name));
  assert.deepEqual(options().map(option => option.getAttribute('aria-selected')), ['true', 'false', 'false']);
  assert.equal(list().getAttribute('aria-activedescendant'), options()[0].id);
  assert.equal(options()[0].querySelector('img.server-icon').getAttribute('src'), iconUrl(switcherGuilds[0]));
  assert.equal(options()[1].querySelector('img'), null, 'a server without an icon hash has no image');
  assert.equal(options()[1].querySelector('.server-icon-letter').textContent, 'B');
  assert.equal(options()[2].querySelector('img.server-icon').getAttribute('src'), iconUrl(switcherGuilds[2]));
  // Long names keep the full name available while the visible text is truncated.
  const longName = options()[2].querySelector('.server-picker-name');
  assert.equal(longName.title, switcherGuilds[2].name);
  assert.equal(longName.textContent, switcherGuilds[2].name);
  assert.deepEqual(calls.slice(before), [], 'opening the switcher makes no API or Discord requests');

  await fire(h.document.body, 'mousedown');
  assert.equal(trigger().getAttribute('aria-expanded'), 'false', 'an outside click closes the list');
  assert.equal(h.app.state.guildId, switcherGuilds[0].id);
});

test('server switcher name truncation keeps open rows inside the list and reuses the compact select sizing', () => {
  const css = fs.readFileSync(new URL('../frontend/style.css', import.meta.url), 'utf8');
  const rule = selector => css.match(new RegExp('^' + selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&') + '\\s*\\{([^}]*)\\}', 'm'))?.[1] ?? '';
  for (const declaration of [/min-width:\s*0/, /overflow:\s*hidden/, /text-overflow:\s*ellipsis/, /white-space:\s*nowrap/])
    assert.match(rule('.server-picker-name'), declaration);
  assert.match(rule('.server-icon'), /width:\s*1\.25rem/);
  assert.match(rule('.server-icon'), /border-radius:\s*50%/);
  assert.match(rule('.server-picker-trigger'), /width:\s*100%/);
  assert.match(rule('.server-picker-trigger'), /min-height:\s*var\(--compact-height\)/);
  assert.match(rule('.server-picker-list > li'), /flex-wrap:\s*nowrap/);
  assert.match(rule('.server-picker-list > li'), /(?:^|;)\s*min-width:\s*0/);
  for (const declaration of [/(?:^|;)\s*width:\s*100%/, /max-width:\s*100%/, /(?:^|;)\s*min-width:\s*0/, /display:\s*flex/])
    assert.match(rule('.server-picker-list [role=option]'), declaration);
  assert.match(rule('.server-icon'), /flex:\s*0 0 auto/);
  // The trigger reuses the shared compact control height token, not a new size scale.
  const source = fs.readFileSync(new URL('../frontend/app.js', import.meta.url), 'utf8');
  assert.match(source, /className: "w-full server-picker-trigger"/);
});

test('server switcher keyboard moves the active option, selects with Enter and closes with Escape', async () => {
  const { h, calls, trigger, list, options, key } = await switcherHarness(switcherGuilds);
  const active = () => list().getAttribute('aria-activedescendant');
  await key(trigger(), 'ArrowDown');
  assert.equal(trigger().getAttribute('aria-expanded'), 'true');
  assert.equal(active(), options()[0].id);
  await key(list(), 'ArrowDown');
  assert.equal(active(), options()[1].id);
  assert.ok(options()[1].classList.contains('menu-focus'));
  await key(list(), 'ArrowDown');
  await key(list(), 'ArrowDown');
  assert.equal(active(), options()[2].id, 'ArrowDown stops at the last option');
  await key(list(), 'ArrowUp');
  assert.equal(active(), options()[1].id);
  await key(list(), 'Home');
  assert.equal(active(), options()[0].id);
  await key(list(), 'End');
  assert.equal(active(), options()[2].id);
  const before = calls.length;
  await key(list(), 'Escape');
  assert.equal(trigger().getAttribute('aria-expanded'), 'false');
  assert.equal(h.document.activeElement, trigger(), 'Escape returns focus to the trigger');
  assert.equal(h.app.state.guildId, switcherGuilds[0].id, 'Escape keeps the selection');
  assert.deepEqual(calls.slice(before), []);

  // Enter on the current server is a no-op.
  await key(trigger(), 'ArrowDown');
  await key(list(), 'Enter');
  assert.equal(trigger().getAttribute('aria-expanded'), 'false');
  assert.equal(h.app.state.guildId, switcherGuilds[0].id);
  assert.deepEqual(calls.slice(before), [], 'selecting the current server does not reload it');

  // Tab closes the list and returns focus to the trigger.
  await fire(trigger(), 'click');
  await key(list(), 'Tab');
  assert.equal(trigger().getAttribute('aria-expanded'), 'false');
  assert.equal(h.document.activeElement, trigger());

  await key(trigger(), 'ArrowUp');
  await key(list(), 'End');
  await key(list(), 'Enter');
  assert.equal(trigger().getAttribute('aria-expanded'), 'false');
  assert.equal(h.document.activeElement, trigger());
  assert.equal(h.app.state.guildId, switcherGuilds[2].id);
  assert.ok(calls.slice(before).includes(`POST /api/guilds/${switcherGuilds[2].id}/config`), 'the new server configuration loads');
  assert.equal(JSON.parse(h.storage.get(h.app.workspaceKey())).guildId, switcherGuilds[2].id);
  assert.equal(trigger().querySelector('img.server-icon').getAttribute('src'), iconUrl(switcherGuilds[2]));
  assert.equal(trigger().querySelector('.server-picker-name').title, switcherGuilds[2].name);

  // Space selects too.
  await fire(trigger(), 'click');
  assert.equal(active(), options()[2].id, 'the list opens on the selected server');
  await key(list(), 'ArrowUp');
  await key(list(), ' ');
  assert.equal(h.app.state.guildId, switcherGuilds[1].id);
  assert.equal(trigger().querySelector('img'), null);
  assert.equal(trigger().querySelector('.server-icon-letter').textContent, 'B');
});

test('server switcher selection runs the guarded switch and keeps drafts when leaving is cancelled', async () => {
  let allow = false;
  const { h, calls, trigger, options } = await switcherHarness(switcherGuilds, () => allow);
  h.app.state.config = { templates: [{event: 'member_join', effective: 'Welcome'}] };
  h.app.navigate('templates');
  await settle();
  const draft = h.document.querySelector('.template-card textarea');
  draft.value = 'Unsaved template';
  await fire(draft, 'input');
  const before = calls.length;
  await fire(trigger(), 'click');
  await fire(options()[1], 'click');
  assert.equal(h.app.state.guildId, switcherGuilds[0].id);
  assert.equal(trigger().querySelector('.server-picker-name').textContent, 'Alpha');
  assert.equal(draft.value, 'Unsaved template');
  assert.equal(h.app.isDirty(), true);
  assert.deepEqual(calls.slice(before), []);

  allow = true;
  await fire(trigger(), 'click');
  await fire(options()[1], 'click');
  assert.equal(h.app.state.guildId, switcherGuilds[1].id);
  assert.equal(h.app.isDirty(), false, 'switching discards the confirmed drafts');
  assert.deepEqual(calls.slice(before), [`POST /api/guilds/${switcherGuilds[1].id}/config`]);
});

test('rule exception name batches keep edits and discard the prior guild response', async () => {
  const saved = '9007199254740997';
  const draft = '9007199254740998';
  const pending = [];
  const { h, trigger, options } = await switcherHarness(switcherGuilds, () => true, (url, request) => {
    if (url.endsWith('/server-names')) return response(pickerNames);
    if (url.endsWith('/members/names')) {
      return new Promise(resolve => pending.push({ url, signal: request.signal, resolve }));
    }
  });
  const rule = { ...pickerRule, effective: { ...pickerRule.effective, whitelist_users: [saved] } };

  await h.app.editRule(rule);
  assert.equal(pending[0].url, `/api/guilds/${switcherGuilds[0].id}/members/names`);
  await fire(trigger(), 'click');
  await fire(options()[1], 'click');
  assert.equal(pending[0].signal.aborted, true);

  const modal = await h.app.editRule(rule);
  assert.equal(pending[1].url, `/api/guilds/${switcherGuilds[1].id}/members/names`);
  const user = pickerLabelled(modal, 'Skip users');
  user.value = draft;
  await fire(user, 'input');
  await fire(user, 'keydown', { key: 'Enter' });
  const chips = () => [...modal.querySelectorAll('ul[aria-label="Skip users"] .picker-chip-text')].map(textOf);
  assert.deepEqual(chips(), [`User ${saved}`, `User ${draft}`]);

  pending[0].resolve(response({ [saved]: 'Prior guild name' }));
  await settle();
  assert.deepEqual(chips(), [`User ${saved}`, `User ${draft}`]);
  pending[1].resolve(response({ [saved]: 'Current guild name' }));
  await settle();
  assert.deepEqual(chips(), ['Current guild name', `User ${draft}`]);
  assert.equal(h.app.isDirty(), true);
  assert.equal(pending.length, 2);
});

test('server switcher with one server or none', async () => {
  const one = await switcherHarness([switcherGuilds[0]]);
  assert.equal(one.trigger().querySelector('img.server-icon').getAttribute('src'), iconUrl(switcherGuilds[0]));
  assert.equal(one.trigger().querySelector('.server-picker-name').textContent, 'Alpha');
  await fire(one.trigger(), 'click');
  assert.equal(one.options().length, 1);
  assert.equal(one.options()[0].getAttribute('aria-selected'), 'true');

  const none = await switcherHarness([]);
  assert.equal(none.trigger(), null);
  assert.equal(none.h.nodes.get('#guild-select-list'), null);
  assert.equal(none.options().length, 0);
});

test('server switcher falls back to the letter avatar when an icon fails to load', async () => {
  const { h, trigger, options } = await switcherHarness(switcherGuilds);
  await fire(trigger().querySelector('img.server-icon'), 'error');
  assert.equal(trigger().querySelector('img'), null);
  assert.equal(trigger().querySelector('.server-icon-letter').textContent, 'A');
  await fire(trigger(), 'click');
  await fire(options()[2].querySelector('img.server-icon'), 'error');
  assert.equal(options()[2].querySelector('img'), null);
  assert.equal(options()[2].querySelector('.server-icon-letter').textContent, 'C');
  assert.equal(h.app.state.guildId, switcherGuilds[0].id);
});


test('failed copy-source load reports the error and leaves copy unavailable', async () => {
  let writes = 0;
  const { app, elements, toast } = harness(async (url, opts) => {
    if (url.endsWith('/copy')) writes++;
    throw new Error('Source unavailable');
  });
  app.state.config = { enrollment_id: 'destination', settings: { prefix: '!', bot_name: '' }, settings_override: {}, global_settings: { prefix: '!' } };
  app.state.tab = 'settings';
  app.tabSettings();
  const source = elements.find(n => n.localName === 'select' && Array.from(n.options).some(option => option.textContent === 'Select a source server'));
  await chooseOption(source, 'Second');
  assert.match(toast().textContent, /Source unavailable/);
  const copy = elements.find(n => n.localName === 'button' && n.textContent === 'Copy');
  assert.equal(copy.disabled, false);
  await fire(copy, 'click', {});
  assert.equal(writes, 0);
  assert.match(toast().textContent, /Select a source server/);
});

function assertAccessible(node) {
  assert.ok(node, 'feedback/recovery control exists');
  for (let ancestor = node; ancestor; ancestor = ancestor.parentElement) {
    assert.notEqual(ancestor.getAttribute('aria-hidden'), 'true');
    assert.notEqual(ancestor.inert, true);
  }
}

// #623: the command editor is a form. These fixtures are the built-in commands as
// src/defaults.rs seeds them, with the saved wire shape of each behavior kind.
const COMMAND_LOG_EVENTS = ['member_join', 'mod_action', 'plan_executed', 'system', 'voice_join'];
const BUILTIN_COMMAND_FIXTURES = [
  ['ban', { kind: 'ban', params: { default_reason: 'Banned by a moderator', delete_days: 0 } }, [['Default reason', 'text', 'Spam'], ['Delete messages', 'select', 'Delete 2 days']], { default_reason: 'Spam', delete_days: 2 }],
  ['softban', { kind: 'softban', params: { default_reason: 'Softbanned by a moderator' } }, [['Default reason', 'text', 'Raid']], { default_reason: 'Raid' }],
  ['unban', { kind: 'unban', params: { default_reason: 'Unbanned' } }, [['Default reason', 'text', 'Appeal']], { default_reason: 'Appeal' }],
  ['kick', { kind: 'kick', params: { default_reason: 'Kicked by a moderator' } }, [['Default reason', 'text', 'Rules']], { default_reason: 'Rules' }],
  ['timeout', { kind: 'timeout', params: { default_minutes: 60 } }, [['Default length', 'text', '30']], { default_minutes: 30 }],
  ['warn', { kind: 'warn', params: { default_reason: 'Warning from moderator' } }, [['Default reason', 'text', 'Be nice']], { default_reason: 'Be nice' }],
  ['warns', { kind: 'warns' }],
  ['warnclear', { kind: 'warn_clear' }],
  ['userinfo', { kind: 'user_info' }],
  ['purge', { kind: 'purge', params: { default_count: 50 } }, [['Default count', 'text', '25']], { default_count: 25 }],
  ['say', { kind: 'say' }],
  ['slowmode', { kind: 'slowmode', params: { default_seconds: 5 } }, [['Default slowmode', 'text', '10']], { default_seconds: 10 }],
  ['banlist', { kind: 'banlist' }],
  ['voice', { kind: 'voice' }],
  ['setname', { kind: 'setname' }],
  ['prefix', { kind: 'set_prefix' }],
  ['template', { kind: 'template', params: { action: 'list' } }, [['Default subcommand', 'select', 'list']], { action: 'list' }],
  ['rule', { kind: 'rule', params: { action: 'list' } }, [['Default subcommand', 'select', 'list']], { action: 'list' }],
  ['logchannel', { kind: 'logchannel', params: { action: 'list' } }, [['Default subcommand', 'select', 'list']], { action: 'list' }],
  ['testregex', { kind: 'testregex' }],
  ['help', { kind: 'help' }],
  ['about', { kind: 'about' }],
  ['stats', { kind: 'stats' }],
];
const commandNames = {
  roles: [
    { id: '987654321098765432', name: '@everyone', color: 0, position: 0, managed: false },
    { id: '9007199254740993', name: 'Moderators', color: 0, position: 3, managed: false },
  ],
  channels: [{ id: '9007199254740995', name: 'mod-chat', kind: 'text', parent_id: null, position: 1 }],
};
const SHIPPED_PERMISSION = (name) => ['setname', 'prefix', 'template', 'rule', 'logchannel', 'testregex', 'stats'].includes(name) ? 'admin' : ['help', 'about'].includes(name) ? 'everyone' : 'mod';
const builtinRecord = (effective, extra = {}) => ({ name: effective.name, scope: 'global', builtin: true, min_permission: SHIPPED_PERMISSION(effective.name), guild_override: null, effective, ...extra });
function commandFixture(name, behavior, extra = {}) {
  return { name, aliases: [], category: 'Moderation', description: `The ${name} command.`, usage: `!${name} <user>`, enabled: true, permission: 'mod',
    roles: [], channels: [], cooldown_secs: 0, behavior: structuredClone(behavior), response: '', log_event: 'mod_action', ...extra };
}
// `ack` answers a command write; `served` is the server's command list in the
// configuration read (crates/api command_config_rows).
function commandEditorHarness({ owner = false, refuse = 0, commands = [], ack = (body, method) => response(method === 'POST' ? { ok: true, name: body.data.name } : { ok: true }), served = () => [], confirm } = {}) {
  const writes = [];
  const reads = [];
  let refusals = refuse;
  const h = harness(async (url, options) => {
    if (url.endsWith('/server-names')) return response(commandNames);
    if (url.includes('/commands')) {
      const body = JSON.parse(options.body);
      writes.push({ url, method: options.method, body });
      if (refusals > 0) { refusals--; throw new Error('command write refused'); }
      if (options.method === 'DELETE') return response({ ok: true });
      return ack(body, options.method);
    }
    if (url.endsWith('/config')) {
      reads.push(writes.length);
      return response({ enrollment_id: 'page-membership', settings: { prefix: '!' }, rules: [], commands: served(), badwords: [], templates: [], event_types: [], log_channels: COMMAND_LOG_EVENTS.map(event => ({ event })) });
    }
    return response({});
  }, new Map(), new Map(), confirm);
  h.app.state.me.is_bot_owner = owner;
  h.app.state.config = { enrollment_id: 'page-membership', commands, settings: { prefix: '!' }, event_types: [], log_channels: COMMAND_LOG_EVENTS.map(event => ({ event })) };
  h.app.state.tab = 'commands';
  return { h, writes, reads };
}
const labelled = (root, label) => findNode(root, n => n.localName === 'label' && textOf(n) === label)?.control;
const commandSave = (modal) => findNode(modal, n => n.localName === 'button' && n.textContent === 'Save');
const commandSummary = (modal) => textOf(modal.querySelector('.rule-summary[role="status"]'));
async function typeValue(control, value) {
  assert.ok(control, `control for ${value}`);
  control.value = value;
  await fire(control, 'input');
}

test('command switches submit only enabled, disable during save, and roll back on the affected row', async () => {
  const builtin = commandFixture('ban', { kind: 'ban', params: { default_reason: 'r', delete_days: 0 } });
  const custom = commandFixture('greet', { kind: 'plan', params: { steps: [] } });
  const commands = [
    builtinRecord(builtin),
    { name: custom.name, scope: 'global', effective: custom, guild_override: custom, global: custom },
  ];
  const writes = [];
  let served = commands;
  const h = harness((url, options) => {
    if (url.endsWith('/config')) return response({ enrollment_id: 'page-membership', commands: served });
    if (url.includes('/commands/')) return new Promise(resolve => writes.push({ url, options, resolve }));
    return response({});
  });
  h.app.state.config = { enrollment_id: 'page-membership', commands };
  h.app.state.tab = 'commands';
  h.app.renderTab();
  const toggle = name => h.nodes.get(`input[role="switch"][aria-label="Enable /${name}"]`);
  const ban = toggle('ban');
  assert.equal(ban.type, 'checkbox');
  assert.equal(ban.tabIndex, 0);
  assert.equal(ban.checked, true);
  await fire(ban, 'change', { target: { checked: false } });
  assert.equal(ban.checked, false);
  assert.equal(ban.disabled, true);
  await fire(ban, 'click');
  assert.equal(writes.length, 1);
  assert.equal(ban.checked, false);
  assert.equal(writes[0].url, `/api/guilds/${h.app.state.guildId}/commands/ban`);
  assert.equal(writes[0].options.method, 'PUT');
  assert.deepEqual(JSON.parse(writes[0].options.body), { scope: 'guild', enabled: false });
  assert.equal(writes[0].options.headers['x-jmodguard-enrollment'], 'page-membership');
  writes[0].resolve({
    ok: false,
    status: 400,
    headers: { get: () => null },
    text: async () => '{"error":"Command save refused"}',
  });
  await settle();
  assert.equal(ban.checked, true);
  assert.equal(ban.disabled, false);
  assert.equal(ban.closest('tr').querySelector('[role="alert"]').textContent, 'Command save refused');
  assert.equal(toggle('greet').closest('tr').querySelector('[role="alert"]'), null);
  assert.equal(h.app.isDirty(), false);

  await fire(toggle('greet'), 'change', { target: { checked: false } });
  assert.deepEqual(JSON.parse(writes[1].options.body), { scope: 'guild', enabled: false });
  served = [commands[0], { ...commands[1], effective: { ...custom, enabled: false } }];
  writes[1].resolve(response({ ok: true }));
  await settle();
  assert.equal(toggle('greet').checked, false);
  assert.equal(toggle('greet').disabled, false);
  h.app.navigate('dashboard');
  assert.match(h.nodes.get('#content').textContent, /Commands enabled1 \/ 2/);
});

test('command state stays read-only without the permission to change its scope', async () => {
  const builtin = commandFixture('ban', { kind: 'ban', params: { default_reason: 'r', delete_days: 0 } });
  const global = commandFixture('greet', { kind: 'plan', params: { steps: [] } }, { enabled: false });
  const commands = [
    builtinRecord(builtin),
    { name: global.name, scope: 'global', effective: global, global, guild_override: null },
  ];
  const writes = [];
  const h = harness((url, options) => {
    if (url.endsWith('/config')) return response({ enrollment_id: 'page-membership', commands });
    writes.push({ url, options });
    return response({ ok: true });
  });
  h.app.state.config = { enrollment_id: 'page-membership', commands };
  h.app.state.tab = 'commands';
  h.app.state.guilds[0].access = 'settings';
  h.app.renderTab();
  assert.equal(h.nodes.get('input[role="switch"]'), null);
  assert.deepEqual([...h.document.querySelectorAll('.commands-table tbody tr')].map(row => row.cells[4].textContent), ['enabled', 'disabled']);
  assert.equal(writes.length, 0);

  h.app.state.guilds[0].access = 'manage';
  h.app.renderTab();
  const toggle = () => h.nodes.get('input[aria-label="Enable /greet"]');
  assert.equal(toggle().disabled, true);
  assert.equal(h.nodes.get('input[aria-label="Enable /ban"]').disabled, false);
  h.app.state.me.is_bot_owner = true;
  h.app.renderTab();
  assert.equal(toggle().disabled, false);
  await fire(toggle(), 'change', { target: { checked: true } });
  assert.deepEqual(JSON.parse(writes[0].options.body), { scope: 'global', enabled: true });
});

test('every built-in command edits its behavior through typed fields and saves the same shape', async () => {
  for (const [name, behavior, edits = [], params] of BUILTIN_COMMAND_FIXTURES) {
    const { h, writes } = commandEditorHarness();
    const effective = commandFixture(name, behavior, { aliases: ['x'], roles: ['9007199254740993'], cooldown_secs: 5, response: 'Done {target}', permission: SHIPPED_PERMISSION(name) });
    let modal = await h.app.editCommand(builtinRecord(effective));
    assert.equal(modal.querySelector('textarea.mono, pre.raw-behavior') === null, true, `${name}: no JSON box`);
    assert.doesNotMatch(textOf(modal), /JSON/, name);
    assert.deepEqual([...modal.querySelectorAll('.editor-section-title')].map(textOf), ['Basics', 'What it does', 'Who can use it and where', 'Logging'], name);
    assert.match(commandSummary(modal), new RegExp(`^!${name} <user>: \\S`), name);
    if (!edits.length) assert.match(textOf(modal), /This built-in has no settings\./, name);
    // An untouched save sends exactly the loaded definition.
    await fire(commandSave(modal), 'click');
    assert.equal(writes.length, 1, name);
    assert.equal(writes[0].method, 'PUT', name);
    assert.equal(writes[0].body.scope, 'guild', `${name}: a built-in override is saved for this server`);
    assert.deepEqual(writes[0].body.data, effective, `${name}: unchanged round trip`);
    if (!edits.length) continue;
    modal = await h.app.editCommand(builtinRecord(effective));
    for (const [label, how, value] of edits) {
      const control = labelled(modal, label);
      assert.ok(control, `${name}: ${label}`);
      if (how === 'select') await chooseOption(control, value);
      else await typeValue(control, value);
    }
    await fire(commandSave(modal), 'click');
    assert.equal(writes.length, 2, name);
    assert.deepEqual(writes[1].body.data.behavior, { kind: behavior.kind, params }, `${name}: edited round trip`);
  }
});

test('every behavior kind and plan step in src/types.rs has form fields for exactly its params', () => {
  const { app } = harness();
  const types = fs.readFileSync(new URL('../src/types.rs', import.meta.url), 'utf8');
  const variants = (name) => {
    const body = types.match(new RegExp(`pub enum ${name} \\{\\n([\\s\\S]*?)\\n\\}`))[1];
    const out = new Map();
    for (const [, variant, fields = ''] of body.matchAll(/^ {4}(\w+)(?: \{([^}]*)\})?,$/gm))
      out.set(variant.replace(/([a-z0-9])([A-Z])/g, '$1_$2').toLowerCase(), [...fields.matchAll(/^\s*(\w+): [\w<>]+,$/gm)].map(m => m[1]).sort());
    return out;
  };
  const behaviors = variants('Behavior');
  assert.ok(behaviors.size >= 24, 'parsed the Behavior enum');
  for (const [kind, fields] of behaviors) {
    if (kind === 'plan') { assert.deepEqual(fields, ['steps']); continue; }
    const spec = app.COMMAND_BEHAVIORS[kind];
    assert.ok(spec, `${kind} has a form entry`);
    assert.deepEqual([...(spec.fields || []).map(f => f.key)].sort(), fields, `${kind} fields`);
  }
  assert.deepEqual(Object.keys(app.COMMAND_BEHAVIORS).sort(), [...behaviors.keys()].filter(k => k !== 'plan').sort());
  const steps = variants('PlanStep');
  assert.deepEqual(Object.keys(app.PLAN_STEP_LABELS).sort(), [...steps.keys()].sort());
  for (const [type, fields] of steps)
    assert.deepEqual(Object.keys(app.planStepFor(type, {})).filter(k => k !== 'type').sort(), fields, `${type} step fields`);
});

test('built-in commands save per-server overrides within their permission floor and reset to default', async () => {
  const { h, writes } = commandEditorHarness({ owner: true });
  const setname = commandFixture('setname', { kind: 'setname' }, { permission: 'admin' });
  let modal = await h.app.editCommand(builtinRecord(setname));
  assert.match(textOf(modal), /BUILT-IN COMMAND/);
  assert.equal(labelled(modal, 'Name').readOnly, true, 'built-in names stay fixed');
  assert.deepEqual([...labelled(modal, 'Permission').options].map(textOf), ['Admins and up', 'Bot owner only'], 'no level below the shipped one');
  assert.deepEqual([...labelled(modal, 'Applies to').options].map(o => o.value), ['guild'], 'even the bot owner saves built-ins per server');
  const noOverride = findNode(modal, n => n.localName === 'button' && /^(Delete|Reset to default)$/.test(n.textContent));
  assert.equal(noOverride !== null && noOverride.hidden, true, 'nothing to reset without an override');
  await chooseOption(labelled(modal, 'Permission'), 'Bot owner only');
  await fire(commandSave(modal), 'click');
  assert.equal(writes.at(-1).body.data.permission, 'owner');
  assert.equal(writes.at(-1).body.scope, 'guild');

  modal = await h.app.editCommand(builtinRecord({ ...setname, permission: 'owner' }, { guild_override: { ...setname, permission: 'owner' } }));
  const reset = findNode(modal, n => n.localName === 'button' && n.textContent === 'Reset to default');
  assert.equal(reset.hidden, false);
  await fire(reset, 'click');
  const removal = writes.find(w => w.method === 'DELETE');
  assert.ok(removal, 'reset sends a delete');
  assert.match(removal.url, /\/commands\/setname$/);
  assert.equal(removal.body.scope, 'guild');
  assert.match(h.toast().textContent, /Reset to default/);

  // The global view cannot change built-ins: they are per server.
  h.app.state.guildId = '0';
  modal = await h.app.editCommand(builtinRecord(setname));
  assert.match(textOf(modal), /Built-ins are changed one server at a time/);
  assert.equal(commandSave(modal).hidden, true);
});

test('command deletion and reset send no request until confirmed', async () => {
  const setname = commandFixture('setname', { kind: 'setname' }, { permission: 'admin' });
  const greet = commandFixture('greet', { kind: 'plan', params: { steps: [{ type: 'reply', template: 'Hello' }] } });
  const cases = [
    [builtinRecord(setname, { guild_override: setname }), 'Reset to default', 'Reset setname to its default?'],
    [{ name: 'greet', scope: 'guild', effective: greet, guild_override: greet }, 'Delete', 'Delete command greet?'],
  ];
  for (const [record, label, prompt] of cases) {
    let allowed = false;
    const prompts = [];
    const { h, writes, reads } = commandEditorHarness({
      commands: [record],
      confirm(message) {
        prompts.push(message);
        return allowed;
      },
    });
    const modal = await h.app.editCommand(record);
    const button = findNode(modal, n => n.localName === 'button' && n.textContent === label);
    assert.ok(button && !button.hidden, label);
    const commandsBefore = structuredClone(h.app.state.config.commands);
    await fire(button, 'click');
    assert.deepEqual(prompts, [prompt]);
    assert.deepEqual(writes, [], `declining ${label} sends no command request`);
    assert.deepEqual(reads, [], `declining ${label} avoids a configuration reload`);
    assert.equal(modal.isConnected, true, `declining ${label} keeps the editor open`);
    assert.deepEqual(h.app.state.config.commands, commandsBefore, `declining ${label} keeps the loaded command`);

    allowed = true;
    await fire(button, 'click');
    assert.deepEqual(prompts, [prompt, prompt]);
    assert.deepEqual(writes, [{
      url: `/api/guilds/${h.app.state.guildId}/commands/${record.name}`,
      method: 'DELETE',
      body: { scope: 'guild' },
    }]);
  }
});

test('a command save shows the server effective aliases of every command, not the saved row', async () => {
  // Aliases resolve across commands (src/defaults.rs): a built-in override's alias
  // beats a custom alias, and a custom name beats a built-in override alias. The
  // second ack is an earlier API's raw saved row, which must not be shown as effective.
  const acks = {
    current: (body, method) => response(method === 'POST' ? { ok: true, name: body.data.name } : { ok: true }),
    'raw row': (body) => response({ ok: true, config_patch: { kind: 'command', name: body.data.name, scope: 'guild', value: body.data } }),
  };
  const ban = (aliases) => commandFixture('ban', { kind: 'ban', params: { default_reason: 'r', delete_days: 0 } }, { aliases });
  const greet = (aliases) => commandFixture('greet', { kind: 'plan', params: { steps: [{ type: 'reply', template: 'hi' }] } }, { category: 'Custom', permission: 'everyone', aliases });
  const banRow = (stored, effective) => builtinRecord(ban(effective), { guild_override: ban(stored) });
  const greetRow = (stored, effective) => ({ name: 'greet', scope: 'guild', builtin: false, min_permission: null, global: null, guild_override: greet(stored), effective: greet(effective) });
  const row = (h, name) => h.app.state.config.commands.find(c => c.name === name);
  // The app parses in its own realm; copy before a strict deep comparison.
  const aliases = (h, name, layer = 'effective') => [...row(h, name)[layer].aliases];
  for (const [label, ack] of Object.entries(acks)) {
    let served = [banRow(['yeet', 'b', 'hammer'], ['yeet', 'b', 'hammer']), greetRow([], [])];
    const { h, writes, reads } = commandEditorHarness({ commands: structuredClone(served), ack, served: () => structuredClone(served) });

    // The custom command saves alias hammer, but the ban override keeps it.
    let modal = await h.app.editCommand(row(h, 'greet'));
    await typeValue(labelled(modal, 'Aliases'), 'hammer');
    served = [banRow(['yeet', 'b', 'hammer'], ['yeet', 'b', 'hammer']), greetRow(['hammer'], [])];
    await fire(commandSave(modal), 'click');
    assert.equal(writes.at(-1).method, 'PUT', label);
    assert.deepEqual(writes.at(-1).body.data.aliases, ['hammer'], label);
    assert.deepEqual(reads, [1], `${label}: the save reloads the configuration`);
    assert.equal(modal.isConnected, false, label);
    assert.deepEqual(aliases(h, 'greet', 'guild_override'), ['hammer'], label);
    assert.deepEqual(aliases(h, 'greet'), [], `${label}: the edited command shows only aliases it answers to`);

    // The override releases hammer: the custom peer now answers to it.
    modal = await h.app.editCommand(row(h, 'ban'));
    await typeValue(labelled(modal, 'Aliases'), 'yeet, b');
    served = [banRow(['yeet', 'b'], ['yeet', 'b']), greetRow(['hammer'], ['hammer'])];
    await fire(commandSave(modal), 'click');
    assert.deepEqual(reads, [1, 2], label);
    assert.deepEqual(aliases(h, 'ban'), ['yeet', 'b'], label);
    assert.deepEqual(aliases(h, 'greet'), ['hammer'], `${label}: a peer gets back a released alias`);

    // A new custom command named like an override alias takes it from the built-in.
    served = [banRow(['yeet', 'b', 'mallet'], ['yeet', 'b', 'mallet']), greetRow(['hammer'], ['hammer'])];
    h.app.state.config.commands = structuredClone(served);
    modal = await h.app.editCommand(null);
    await typeValue(labelled(modal, 'Name'), 'mallet');
    served = [banRow(['yeet', 'b', 'mallet'], ['yeet', 'b']), greetRow(['hammer'], ['hammer']), { ...greetRow([], []), name: 'mallet', effective: { ...greet([]), name: 'mallet' }, guild_override: { ...greet([]), name: 'mallet' } }];
    await fire(commandSave(modal), 'click');
    assert.equal(writes.at(-1).method, 'POST', label);
    assert.deepEqual(reads, [1, 2, 3], label);
    assert.deepEqual(aliases(h, 'ban'), ['yeet', 'b'], `${label}: a peer loses an alias a new command name takes`);
    assert.ok(row(h, 'mallet'), label);
  }
});

test('command edits preserve saved aliases while precedence hides them', async () => {
  const plan = { kind: 'plan', params: { steps: [{ type: 'reply', template: 'hi' }] } };
  const custom = commandFixture('greet', plan, { aliases: [], permission: 'everyone' });
  const ban = commandFixture('ban', { kind: 'ban', params: { default_reason: 'r', delete_days: 0 } }, { aliases: [], permission: 'mod' });
  const warn = commandFixture('warn', { kind: 'warn', params: { default_reason: 'r' } }, { aliases: [], permission: 'mod' });
  const cases = [
    ['custom guild', { name: 'greet', effective: custom, guild_override: { ...custom, aliases: ['hammer'] }, global: { ...custom, aliases: ['global-alias'] } }, ['hammer']],
    ['custom global fallback', { name: 'greet', effective: custom, guild_override: null, global: { ...custom, aliases: ['hammer'] } }, ['hammer']],
    ['builtin vs custom name', builtinRecord(ban, { guild_override: { ...ban, builtin_override: true, aliases: ['hammer'], permission: 'everyone', behavior: { kind: 'say' } } }), ['hammer']],
    ['builtin vs earlier builtin', builtinRecord(warn, { guild_override: { ...warn, builtin_override: true, aliases: ['hammer'] } }), ['hammer']],
    ['explicit empty guild aliases', { name: 'greet', effective: custom, guild_override: custom, global: { ...custom, aliases: ['global-alias'] } }, []],
    ['builtin ignores global seeds', builtinRecord({ ...ban, aliases: ['yeet', 'b'] }, { global: { ...ban, aliases: ['stale-global-alias'] } }), ['yeet', 'b']],
  ];
  for (const [label, record, expected] of cases) {
    const { h, writes } = commandEditorHarness();
    // Both an untouched save and an unrelated edit must retain the saved setting.
    for (const edit of [false, true]) {
      const modal = await h.app.editCommand(record);
      assert.deepEqual(labelled(modal, 'Aliases').value.split(',').map(s => s.trim()).filter(Boolean), expected, label);
      if (edit) await typeValue(labelled(modal, 'Description'), 'Changed description');
      await fire(commandSave(modal), 'click');
      const saved = writes.at(-1).body.data;
      assert.deepEqual(saved.aliases, expected, label);
      assert.equal(saved.description, edit ? 'Changed description' : record.effective.description, label);
      assert.equal(saved.permission, record.effective.permission, `${label}: retain the normalized permission`);
      assert.deepEqual(saved.behavior, record.effective.behavior, `${label}: retain the normalized behavior`);
      assert.deepEqual(record.effective.aliases, label === 'builtin ignores global seeds' ? ['yeet', 'b'] : [], 'editing does not mutate the effective display');
    }
    // Preservation must not prevent an intentional replacement or removal.
    for (const [input, expectedEdit] of [['replacement', ['replacement']], ['', []]]) {
      const modal = await h.app.editCommand(record);
      await typeValue(labelled(modal, 'Aliases'), input);
      await fire(commandSave(modal), 'click');
      assert.deepEqual(writes.at(-1).body.data.aliases, expectedEdit, label);
    }
  }
});

// The saved action runs only when the command gets no arguments (crates/bot
// run_rule, run_template, run_logchannel), and every other subcommand needs an
// argument, so `list` is the only default offered. Other saved values stay.
test('default subcommands offer only list and keep other saved values visible until changed', async () => {
  const needsArgs = { rule: ['toggle', 'dryrun'], template: ['get', 'set', 'reset'], logchannel: ['set', 'unset'] };
  for (const name of ['rule', 'template', 'logchannel']) {
    for (const builtin of [true, false]) {
      for (const saved of ['list', '', ...needsArgs[name]]) {
        const label = `${name} ${builtin ? 'built-in' : 'custom'} saved ${JSON.stringify(saved)}`;
        const effective = commandFixture(builtin ? name : `custom-${name}`, { kind: name, params: { action: saved } }, { permission: 'admin' });
        const record = builtin ? builtinRecord(effective) : { name: effective.name, effective };
        const { h, writes } = commandEditorHarness();
        let modal = await h.app.editCommand(record);
        let choice = labelled(modal, 'Default subcommand');
        const shown = saved === 'list' ? [] : [saved === '' ? 'Not set' : `${saved} (fails without arguments)`];
        assert.deepEqual([...choice.options].map(textOf), [...shown, 'list'], label);
        assert.equal(choice.value, saved, label);
        assert.match(textOf(modal), /Runs when the command is used with no arguments\. Other subcommands must be typed\./, label);
        const stale = saved && saved !== 'list' ? ', which fails without arguments' : '';
        assert.equal(commandSummary(modal).includes(`(default: ${saved || '…'}${stale})`), true, `${label}: ${commandSummary(modal)}`);
        await fire(commandSave(modal), 'click');
        assert.equal(writes.at(-1).body.data.behavior.params.action, saved, `${label}: kept unchanged`);
        modal = await h.app.editCommand(record);
        choice = labelled(modal, 'Default subcommand');
        await chooseOption(choice, 'list');
        assert.equal(commandSummary(modal).includes('(default: list)'), true, `${label}: ${commandSummary(modal)}`);
        await fire(commandSave(modal), 'click');
        assert.equal(writes.at(-1).body.data.behavior.params.action, 'list', label);
      }
    }
  }
});

test('action plan steps show only their own fields and round-trip every step type', async () => {
  const { h, writes } = commandEditorHarness();
  const modal = await h.app.editCommand(null);
  await typeValue(labelled(modal, 'Name'), 'Steps');
  const add = () => fire(findNode(modal, n => n.localName === 'button' && n.textContent === '+ add step'), 'click');
  const step = (i) => modal.querySelectorAll('.command-step')[i];
  const setType = (i, label) => chooseOption(step(i).querySelector('select'), label);
  const message = (i) => step(i).querySelector('.escalation-reason input');
  const plan = [
    ['Reply', async (i) => typeValue(message(i), 'Hi {user}'), { type: 'reply', template: 'Hi {user}' }],
    ['Send DM', async (i) => typeValue(message(i), 'Hello'), { type: 'dm', template: 'Hello' }],
    ['Log', async (i) => { await chooseOption(step(i).querySelectorAll('select')[1], 'Mod action'); await typeValue(message(i), '{actor} ran it'); }, { type: 'log', event: 'mod_action', template: '{actor} ran it' }],
    ['Add role', async (i) => chooseOption(labelled(step(i), `Role for step ${i + 1}`), '@Moderators'), { type: 'add_role', role_id: '9007199254740993' }],
    ['Remove role', async (i) => { const box = findNode(modal, n => n.getAttribute?.('aria-label') === `Add a role by ID for step ${i + 1}`); await typeValue(box, '<@&111>'); await fire(box, 'keydown', { key: 'Enter' }); }, { type: 'remove_role', role_id: '111' }],
    ['Timeout', async (i) => typeValue(labelled(step(i), `Step ${i + 1} minutes`), '15'), { type: 'timeout', minutes: 15 }],
    ['Kick', async () => {}, { type: 'kick' }],
    ['Ban', async (i) => chooseOption(labelled(step(i), `Step ${i + 1} messages`), 'Delete 3 days'), { type: 'ban', delete_days: 3 }],
    ['Delete command message', async () => {}, { type: 'delete_command_message' }],
    ['React', async (i) => chooseOption(labelled(step(i), `Step ${i + 1} emoji`), '🎉'), { type: 'react', emoji: '🎉' }],
    ['React', async (i) => { await chooseOption(labelled(step(i), `Step ${i + 1} emoji`), 'Other…'); await typeValue(labelled(step(i), `Step ${i + 1} other emoji`), '🦊'); }, { type: 'react', emoji: '🦊' }],
    ['Wait', async (i) => typeValue(labelled(step(i), `Step ${i + 1} seconds`), '3'), { type: 'wait', secs: 3 }],
  ];
  for (let i = 0; i < plan.length; i++) {
    if (i > 0) await add();
    await setType(i, plan[i][0]);
    // Only this type's own controls: the type picker plus its fields and the remove button.
    const own = { Reply: 1, 'Send DM': 1, Log: 2, Timeout: 1, Kick: 0, Ban: 1, 'Delete command message': 0, Wait: 1 }[plan[i][0]];
    if (own !== undefined) assert.equal(step(i).querySelectorAll('input, select').length - 1, own, `${plan[i][0]} shows only its own fields`);
    await plan[i][1](i);
  }
  assert.match(commandSummary(modal), /^!steps: replies “Hi \{user\}”, DMs “Hello”, logs Mod action, gives @Moderators, removes role 111, times out the target for 15 min, kicks the target, bans the target \(deleting 3 days of messages\), deletes the command message, reacts 🎉, reacts 🦊 and waits 3s\. Everyone\./);
  await fire(commandSave(modal), 'click');
  assert.equal(writes.length, 1);
  assert.equal(writes[0].method, 'POST');
  assert.equal(writes[0].body.data.name, 'steps');
  assert.deepEqual(writes[0].body.data.behavior, { kind: 'plan', params: { steps: plan.map(([, , expected]) => expected) } });
});

test('saved edge values stay visible, and removing a step or typing a role ID keeps the rest', async () => {
  const { h, writes } = commandEditorHarness();
  const steps = [
    { type: 'ban', delete_days: 9 },
    { type: 'log', event: '', template: 't' },
    { type: 'react', emoji: '' },
    { type: 'wait', secs: 7 },
    { type: 'add_role', role_id: '' },
  ];
  const modal = await h.app.editCommand({ name: 'legacy', scope: 'guild', effective: commandFixture('legacy', { kind: 'plan', params: { steps } }) });
  const step = (i) => modal.querySelectorAll('.command-step')[i];
  const days = labelled(step(0), 'Step 1 messages');
  assert.equal(days.value, '9');
  assert.equal(days.selectedOptions[0].textContent, 'Delete 9 days', 'an old day count is shown, not Keep messages');
  const event = step(1).querySelectorAll('select')[1];
  assert.equal(event.value, '');
  assert.equal(event.selectedOptions[0].textContent, 'Choose an event…');
  assert.ok(labelled(step(2), 'Step 3 other emoji'), 'an empty emoji opens the Other box');
  await fire(commandSave(modal), 'click');
  assert.match(h.toast().textContent, /Step 2: choose a log event\./);
  await chooseOption(event, 'Member join');
  await typeValue(labelled(step(2), 'Step 3 other emoji'), '🦊');
  // Remove the wait step; the steps after it keep their own values and names.
  await fire(findNode(modal, n => n.localName === 'button' && n.getAttribute('aria-label') === 'Remove step 4'), 'click');
  assert.equal(modal.querySelectorAll('.command-step').length, 4);
  // A role ID typed without Enter is added on Save, as a string.
  await typeValue(findNode(modal, n => n.getAttribute?.('aria-label') === 'Add a role by ID for step 4'), '222');
  await fire(commandSave(modal), 'click');
  assert.equal(writes.length, 1);
  assert.deepEqual(writes[0].body.data.behavior.params.steps, [
    { type: 'ban', delete_days: 9 },
    { type: 'log', event: 'member_join', template: 't' },
    { type: 'react', emoji: '🦊' },
    { type: 'add_role', role_id: '222' },
  ]);
});

test('command form errors keep the editor open with accessible messages until fixed', async () => {
  const { h, writes } = commandEditorHarness({ refuse: 1 });
  const modal = await h.app.editCommand({ name: 'timeout', scope: 'global', effective: commandFixture('timeout', { kind: 'timeout', params: { default_minutes: 60 } }) });
  const length = labelled(modal, 'Default length');
  for (const [value, message] of [['', /Default length must be a whole number from 0 to 40320/], ['1.5', /Default length/], ['40321', /Default length/]]) {
    await typeValue(length, value);
    await fire(commandSave(modal), 'click');
    assert.equal(writes.length, 0, value);
    assert.equal(modal.isConnected, true);
    assert.match(h.toast().textContent, message);
    assertAccessible(h.toast());
  }
  await typeValue(labelled(modal, 'Cooldown'), '-1');
  await typeValue(length, '0');
  await fire(commandSave(modal), 'click');
  assert.match(h.toast().textContent, /Cooldown must be a whole number/);
  await typeValue(labelled(modal, 'Cooldown'), '5');
  await fire(commandSave(modal), 'click');
  assert.equal(writes.length, 1);
  assert.match(h.toast().textContent, /command write refused/);
  assert.equal(length.value, '0', 'a refused save keeps the typed value');
  await fire(commandSave(modal), 'click');
  assert.equal(modal.isConnected, false);
  assert.deepEqual(writes.at(-1).body.data.behavior, { kind: 'timeout', params: { default_minutes: 0 } });
  assert.equal(writes.at(-1).body.data.cooldown_secs, 5);

  const plan = commandEditorHarness();
  const editor = await plan.h.app.editCommand(null);
  await typeValue(labelled(editor, 'Name'), 'roles');
  await chooseOption(editor.querySelector('.command-step select'), 'Add role');
  await fire(commandSave(editor), 'click');
  assert.match(plan.h.toast().textContent, /Step 1: choose a role\./);
  await chooseOption(editor.querySelector('.command-step select'), 'Timeout');
  await typeValue(labelled(editor, 'Step 1 minutes'), '0');
  await fire(commandSave(editor), 'click');
  assert.match(plan.h.toast().textContent, /Step 1: timeout must be 1 to 40320 minutes\./);
  await typeValue(labelled(editor, 'Name'), '');
  await fire(commandSave(editor), 'click');
  assert.match(plan.h.toast().textContent, /Name required/);
  assert.equal(plan.writes.length, 0);
});

test('command restrictions use name pickers and the log event is a dropdown of real events', async () => {
  const { h, writes } = commandEditorHarness();
  const modal = await h.app.editCommand({ name: 'kick', scope: 'global', effective: commandFixture('kick', { kind: 'kick', params: { default_reason: 'x' } }, { channels: ['9007199254740995'], log_event: 'custom_event' }) });
  const chips = (label) => [...modal.querySelectorAll(`ul.picker-chips[aria-label="${label}"] .picker-chip-text`)].map(textOf);
  assert.deepEqual(chips('Only in these channels'), ['#mod-chat']);
  await chooseOption(labelled(modal, 'Only these roles'), '@Moderators');
  assert.deepEqual(chips('Only these roles'), ['@Moderators']);
  assert.equal(findNode(modal, n => n.localName === 'input' && /role ids|channel ids/.test(n.getAttribute('placeholder') || '')) === null, true, 'no comma-separated ID boxes');
  const log = labelled(modal, 'Log event');
  assert.equal(log.localName, 'select');
  assert.deepEqual([...log.options].map(textOf), ['None', 'custom_event (not a log event)', 'Member join', 'Mod action', 'Plan executed', 'System', 'Voice join']);
  assert.equal(log.value, 'custom_event', 'an unknown saved event is kept');
  await fire(commandSave(modal), 'click');
  assert.equal(writes[0].body.data.log_event, 'custom_event');
  assert.deepEqual(writes[0].body.data.roles, ['9007199254740993']);
  assert.deepEqual(writes[0].body.data.channels, ['9007199254740995']);
  const again = await h.app.editCommand({ name: 'kick', scope: 'global', effective: commandFixture('kick', { kind: 'kick', params: { default_reason: 'x' } }) });
  await chooseOption(labelled(again, 'Log event'), 'Plan executed');
  await fire(commandSave(again), 'click');
  assert.equal(writes[1].body.data.log_event, 'plan_executed');
  const none = await h.app.editCommand({ name: 'kick', scope: 'global', effective: commandFixture('kick', { kind: 'kick', params: { default_reason: 'x' } }) });
  await chooseOption(labelled(none, 'Log event'), 'None');
  await fire(commandSave(none), 'click');
  assert.equal(writes[2].body.data.log_event, '');
});

test('allowed roles are picked per server, summarized, and kept by other edits', async () => {
  const { h, writes } = commandEditorHarness();
  const kick = commandFixture('kick', { kind: 'kick', params: { default_reason: 'x' } });
  const modal = await h.app.editCommand(builtinRecord(kick));
  const chips = (root) => [...root.querySelectorAll('ul.picker-chips[aria-label="Also allow these roles"] .picker-chip-text')].map(textOf);
  assert.match(textOf(modal), /Members with one of these roles can use it without the permission above\. Never for Bot owner only\./);
  await chooseOption(labelled(modal, 'Also allow these roles'), '@Moderators');
  assert.deepEqual(chips(modal), ['@Moderators']);
  assert.match(commandSummary(modal), /Mods and up or 1 allowed role\./);
  await chooseOption(labelled(modal, 'Permission'), 'Bot owner only');
  assert.doesNotMatch(commandSummary(modal), /allowed role/);
  await chooseOption(labelled(modal, 'Permission'), 'Mods and up');
  await fire(commandSave(modal), 'click');
  assert.deepEqual(writes[0].body.data.grant_roles, ['9007199254740993']);

  // Saved grants stay as exact strings when another field changes.
  const saved = { ...kick, grant_roles: ['9007199254740993'] };
  const again = await h.app.editCommand(builtinRecord(saved, { guild_override: saved }));
  assert.deepEqual(chips(again), ['@Moderators']);
  await typeValue(labelled(again, 'Cooldown'), '3');
  await fire(commandSave(again), 'click');
  assert.deepEqual(writes[1].body.data.grant_roles, ['9007199254740993']);
  assert.equal(writes[1].body.data.cooldown_secs, 3);

  // The global scope takes no grants, so its editor has no picker.
  h.app.state.guildId = '0';
  const global = await h.app.editCommand({ name: 'greet', scope: 'global', effective: commandFixture('greet', { kind: 'plan', params: { steps: [] } }) });
  assert.equal(labelled(global, 'Also allow these roles'), undefined);
  assert.equal(labelled(global, 'Only these roles') !== undefined, true);
});

test('allowed roles follow the Applies to scope chosen on a server page', async () => {
  const { h, writes } = commandEditorHarness({ owner: true });
  const greet = commandFixture('greet', { kind: 'plan', params: { steps: [{ type: 'reply', template: 'hi' }] } }, { grant_roles: ['9007199254740993'] });
  const record = { name: 'greet', scope: 'guild', effective: greet, guild_override: greet, global: null };
  const chips = (root) => [...root.querySelectorAll('ul.picker-chips[aria-label="Also allow these roles"] .picker-chip-text')].map(textOf);

  // Switching to Global hides the picker; switching back keeps the draft's roles.
  let modal = await h.app.editCommand(record);
  assert.deepEqual(chips(modal), ['@Moderators']);
  await chooseOption(labelled(modal, 'Applies to'), 'Global (all servers)');
  assert.equal(labelled(modal, 'Also allow these roles'), undefined);
  assert.doesNotMatch(commandSummary(modal), /allowed role/);
  await chooseOption(labelled(modal, 'Applies to'), 'This server only');
  assert.deepEqual(chips(modal), ['@Moderators']);
  assert.match(commandSummary(modal), /Mods and up or 1 allowed role/);
  await fire(commandSave(modal), 'click');
  assert.equal(writes[0].body.scope, 'guild');
  assert.deepEqual(writes[0].body.data.grant_roles, ['9007199254740993']);

  // A global save sends no roles.
  modal = await h.app.editCommand(record);
  await chooseOption(labelled(modal, 'Applies to'), 'Global (all servers)');
  await fire(commandSave(modal), 'click');
  assert.equal(writes[1].body.scope, 'global');
  assert.equal('grant_roles' in writes[1].body.data, false);
});

test('the command summary reads the form live in plain words', async () => {
  const { h } = commandEditorHarness();
  const modal = await h.app.editCommand({ name: 'ban', scope: 'global', effective: commandFixture('ban', { kind: 'ban', params: { default_reason: 'r', delete_days: 1 } }, { usage: '!ban @user reason', response: 'Banned {target}', cooldown_secs: 5 }) });
  assert.equal(commandSummary(modal), '!ban @user reason: bans the target, deletes 1 day of messages and replies “Banned {target}”. Mods and up, 5s cooldown. Logs Mod action.');
  await chooseOption(labelled(modal, 'Permission'), 'Everyone');
  await typeValue(labelled(modal, 'Cooldown'), '0');
  await chooseOption(labelled(modal, 'Delete messages'), 'Keep messages');
  await chooseOption(labelled(modal, 'Log event'), 'None');
  await fire(modal.querySelector('.rule-toggles input[type="checkbox"]'), 'change', { target: { checked: false } });
  assert.equal(commandSummary(modal), '!ban @user reason: bans the target and replies “Banned {target}”. Everyone. Off: the bot replies that it is disabled.');
});

test('only the bot owner sees a read-only raw behavior view', async () => {
  const effective = commandFixture('purge', { kind: 'purge', params: { default_count: 50 } });
  const member = commandEditorHarness();
  assert.doesNotMatch(textOf(await member.h.app.editCommand({ name: 'purge', scope: 'global', effective })), /Advanced \(raw\)/);
  const owner = commandEditorHarness({ owner: true });
  const modal = await owner.h.app.editCommand({ name: 'purge', scope: 'global', effective });
  const raw = findNode(modal, n => n.localName === 'details' && textOf(n.querySelector('summary')) === 'Advanced (raw)');
  assert.ok(raw);
  assert.equal(raw.open, false, 'collapsed by default');
  assert.equal(raw.querySelector('input, textarea, select') === null, true, 'read-only');
  assert.deepEqual(JSON.parse(textOf(raw.querySelector('pre'))), effective.behavior);
  // It shows the form's current behavior, so it follows unsaved edits and says so.
  assert.equal(raw.querySelector('pre').getAttribute('aria-label'), 'Behavior as edited in this form (read-only)');
  await typeValue(labelled(modal, 'Default count'), '20');
  assert.deepEqual(JSON.parse(textOf(raw.querySelector('pre'))), { kind: 'purge', params: { default_count: 20 } });
});

test('acknowledged command deletion exposes Retry when the config refresh fails', async () => {
  const calls = [];
  const h = harness(async (url, options) => {
    if (url.endsWith('/server-names')) return response({roles: [], channels: []});
    calls.push({url, method: options.method});
    if (options.method === 'DELETE') return response({ok: true});
    throw new Error('refresh unavailable');
  });
  h.app.state.config = { commands: [] };
  h.app.state.tab = 'commands';
  const modal = await h.app.editCommand({name: 'hello', scope: 'guild', effective: {name: 'hello', behavior: {kind: 'plan', params: {steps: []}}}});
  await fire(findNode(modal, n => n.localName === 'button' && n.textContent === 'Delete'), 'click');
  assert.deepEqual(calls.map(call => call.method), ['DELETE', 'POST']);
  assert.equal(h.app.state.config, null);
  assert.equal(modal.isConnected, false);
  assertAccessible(findNode(h.nodes.get('#content'), n => n.localName === 'button' && n.textContent === 'Retry'));
});

test('read views retain request deadlines and cancel obsolete reads without rendering errors', async () => {
  for (const tab of ['dashboard', 'events', 'bans', 'actions']) {
    const signals = [];
    const h = harness((_url, options) => new Promise((_resolve, reject) => {
      signals.push(options.signal);
      options.signal.addEventListener('abort', () => reject(Object.assign(new Error('aborted'), {name: 'AbortError'})), {once: true});
    }));
    h.app.state.config = {enrollment_id: 'membership', settings: {}, rules: [], commands: [], badwords: [], log_channels: [], templates: [], event_types: []};
    h.app.navigate(tab);
    await settle();
    const deadlines = [...h.timers.values()].filter(timer => timer.delay === 30000);
    assert.ok(deadlines.length > 0, tab + ' must bound loading');
    for (const deadline of deadlines) await deadline.fn();
    assert.ok(signals.every(signal => signal.aborted), tab + ' aborts timed-out reads');
    assert.match(textOf(h.nodes.get('#content')), tab === 'dashboard' ? /Unavailable/ : /Request timed out/);
    assert.equal([...h.timers.values()].some(timer => timer.delay === 30000), false);
    h.app.navigate(tab);
    await settle();
    const pending = signals.at(-1);
    h.app.navigate('templates');
    await settle();
    assert.equal(pending.aborted, true);
    assert.equal([...h.timers.values()].some(timer => timer.delay === 30000), false);
    assert.doesNotMatch(textOf(h.nodes.get('#content')), /Request timed out|Failed to fetch/);
  }
});

test('field labels exclude control values and command steps have individual identities', async () => {
  const h = harness();
  h.app.state.config = {templates: [{event: 'member_join', effective: 'Welcome {user}'}]};
  h.app.navigate('templates');
  await settle();
  for (const label of h.nodes.get('#content').querySelectorAll('.field > label')) {
    assert.ok(['Message template', 'Save to'].includes(label.textContent));
    assert.ok(label.control);
    assert.equal(label.control.labels[0], label);
  }
  const modal = await h.app.editCommand(null);
  await fire(findNode(modal, n => n.localName === 'button' && n.textContent === '+ add step'), 'click');
  const steps = [...modal.querySelectorAll('.command-step')];
  const inputs = steps.flatMap(step => [...step.querySelectorAll('input, select')]);
  assert.equal(inputs.length, 4);
  assert.equal(new Set(inputs.map(input => input.id)).size, inputs.length);
  // Each step control is named for its own step number, so no two share a name.
  const names = [];
  steps.forEach((step, i) => {
    for (const input of step.querySelectorAll('input, select')) {
      const name = [...input.labels].map(label => label.textContent).join(' ');
      assert.match(name, new RegExp(`[Ss]tep ${i + 1}\\b`));
      names.push(name);
    }
  });
  assert.equal(new Set(names).size, names.length);
});

test('appearance retains the session choice across startup and workspace when storage is blocked', async () => {
  const blocked = {get() { throw new Error('blocked'); }, set() { throw new Error('blocked'); }};
  const h = harness(undefined, blocked);
  const picker = h.document.querySelector('select[aria-label="Appearance"]');
  picker.value = 'dark';
  await fire(picker, 'change');
  assert.equal(h.document.documentElement.dataset.theme, 'dark');
  assert.equal(h.document.documentElement.dataset.mantineColorScheme, 'dark');
  h.app.state.config = {templates: []};
  h.app.navigate('templates');
  await settle();
  assert.equal(picker.isConnected, false);
  assert.equal(h.document.querySelector('select[aria-label="Appearance"]').value, 'dark');
  assert.equal(h.document.documentElement.dataset.theme, 'dark');
  assert.equal(h.document.documentElement.dataset.mantineColorScheme, 'dark');
});

test('custom rule rename updates the card heading after save without reloading', async () => {
  const id = 'custom:0123456789abcdef';
  const calls = [];
  let acknowledge;
  const h = harness(async (url, options) => {
    calls.push({ url, method: options.method, body: JSON.parse(options.body) });
    assert.equal(options.method, 'PUT');
    assert.ok(url.endsWith(`/rules/${id}`));
    return new Promise(resolve => { acknowledge = resolve; });
  });
  const rule = {
    name: 'Original name', enabled: true, dry_run: true,
    params: { kind: 'pattern', pattern: 'scam' },
    actions: [{ at: 1, action: 'delete', duration_minutes: 0, delete_days: 0, reason: '' }],
  };
  h.app.state.config = {
    enrollment_id: 'membership',
    rules: [{ rule_id: id, name: rule.name, effective: rule, guild_override: rule, global: null }],
  };
  h.app.navigate('rules');
  const heading = () => h.document.querySelector('#content .rule-heading h3').textContent;
  assert.equal(heading(), 'Original name');
  await fire(findNode(h.nodes.get('#content'), n => n.localName === 'button' && n.getAttribute('aria-label') === 'Edit'), 'click');
  const modal = h.document.querySelector('.modal-overlay');
  const nameField = [...modal.querySelectorAll('.field')].find(n => n.querySelector('label')?.textContent === 'Name');
  const name = nameField.querySelector('input');
  name.value = 'Renamed rule';
  await fire(name, 'input');
  assert.equal(heading(), 'Original name');
  await fire(findNode(modal, n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  assert.equal(calls[0].body.data.name, 'Renamed rule');
  assert.equal(heading(), 'Original name');
  acknowledge(response({ ok: true, config_patch: { kind: 'rule', id, scope: 'guild', value: calls[0].body.data } }));
  await settle();
  assert.equal(h.document.querySelector('.modal-overlay'), null);
  assert.equal(heading(), 'Renamed rule');
  assert.equal(calls.length, 1, 'the acknowledged patch must not need a configuration reload');
  await fire(findNode(h.nodes.get('#content'), n => n.localName === 'button' && n.getAttribute('aria-label') === 'Edit'), 'click');
  assert.equal(h.document.querySelector('.modal-overlay h3').textContent, 'Edit custom rule: Renamed rule');
});

test('honeypot switch shows the kick action that save submits', async () => {
  const calls = [];
  const h = harness(async (_url, options) => {
    if (options.method === 'PUT') calls.push(JSON.parse(options.body));
    return response({ settings: {}, rules: [], commands: [], log_channels: [], badwords: [] });
  });
  const modal = await h.app.editRule({
    name: 'Live pattern',
    rule_id: 'custom:0123456789abcdef',
    effective: {
      name: 'Live pattern',
      enabled: true,
      dry_run: false,
      params: { kind: 'pattern', pattern: 'scam' },
      actions: [{ at: 1, action: 'delete', duration_minutes: 0, delete_days: 0, reason: '' }],
    },
  });
  const type = findNode(modal, (n) => n.localName === 'select' && [...n.options].some((option) => option.value === 'honeypot_role'));
  type.value = 'honeypot_role';
  await fire(type, 'change');
  const action = findNode(modal, (n) => n.localName === 'select' && [...n.options].some((option) => option.value === 'kick') && ![...n.options].some((option) => option.value === 'honeypot_role'));
  assert.equal(action.value, 'kick');
  const role = findNode(modal, (n) => n.localName === 'label' && textOf(n) === 'Honeypot role').control;
  role.value = '42';
  await fire(role, 'input');
  await fire(role, 'keydown', {key: 'Enter'});
  await fire(findNode(modal, (n) => n.localName === 'button' && n.textContent === 'Save'), 'click');
  assert.equal(calls[0].data.actions[0].action, 'kick');
  assert.equal(calls[0].data.dry_run, false);
  assert.equal(calls[0].data.params.kind, 'honeypot_role');
  assert.equal(calls[0].data.params.role_id, '42');
  assert.equal(action.value, 'kick');
});

test('built-in onboarding trap starts off, warns on unsafe setup, and saves a guild role', async () => {
  const calls = [];
  const id = 'onboarding_bot_trap';
  const roleId = '22';
  const removableId = String((1n << 60n) + 7n);
  const reason = '[Automod] Kicked for suspected bot (onboarding)';
  const record = {
    rule_id: id,
    name: 'Onboarding bot trap',
    description: 'Kick members who select the trap role in Discord Onboarding.',
    effective: {
      enabled: false, dry_run: true, skip_moderators: true, log_automod: true, open_case: true,
      params: { role_id: null, join_window_minutes: 30 },
      actions: [{ at: 1, action: 'kick', reason }],
    },
  };
  const original = record.effective;
  const h = harness(async (url, options) => {
    if (url.endsWith('/server-names')) return response({
      roles: [
        { id: roleId, name: 'Anti-bot', managed: false },
        { id: removableId, name: 'Newcomer', managed: false },
        { id: '24', name: 'Managed', managed: true },
      ],
      channels: [],
      onboarding_trap: { bot_can_kick: false, roles_at_or_above_bot: [roleId], roles_with_grants: [roleId], roles_with_member_grants: [roleId] },
    });
    assert.equal(options.method, 'PUT');
    assert.match(url, new RegExp(`/rules/${id}$`));
    const body = JSON.parse(options.body);
    calls.push(body);
    return response({ config_patch: { kind: 'rule', id, scope: 'guild', value: body.data } });
  });
  h.app.state.config = { enrollment_id: 'membership', rules: [record] };
  h.app.navigate('rules');
  const card = h.nodes.get('#content');
  assert.match(textOf(card), /Onboarding bot trap.*disabled/s);
  const guide = findNode(card, n => n.localName === 'a' && textOf(n) === 'Onboarding bot trap setup guide');
  assert.match(guide.getAttribute('href'), /docs\/ONBOARDING-BOT-TRAP\.md$/);
  const edit = async () => {
    await fire(findNode(card, n => n.localName === 'button' && n.getAttribute('aria-label') === 'Edit'), 'click');
    await settle();
    return h.document.querySelector('.modal-overlay');
  };
  const save = (modal) => fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
  let modal = await edit();
  assert.equal(pickerLabelled(modal, 'Enabled').disabled, true);
  assert.equal(pickerLabelled(modal, 'Join window (minutes)').value, '30');
  assert.equal(pickerLabelled(modal, 'Recent-message cleanup (minutes)').value, '0');
  assert.equal(pickerLabelled(modal, 'Kick reason').value, reason);
  await chooseOption(pickerLabelled(modal, 'Trap role'), '@Anti-bot');
  const enabled = pickerLabelled(modal, 'Enabled');
  assert.equal(enabled.checked, false);
  assert.equal(enabled.disabled, false);
  enabled.checked = true;
  await fire(enabled, 'change');
  assert.match(textOf(modal), /lacks Kick Members/);
  assert.match(textOf(modal), /below jModGuard’s highest role/);
  assert.match(textOf(modal), /grants permissions or channel access/);
  assert.match(textOf(modal), /individual channel permission grant/);
  await typeValue(pickerLabelled(modal, 'Join window (minutes)'), '0');
  await typeValue(pickerLabelled(modal, 'Recent-message cleanup (minutes)'), '25');
  const removeRoles = pickerLabelled(modal, 'Roles to remove before kicking');
  assert.ok(removeRoles);
  assert.deepEqual([...removeRoles.options].map(option => option.value).filter(Boolean), [removableId]);
  await chooseOption(removeRoles, '@Newcomer');
  await save(modal);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].scope, 'guild');
  assert.deepEqual(calls[0].expected, original);
  assert.equal(calls[0].data.enabled, true);
  assert.equal(calls[0].data.dry_run, true);
  assert.equal(calls[0].data.skip_moderators, true);
  assert.deepEqual(calls[0].data.params, { role_id: roleId, join_window_minutes: 0, cleanup_window_minutes: 25, remove_role_ids: [removableId] });
  assert.deepEqual(calls[0].data.actions, [{ at: 1, action: 'kick', reason }]);
  await settle();
  assert.match(textOf(card), /lacks Kick Members/);
  assert.match(textOf(card), /individual channel permission grant/);

  modal = await edit();
  assert.equal(pickerLabelled(modal, 'Recent-message cleanup (minutes)').value, '25');
  await fire(pickerByName(modal, 'Remove @Newcomer'), 'click');
  await typeValue(pickerLabelled(modal, 'Recent-message cleanup (minutes)'), '0');
  await fire(pickerByName(modal, 'Remove @Anti-bot'), 'click');
  assert.equal(pickerLabelled(modal, 'Enabled').disabled, true);
  await save(modal);
  assert.equal(calls[1].data.enabled, false);
  assert.equal(calls[1].data.params.role_id, null);
  assert.equal(calls[1].data.params.cleanup_window_minutes, 0);
  assert.deepEqual(calls[1].data.params.remove_role_ids, []);
  assert.deepEqual(calls[1].expected, calls[0].data);
});

test('delegated settings can edit cleanup while onboarding role removal stays locked', async () => {
  const id = 'onboarding_bot_trap';
  for (const [enabled, dryRun] of [[false, false], [true, true], [true, false]]) {
    const effective = {
      enabled, dry_run: dryRun, skip_moderators: true, log_automod: true, open_case: true,
      params: { role_id: '22', join_window_minutes: 30, remove_role_ids: ['23'] },
      actions: [{ at: 1, action: 'kick', reason: 'Fixture kick' }],
    };
    const writes = [];
    const h = harness(async (url, options) => {
      if (url.endsWith('/server-names')) return response({ roles: [{ id: '22', name: 'Anti-bot' }], channels: [] });
      assert.equal(options.method, 'PUT');
      assert.ok(url.endsWith(`/rules/${id}`));
      const body = JSON.parse(options.body);
      writes.push(body);
      return response({ config_patch: { kind: 'rule', id, scope: 'guild', value: body.data } });
    });
    h.app.state.guilds[0].access = 'settings';
    h.app.state.config = { enrollment_id: 'membership', rules: [{ rule_id: id, name: 'Onboarding bot trap', effective }] };
    h.app.navigate('rules');
    const card = h.nodes.get('#content');
    await fire(findNode(card, n => n.localName === 'button' && n.getAttribute('aria-label') === 'Edit'), 'click');
    await settle();
    const modal = h.document.querySelector('.modal-overlay');
    assert.match(textOf(modal), /Manage Server to change or activate role removal/);
    assert.ok(![...modal.querySelectorAll('label')].some(label => textOf(label) === 'Roles to remove before kicking'));
    assert.equal(pickerLabelled(modal, 'Enabled').disabled, !enabled && !dryRun);
    assert.equal(pickerLabelled(modal, 'Dry-run (log only)').disabled, enabled && dryRun);
    assert.equal(pickerLabelled(modal, 'Join window (minutes)').disabled, enabled && !dryRun);
    await typeValue(pickerLabelled(modal, 'Recent-message cleanup (minutes)'), '12');
    await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
    assert.equal(writes.length, 1);
    assert.deepEqual(writes[0].expected, effective);
    assert.deepEqual(writes[0].data, { ...effective, params: { ...effective.params, cleanup_window_minutes: 12 } });
  }
});

for (const [label, inactive] of [['Enabled', false], ['Dry-run (log only)', true]]) {
  test(`delegated settings can restore a saved live onboarding removal policy after changing ${label}`, async () => {
    const id = 'onboarding_bot_trap';
    const effective = {
      enabled: true, dry_run: false, skip_moderators: true, log_automod: true, open_case: true,
      params: { role_id: '22', join_window_minutes: 30, remove_role_ids: ['23'] },
      actions: [{ at: 1, action: 'kick', reason: 'Fixture kick' }],
    };
    const record = { rule_id: id, name: 'Onboarding bot trap', effective };
    const writes = [];
    const h = harness(async (url, options) => {
      if (url.endsWith('/server-names')) return response({
        roles: [{ id: '22', name: 'Anti-bot' }, { id: '24', name: 'Other trap' }],
        channels: [],
      });
      assert.equal(options.method, 'PUT');
      assert.ok(url.endsWith(`/rules/${id}`));
      const body = JSON.parse(options.body);
      writes.push(body);
      return response({ config_patch: { kind: 'rule', id, scope: 'guild', value: body.data } });
    });
    h.app.state.guilds[0].access = 'settings';
    h.app.state.config = { enrollment_id: 'membership', rules: [record] };
    const modal = await h.app.editRule(record);
    const toggle = () => pickerLabelled(modal, label);
    const joinWindow = () => pickerLabelled(modal, 'Join window (minutes)');
    const trapRole = () => labelled(modal, 'Trap role');
    await typeValue(pickerLabelled(modal, 'Recent-message cleanup (minutes)'), '12');
    assert.equal(joinWindow().disabled, true);
    assert.equal(trapRole(), undefined);
    await fire(toggle(), 'change', { target: { checked: inactive } });
    assert.equal(toggle().checked, inactive);
    assert.equal(toggle().disabled, false, 'the saved live policy can be restored');

    await typeValue(joinWindow(), '45');
    assert.equal(toggle().disabled, true, 'a changed join window requires Manage Server');
    await typeValue(joinWindow(), '30');
    assert.equal(toggle().disabled, false);
    await chooseOption(trapRole(), '@Other trap');
    assert.equal(toggle().disabled, true, 'a changed trap role requires Manage Server');
    await chooseOption(trapRole(), '@Anti-bot');
    assert.equal(toggle().disabled, false);

    await fire(toggle(), 'change', { target: { checked: !inactive } });
    assert.equal(toggle().checked, !inactive);
    assert.equal(joinWindow().disabled, true);
    assert.equal(trapRole(), undefined);
    assert.equal(pickerLabelled(modal, 'Recent-message cleanup (minutes)').value, '12');
    await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
    assert.equal(writes.length, 1);
    assert.deepEqual(writes[0].expected, effective);
    assert.deepEqual(writes[0].data, { ...effective, params: { ...effective.params, cleanup_window_minutes: 12 } });
  });
}

test('custom pattern draft save uses dry_run and custom id', () => {
  const h = harness();
  const draft = h.app.buildCustomRuleSaveBody(
    {
      name: 'x',
      dry_run: false,
      params: { kind: 'pattern', pattern: 'scam' },
      actions: [{ at: 1, action: 'delete', reason: '', duration_minutes: 0, delete_days: 0 }],
    },
    true,
  );
  assert.equal(draft.dry_run, true);
  assert.equal(draft.params.kind, 'pattern');
  const record = h.app.newCustomRuleDraft();
  assert.match(record.rule_id, /^custom:[0-9a-f]{16}$/);
});

test('No links or media preset requires channels and saves ordered actions and reply settings', async () => {
  const writes = [];
  const channels = [
    ['70', 'general', 'text'], ['71', 'news', 'announcement'],
    ['72', 'voice', 'voice'], ['73', 'events', 'stage'],
    ['74', 'topics', 'forum'], ['75', 'gallery', 'media'],
    ['76', 'rooms', 'category'], ['77', 'unknown', 'other'],
  ].map(([id, name, kind]) => ({ id, name, kind }));
  const h = harness(async (url, options) => {
    if (options.method === 'PUT') {
      const { data } = JSON.parse(options.body);
      const id = url.split('/').pop();
      assert.match(id, /^custom:[0-9a-f]{16}$/);
      writes.push(data);
      return response({ ok: true, config_patch: { kind: 'rule', id, scope: 'guild', value: data } });
    }
    return response({
      roles: [],
      channels,
      media_preset_channel_kinds: ['text', 'announcement', 'voice', 'stage'],
    });
  });
  h.app.state.config = { enrollment_id: 'membership', rules: [] };
  h.app.navigate('rules');
  const button = (root, text) => findNode(root, n => n.localName === 'button' && textOf(n) === text);
  await fire(button(h.nodes.get('#content'), 'No links or media'), 'click');
  const modal = h.nodes.get('.modal-overlay');
  const control = (text) => findNode(modal, n => n.localName === 'label' && textOf(n) === text).control;
  const enabled = control('Enabled');
  assert.equal(enabled.checked, false);
  assert.equal(enabled.disabled, true);
  assert.equal(control('Skip moderators').checked, true);
  for (const label of ['Links', 'Attachments and images', 'GIF picker links', 'Stickers']) {
    assert.equal(control(label).checked, true);
  }
  const addId = async (label, id) => {
    const input = control(label);
    input.value = id;
    await fire(input, 'input');
    await fire(input, 'keydown', { key: 'Enter' });
  };
  const channelPicker = control('Only check these channels');
  assert.deepEqual([...channelPicker.options].map(option => option.value), ['', '70', '71', '72', '73']);
  assert.equal(channelPicker.closest('.id-picker').querySelector('input'), null);
  const pickChannel = async (id) => {
    channelPicker.value = id;
    await fire(channelPicker, 'change');
  };
  await pickChannel('70');
  assert.equal(enabled.disabled, false);
  await fire(enabled, 'click');
  assert.equal(enabled.checked, true);
  await fire(modal.querySelector('button[aria-label="Remove #general"]'), 'click');
  assert.equal(enabled.checked, false);
  assert.equal(enabled.disabled, true);
  await pickChannel('71');
  await fire(enabled, 'click');
  await addId('Skip roles', '7');

  await fire(button(modal, 'Add action'), 'click');
  assert.equal(control('Delete reply after (seconds)').value, '10');
  control('Delete reply after (seconds)').value = '0';
  await fire(control('Delete reply after (seconds)'), 'input');
  control('Reply text').value = '{user} Try another channel. <:wave:12>';
  await fire(control('Reply text'), 'input');
  control('Allowed domains').value = 'example.test';
  await fire(control('Allowed domains'), 'input');
  await fire(modal.querySelector('button[aria-label="Move action 3 up"]'), 'click');
  await fire(button(modal, 'Save'), 'click');

  assert.equal(writes.length, 1);
  const [saved] = writes;
  assert.equal(saved.name, 'No links or media');
  assert.equal(saved.params.preset, 'no_links_or_media');
  assert.equal(saved.enabled, true);
  assert.equal(saved.dry_run, true);
  assert.deepEqual(saved.include_channels, ['71']);
  assert.deepEqual(saved.whitelist_roles, ['7']);
  assert.deepEqual(saved.params.allowed_domains, ['example.test']);
  assert.deepEqual(saved.params.channel_reply, {
    template: '{user} Try another channel. <:wave:12>',
    delete_after_seconds: 0,
  });
  assert.deepEqual(saved.actions.map(action => action.action), ['delete', 'channel_reply', 'log']);
});

test('No links or media reports removed channels and uses the saved disabled state', async () => {
  const id = 'custom:01234567';
  const rule = {
    name: 'No links or media', enabled: true, dry_run: false,
    params: { kind: 'channel_content', preset: 'no_links_or_media', links: true },
    actions: [{ at: 1, action: 'delete' }],
    include_channels: ['70'],
  };
  const h = harness(async (_url, options) => {
    if (options.method === 'PUT') {
      const { data } = JSON.parse(options.body);
      assert.equal(data.enabled, true);
      assert.deepEqual(data.include_channels, ['70']);
      return response({
        ok: true,
        config_patch: { kind: 'rule', id, scope: 'guild', value: { ...data, enabled: false, include_channels: [] } },
      });
    }
    return response({ roles: [], channels: [], media_preset_channel_kinds: ['text'] });
  });
  const record = { rule_id: id, name: rule.name, effective: rule, guild_override: rule };
  h.app.state.config = { enrollment_id: 'membership', rules: [record] };
  const modal = await h.app.editRule(record);
  await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
  assert.equal(h.nodes.get('.modal-overlay'), null);
  assert.equal(h.app.state.config.rules[0].effective.enabled, false);
  assert.deepEqual(Array.from(h.app.state.config.rules[0].effective.include_channels), []);
  assert.equal(h.toast().textContent, 'Rule saved. Removed 1 unavailable channel. The rule is now off.');
});

for (const failure of [
  { status: 401, error: 'authorization expired' },
  { status: 400, error: 'authorization expired', code: 'auth_lost' },
  { status: 400, error: 'discord authorization failed' },
]) test(`auth loss stops Members polling and returns to sign-in: ${JSON.stringify(failure)}`, async () => {
  let rejected = false, reads = 0;
  const h = harness(async url => {
    reads++;
    if (rejected) return { ok: false, status: failure.status, headers: { get: () => null }, text: async () => JSON.stringify(failure) };
    return response(url.endsWith('/member-sync') ? { status: 'running', phase: 'members', progress_revision: 1 } : { members: [] });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  h.app.tabMembers();
  await settle();
  assert.ok([...h.timers.values()].some(timer => timer.delay === 10000));
  rejected = true;
  await assert.rejects(h.app.api('/api/me'));
  await settle();
  assert.equal([...h.timers.values()].filter(timer => [1000, 10000].includes(timer.delay)).length, 0);
  assert.equal(h.documentListeners.has('visibilitychange'), false);
  assert.equal(h.nodes.get('#login-view').classList.contains('hidden'), false);
  const afterLoss = reads;
  h.app.handleAuthLoss(Object.assign(new Error(failure.error), failure));
  await settle();
  assert.equal(reads, afterLoss);
});

test('transient Discord errors leave Members polling and sign-in state unchanged', async () => {
  const h = harness(async url => response(url.endsWith('/member-sync') ? { status: 'running', phase: 'members', progress_revision: 1 } : { members: [] }));
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  h.app.tabMembers();
  await settle();
  for (const status of [429, 503]) {
    assert.equal(h.app.handleAuthLoss(Object.assign(new Error('temporary failure'), { status })), false);
  }
  assert.ok([...h.timers.values()].some(timer => timer.delay === 10000));
  assert.ok(h.app.state.me);
});

// Known-bad images: the list search (shown once it has items), then the add form's hash and note.
const knownBadInputs = panel => ['input[data-search]', 'input[data-hash]', 'input[data-note]'].map(selector => panel.querySelector(selector));

test('known-bad images renders hash-only metadata and searches without re-fetching', async () => {
  const requests = [];
  const h = harness(async (url, options) => { requests.push({url, options}); return response({}); });
  h.app.state.config = { enrollment_id: 'fixture-membership', known_bad_images: [
    {hash: 'ab'.repeat(32), added_at: '2026-01-01T00:00:00Z', added_via: 'webui', actor: 'unknown', note: 'confirmed spam'},
    {hash: 'cd'.repeat(32), added_at: '2026-01-02T00:00:00Z', added_via: 'webui', actor: 'unknown', note: 'other'},
  ] };
  const panel = h.app.tabKnownBadImages();
  assert.match(textOf(panel), /confirmed spam/);
  assert.match(textOf(panel), /unknown/);
  const search = knownBadInputs(panel)[0];
  search.value = 'confirmed'; await fire(search, 'input');
  assert.match(textOf(panel), /confirmed spam/);
  assert.doesNotMatch(textOf(panel), /cdcdcdcd/);
  assert.equal(requests.length, 0);
  const add = [...panel.querySelectorAll('button')].find(b => b.textContent === 'Add hash');
  assert.equal(add.disabled, true);
  const digest = knownBadInputs(panel)[1];
  digest.value = 'ab'.repeat(32); await fire(digest, 'input');
  assert.equal(add.disabled, false);
});

test('known-bad image add and remove buttons apply canonical acknowledgement rows without reloading', async () => {
  const requests = [], hash = 'ab'.repeat(32);
  const later = {hash: 'cd'.repeat(32), added_at: '2026-01-02T00:00:00Z', added_via: 'webui', actor: 'unknown', note: 'older listing'};
  let rows = [later], revision = '1'.repeat(32);
  const config = () => ({enrollment_id: 'fixture-membership', known_bad_images: rows, config_revision: revision, log_channels: []});
  const h = harness(async (url, options) => {
    requests.push({url, options});
    if (url.endsWith('/config')) return response(config());
    const previous_revision = revision;
    let patch, changed;
    if (options.method === 'POST') {
      const payload = JSON.parse(options.body);
      assert.equal(payload.hash.toLowerCase(), hash);
      const existing = rows.find(row => row.hash === hash);
      changed = !existing;
      const row = existing || {hash, added_at: '2026-01-01T00:00:00Z', added_via: 'webui', actor: 'unknown', note: payload.note.trim()};
      if (changed) {
        revision = '2'.repeat(32);
        rows = [row, later];
      }
      patch = { operation: 'add', value: row };
    } else {
      revision = '3'.repeat(32);
      rows = [later];
      changed = true;
      patch = { operation: 'delete', value: hash };
    }
    return response({ok: true, changed, config_patch: { ...patch, kind: 'known_bad_images', previous_revision, revision }});
  });
  h.app.state.config = config();
  let panel = h.app.tabKnownBadImages();
  const inputs = knownBadInputs(panel);
  inputs[1].value = hash.toUpperCase(); await fire(inputs[1], 'input');
  inputs[2].value = '  confirmed spam  '; await fire(inputs[2], 'input');
  await fire([...panel.querySelectorAll('button')].find(b => b.textContent === 'Add hash'), 'click');
  await settle();
  assert.deepEqual(Array.from(h.app.state.config.known_bad_images, row => row.hash), [hash, later.hash]);
  assert.equal(h.app.state.config.known_bad_images[0].note, 'confirmed spam');
  assert.equal(requests.length, 1, 'ordinary add sends only the write');
  assert.equal(requests[0].options.headers['x-jmodguard-enrollment'], 'fixture-membership');
  panel = h.app.tabKnownBadImages();
  const duplicate = knownBadInputs(panel);
  duplicate[1].value = hash; await fire(duplicate[1], 'input');
  duplicate[2].value = 'different note'; await fire(duplicate[2], 'input');
  await fire([...panel.querySelectorAll('button')].find(b => b.textContent === 'Add hash'), 'click');
  assert.equal(requests.length, 2, 'duplicate add sends only the write');
  assert.equal(h.app.state.config.known_bad_images[0].note, 'confirmed spam');
  assert.equal(h.app.state.config.known_bad_images.length, 2);
  panel = h.app.tabKnownBadImages();
  await fire([...panel.querySelectorAll('button')].find(b => b.getAttribute('aria-label') === 'Remove'), 'click');
  await settle();
  assert.deepEqual(Array.from(h.app.state.config.known_bad_images, row => row.hash), [later.hash]);
  assert.equal(requests.length, 3, 'ordinary delete sends only the write');
  const removal = requests.find(r => r.options.method === 'DELETE');
  assert.equal(removal.options.headers['x-jmodguard-enrollment'], 'fixture-membership');
  assert(removal.url.endsWith(hash));
});

for (const scenario of ['concurrent write', 'recovered save']) {
  test(`known-bad image add reloads the authoritative list after a ${scenario}`, async () => {
    const requests = [];
    const before = '1'.repeat(32), observed = '2'.repeat(32), current = '3'.repeat(32);
    const hash = 'ab'.repeat(32), newer = 'cd'.repeat(32);
    const row = {hash, added_at: '2026-01-01T00:00:00Z', added_via: 'webui', actor: 'unknown', note: null};
    const h = harness(async (url, options) => {
      requests.push({url, options});
      if (url.endsWith('/config')) {
        return response({enrollment_id: 'fixture-membership', config_revision: current,
          known_bad_images: [{...row, hash: newer, note: 'newer listing'}], log_channels: []});
      }
      if (scenario === 'recovered save' && requests.length === 1) return response({code: 'save_pending'});
      return response({ok: true, changed: true, config_patch: {
        kind: 'known_bad_images', operation: 'add', value: row,
        previous_revision: scenario === 'recovered save' ? before : observed, revision: observed,
      }});
    });
    h.app.state.config = {enrollment_id: 'fixture-membership', config_revision: before, known_bad_images: []};
    const panel = h.app.tabKnownBadImages();
    const digest = knownBadInputs(panel)[1];
    digest.value = hash; await fire(digest, 'input');
    const save = [...panel.querySelectorAll('button')].find(b => b.textContent === 'Add hash');
    await fire(save, 'click');
    if (scenario === 'recovered save') {
      assert.equal(requests.length, 1);
      await fire(save, 'click');
      assert.equal(requests[1].options.headers['x-jmodguard-save-lookup'], '1');
      assert.equal(requests[1].options.headers['x-jmodguard-save'], requests[0].options.headers['x-jmodguard-save']);
    }
    assert.equal(requests.at(-1).url, `/api/guilds/${h.app.state.guildId}/config`);
    assert.deepEqual(Array.from(h.app.state.config.known_bad_images, entry => entry.hash), [newer]);
  });
}

test('known-bad image acknowledgement cannot replace the switched guild list', async () => {
  const requests = [];
  const before = '1'.repeat(32), after = '2'.repeat(32);
  const hash = 'ab'.repeat(32), otherHash = 'cd'.repeat(32);
  const row = {hash, added_at: '2026-01-01T00:00:00Z', added_via: 'webui', actor: 'unknown', note: null};
  let acknowledge;
  const h = harness(async (url) => {
    requests.push(url);
    if (url.endsWith('/config')) {
      return response({enrollment_id: 'other-membership', config_revision: before,
        known_bad_images: [{...row, hash: otherHash}], log_channels: []});
    }
    return new Promise(resolve => { acknowledge = () => resolve(response({ok: true, changed: true, config_patch: {
      kind: 'known_bad_images', operation: 'add', value: row, previous_revision: before, revision: after,
    }})); });
  });
  const [origin, destination] = h.app.state.guilds.map(guild => guild.id);
  h.app.state.config = {enrollment_id: 'fixture-membership', config_revision: before, known_bad_images: []};
  h.app.state.tab = 'known-bad-images';
  const panel = h.app.tabKnownBadImages();
  const digest = knownBadInputs(panel)[1];
  digest.value = hash; await fire(digest, 'input');
  const saving = fire([...panel.querySelectorAll('button')].find(b => b.textContent === 'Add hash'), 'click');
  await settle();
  assert.equal(typeof acknowledge, 'function');
  h.app.state.guildId = destination;
  assert.equal(await h.app.loadConfig(), true);
  acknowledge();
  await saving;
  assert.deepEqual(requests, [`/api/guilds/${origin}/known-bad-images`, `/api/guilds/${destination}/config`]);
  assert.deepEqual(Array.from(h.app.state.config.known_bad_images, entry => entry.hash), [otherHash]);
});

test('known-bad image remove keeps unrelated add drafts', async () => {
  const listed = 'ab'.repeat(32);
  const draftHash = 'cd'.repeat(32);
  let rows = [{ hash: listed, added_at: '2026-01-01T00:00:00Z', added_via: 'webui', actor: 'unknown', note: 'listed' }];
  const config = () => ({ enrollment_id: 'fixture-membership', known_bad_images: rows, log_channels: [] });
  const h = harness(async (url, options) => {
    if (url.endsWith('/config')) return response(config());
    if (options.method === 'DELETE') rows = [];
    return response({ ok: true, changed: true });
  });
  h.app.state.config = config();
  let panel = h.app.tabKnownBadImages();
  await settle();
  const inputs = knownBadInputs(panel);
  inputs[1].value = draftHash; await fire(inputs[1], 'input');
  inputs[2].value = 'draft note'; await fire(inputs[2], 'input');
  assert.equal(h.app.isDirty(), true);
  await fire([...panel.querySelectorAll('button')].find(b => b.getAttribute('aria-label') === 'Remove'), 'click');
  await settle();
  panel = h.app.tabKnownBadImages();
  await settle();
  const after = knownBadInputs(panel);
  assert.equal(after[1].value, draftHash);
  assert.equal(after[2].value, 'draft note');
  assert.equal(h.app.isDirty(), true);
  assert.equal(h.app.state.config.known_bad_images.length, 0);
});

test('known-bad image add clears only its draft fields', async () => {
  const hash = 'ab'.repeat(32);
  let rows = [];
  const config = () => ({ enrollment_id: 'fixture-membership', known_bad_images: rows, log_channels: [] });
  const h = harness(async (url, options) => {
    if (url.endsWith('/config')) return response(config());
    if (options.method === 'POST') {
      const payload = JSON.parse(options.body);
      rows = [{ hash: payload.hash, added_at: '2026-01-01T00:00:00Z', added_via: 'webui', actor: 'unknown', note: payload.note }];
    }
    return response({ ok: true, changed: true });
  });
  h.app.state.config = config();
  let panel = h.app.tabKnownBadImages();
  await settle();
  const inputs = knownBadInputs(panel);
  inputs[1].value = hash; await fire(inputs[1], 'input');
  inputs[2].value = 'saved note'; await fire(inputs[2], 'input');
  await fire([...panel.querySelectorAll('button')].find(b => b.textContent === 'Add hash'), 'click');
  await settle();
  panel = h.app.tabKnownBadImages();
  await settle();
  const cleared = knownBadInputs(panel);
  assert.equal(cleared[1].value, '');
  assert.equal(cleared[2].value, '');
  assert.equal(h.app.isDirty(), false);
});

test('known-bad image delete succeeds after 429 without losing unrelated draft', async () => {
  const listed = 'ab'.repeat(32);
  const draftHash = 'cd'.repeat(32);
  let rows = [{ hash: listed, added_at: '2026-01-01T00:00:00Z', added_via: 'webui', actor: 'unknown', note: 'listed' }];
  let deleteCalls = 0;
  const config = () => ({ enrollment_id: 'fixture-membership', known_bad_images: rows, log_channels: [] });
  const h = harness(async (url, options) => {
    if (url.endsWith('/config')) return response(config());
    if (options.method === 'DELETE') {
      deleteCalls += 1;
      if (deleteCalls === 1) return { ok: false, status: 429, headers: { get: () => null }, text: async () => JSON.stringify({ code: 'discord_rate_limited' }) };
      rows = [];
      return response({ ok: true, changed: true });
    }
    return response({ ok: true });
  });
  h.app.state.config = config();
  let panel = h.app.tabKnownBadImages();
  await settle();
  const inputs = knownBadInputs(panel);
  inputs[1].value = draftHash; await fire(inputs[1], 'input');
  inputs[2].value = 'draft note'; await fire(inputs[2], 'input');
  await fire([...panel.querySelectorAll('button')].find(b => b.getAttribute('aria-label') === 'Remove'), 'click');
  await settle();
  assert.equal(h.app.state.config.known_bad_images.length, 1);
  assert.equal(h.app.isDirty(), true);
  panel = h.app.tabKnownBadImages();
  await fire([...panel.querySelectorAll('button')].find(b => b.getAttribute('aria-label') === 'Remove'), 'click');
  await settle();
  assert.equal(h.app.state.config.known_bad_images.length, 0);
  const after = knownBadInputs(panel);
  assert.equal(after[1].value, draftHash);
  assert.equal(after[2].value, 'draft note');
  assert.equal(h.app.isDirty(), true);
});

test('known-bad drafts do not restore after enrollment replacement', async () => {
  const h = harness(async url => response(url.endsWith('/config') ? { enrollment_id: 'replacement', known_bad_images: [], log_channels: [] } : {}));
  h.app.state.config = { enrollment_id: 'fixture-membership', known_bad_images: [], log_channels: [] };
  h.app.state.tab = 'known-bad-images';
  h.app.renderTab();
  await settle();
  let panel = h.app.tabKnownBadImages();
  await settle();
  const inputs = knownBadInputs(panel);
  inputs[1].value = 'cd'.repeat(32); await fire(inputs[1], 'input');
  inputs[2].value = 'draft note'; await fire(inputs[2], 'input');
  await h.app.handleEvent(async () => {
    h.app.state.config = { ...h.app.state.config, enrollment_id: 'replacement' };
    h.app.renderTab();
  }, {});
  await settle();
  panel = h.app.tabKnownBadImages();
  await settle();
  const after = knownBadInputs(panel);
  assert.equal(after[1].value, '');
  assert.equal(after[2].value, '');
  assert.equal(h.app.isDirty(), false);
});

for (const reload of [false, true]) test(`role retry preserves its captured revision after ${reload ? 'reload' : 'a sibling save remount'}`, async () => {
  const calls = [];
  let revision = '11111111111111111111111111111111', roles = ['1'], roleWrites = 0;
  const config = {enrollment_id:'abcdef0123456789abcdef0123456789', settings:{prefix:'!',bot_name:''}, settings_override:{}, global_settings:{prefix:'/'}, rules:[], commands:[], badwords:[], log_channels:[]};
  const session = new Map();
  const fetchRoles = async (url,opts) => {
    const body=opts.body ? JSON.parse(opts.body):null;
    calls.push({url,opts,body});
    if (url.endsWith('/access-roles?include_case_delete_roles=true') && opts.method === 'POST') {
      return response({ roles: [], case_delete_roles: roles, revision });
    }
    if(url.endsWith('/case-delete-roles') && opts.method==='POST') return response({roles,revision});
    if(url.endsWith('/case-delete-roles') && opts.method==='PUT') {
      if(opts.headers['x-jmodguard-save-lookup']==='1') {
        assert.deepEqual(body, {roles:['2'],revision:'1'.repeat(32)}, 'lookup must hash the complete original operation');
        return response({revision:'2'.repeat(32)});
      }
      assert.equal(body.revision, revision, 'fixture must enforce the current role revision just like production');
      roleWrites++;
      if(roleWrites===1) {roles=['2']; revision='22222222222222222222222222222222'; throw new Error('ack lost');}
      roles=body.roles; revision='44444444444444444444444444444444'; return response({revision});
    }
    if(url.endsWith('/settings')) return response({config_patch:{kind:'settings',scope:'guild',settings:{prefix:'?',bot_name:''},prefix_present:true,prefix:'?'}});
    throw new Error('unexpected '+url);
  };
  const make = () => {
    const page = harness(fetchRoles, new Map(), session);
    page.app.state.config = structuredClone(config); page.app.state.tab = 'settings'; page.app.renderTab();
    return page;
  };
  let h = make();
  h.app.state.config=config; h.app.state.tab='settings'; h.app.renderTab(); await settle();
  const roleInput=()=>h.elements.find(n=>n.localName==='input' && /role id/i.test(n.getAttribute('placeholder')||''));
  const roleSave=()=>h.elements.find(n=>n.localName==='button' && n.textContent==='Save case-removal roles');
  roleInput().value='2'; await fire(roleInput(),'input'); await fire(roleSave(),'click');
  // An independent administrator changed roles after the first save committed.
  roles=['3']; revision='33333333333333333333333333333333';
  if (reload) {
    h = make(); await settle();
    roleInput().value='2'; await fire(roleInput(),'input');
  } else {
    const prefix=h.elements.find(n=>n.localName==='input' && n.value==='!');
    prefix.value='?'; await fire(prefix,'input');
    await fire(h.elements.find(n=>n.localName==='button' && n.textContent==='Save'),'click');
    await settle();
  }
  assert.equal(roleInput().value,'2','unrelated prefix save preserves the unresolved role draft');
  await fire(roleSave(),'click');
  const puts=calls.filter(c=>c.url.endsWith('/case-delete-roles') && c.opts.method==='PUT');
  assert.equal(puts[1].opts.headers['x-jmodguard-save-lookup'],'1','retry must retrieve accepted original identity');
  assert.equal(puts[1].opts.headers['x-jmodguard-save'],puts[0].opts.headers['x-jmodguard-save']);
  assert.equal(roleWrites,1,'retry may not replace newer roles');
  assert.deepEqual(roles,['3']);
  assert.equal(roleInput().value,'3','recovery displays current roles');
  assert.equal(session.size,0);
  roleInput().value='4'; await fire(roleInput(),'input'); await fire(roleSave(),'click');
  const next = calls.filter(c=>c.url.endsWith('/case-delete-roles') && c.opts.method==='PUT')[2];
  assert.equal(next.body.revision,'3'.repeat(32),'next edit uses reconciled revision');
  assert.equal(next.opts.headers['x-jmodguard-save-lookup'],'0');
  assert.notEqual(next.opts.headers['x-jmodguard-save'],puts[0].opts.headers['x-jmodguard-save']);
  assert.equal(roleWrites,2);
});

for (const recovering of [false, true]) test(`role save with a pending initial read ${recovering ? 'recovers its accepted revision' : 'waits before capturing a new revision'}`, async () => {
  const calls = [], session = new Map();
  const originalRevision = '1'.repeat(32), currentRevision = '3'.repeat(32);
  const config = { enrollment_id: 'membership', settings: { prefix: '!', bot_name: '' }, settings_override: {}, global_settings: { prefix: '/' } };
  let resolveInitialRead, writes = 0, receipt;
  const fetchRoles = async (url, opts) => {
    if (url.endsWith('/access-roles?include_case_delete_roles=true') && opts.method === 'POST') {
      return new Promise(resolve => { resolveInitialRead = resolve; });
    }
    assert.ok(url.endsWith('/case-delete-roles'));
    const body = opts.body ? JSON.parse(opts.body) : null;
    calls.push({ opts, body });
    if (opts.method === 'POST') {
      return response({ roles: ['3'], revision: currentRevision });
    }
    if (opts.headers['x-jmodguard-save-lookup'] === '1') {
      assert.deepEqual(body, { roles: ['2'], revision: originalRevision });
      return response(receipt);
    }
    const expectedRevision = recovering && writes > 0 ? currentRevision : originalRevision;
    if (body.revision !== expectedRevision) {
      return { ok: false, status: 400, headers: { get: () => null }, text: async () => JSON.stringify({ error: 'tenant settings changed' }) };
    }
    writes++;
    receipt = { revision: '2'.repeat(32) };
    if (recovering && writes === 1) throw new Error('acknowledgement lost');
    return response(receipt);
  };
  if (recovering) {
    const original = harness(fetchRoles, new Map(), session);
    original.app.state.config = structuredClone(config);
    await assert.rejects(original.app.api(`/api/guilds/${original.app.state.guildId}/case-delete-roles`, 'PUT', {
      roles: ['2'], revision: originalRevision,
    }), /acknowledgement lost/);
  }
  const h = harness(fetchRoles, new Map(), session);
  h.app.state.config = structuredClone(config);
  h.app.state.tab = 'settings'; h.app.renderTab(); await settle();
  const input = () => h.elements.find(n => n.localName === 'input' && /role id/i.test(n.getAttribute('placeholder') || ''));
  const save = () => h.elements.find(n => n.localName === 'button' && n.textContent === 'Save case-removal roles');
  const puts = () => calls.filter(c => c.opts.method === 'PUT');
  input().value = '2'; await fire(input(), 'input'); await fire(save(), 'click');
  if (recovering) {
    assert.deepEqual(puts().map(c => c.opts.headers['x-jmodguard-save-lookup']), ['0', '1']);
    assert.equal(puts()[1].opts.headers['x-jmodguard-save'], puts()[0].opts.headers['x-jmodguard-save']);
    assert.equal(writes, 1, 'recovery before the initial read completes must not mutate again');
    assert.equal(input().value, '3');
  } else {
    assert.equal(puts().length, 0, 'a loading placeholder must not be submitted or retained as a save');
    assert.equal(session.size, 0);
    assert.equal(input().value, '2');
    assert.equal(h.app.isDirty(), true);
    assert.match(h.toast().textContent, /roles.*load/i);
  }
  resolveInitialRead(response({ roles: [], case_delete_roles: ['1'], revision: originalRevision })); await settle();
  if (recovering) {
    assert.equal(input().value, '3', 'the late initial read must not replace reconciled roles');
    input().value = '4'; await fire(input(), 'input');
  }
  await fire(save(), 'click');
  const latest = puts().at(-1);
  assert.equal(latest.opts.headers['x-jmodguard-save-lookup'], '0');
  assert.equal(latest.body.revision, recovering ? currentRevision : originalRevision);
  assert.deepEqual(latest.body.roles, recovering ? ['4'] : ['2']);
  assert.equal(writes, recovering ? 2 : 1);
  assert.equal(session.size, 0);
  assert.equal(h.app.isDirty(), false);
});

test('untouched rule reload recovers reordered nested parameters', async () => {
  const wire = value => Array.isArray(value) ? value.map(wire) : value && typeof value === 'object'
    ? Object.fromEntries(Object.keys(value).sort().map(key=>[key,wire(value[key])])) : value;
  const first = await ruleSaveHarness({scope:'guild', override:true});
  const membership = 'abcdef0123456789abcdef0123456789';
  first.app.state.config.enrollment_id = membership;
  const initial = wire(first.app.state.config.rules[0]);
  first.app.state.config.rules[0] = initial;
  await fire(first.elements.find(n=>n.localName==='button' && n.textContent==='Cancel'),'click');
  await first.app.editRule(initial);
  first.failures.lost = true;
  const params = findNode(first.document.querySelector('.modal-overlay'), n => n.localName === 'label' && textOf(n) === 'Window (seconds)').control;
  params.value = '12'; await fire(params,'input');
  await fire(first.elements.find(n=>n.localName==='button' && n.textContent==='Save'),'click');
  const original = first.calls.find(c=>c.method==='PUT');
  assert.equal(first.session.size,1);
  const current = wire(first.snapshot().rules[0]); // production /config builds serde_json::Value, ordered object maps
  const nextConfig = {enrollment_id:membership,settings:{prefix:'!',bot_name:''},rules:[current],commands:[],badwords:[],templates:[],log_channels:[]};
  const calls = [];
  const next = harness(async (url,opts) => {
    calls.push({url,opts,body:opts.body && JSON.parse(opts.body)});
    if (opts.method === 'PUT') {
      assert.equal(opts.headers['x-jmodguard-save-lookup'],'1','reloaded editor must query, never apply a second mutation');
      return response({ok:true});
    }
    return response(nextConfig);
  },new Map(),first.session);
  next.app.state.me.is_bot_owner = true;
  next.app.state.config = nextConfig;
  next.app.state.tab = 'rules';
  await next.app.editRule(current);
  // No input, change or scope event occurs in this reloaded editor.
  await fire(next.elements.find(n=>n.localName==='button' && n.textContent==='Save'),'click');
  const retry = calls.find(c=>c.opts.method==='PUT');
  assert.deepEqual(wire(original.body), wire(retry.body),'complete captured request has identical values');
  assert.equal(retry.opts.headers['x-jmodguard-save-lookup'],'1','untouched reloaded request must recover the accepted identity');
  assert.equal(retry.opts.headers['x-jmodguard-save'],original.headers['x-jmodguard-save']);
});

test('nested command matching preserves array order and changed values as new saves', async () => {
  const calls = [], session = new Map(), path = '/api/guilds/987654321098765432/commands/test';
  const h = harness(async (_, opts) => { calls.push(opts); throw new Error('lost'); }, new Map(), session);
  h.app.state.config = {enrollment_id:'abcdef0123456789abcdef0123456789'};
  const body = {scope:'guild',data:{name:'test',aliases:[],category:'',description:'',usage:'',enabled:true,permission:'everyone',roles:[],channels:[],cooldown_secs:0,response:'',log_event:'',behavior:{kind:'plan',params:{steps:[{type:'log',event:'join',template:'first'},{type:'reply',template:'second'}]}}}};
  await assert.rejects(h.app.api(path,'PUT',body));
  const reordered = structuredClone(body);
  reordered.data.behavior.params.steps[0] = {template:'first',event:'join',type:'log'};
  await assert.rejects(h.app.api(path,'PUT',reordered));
  reordered.data.behavior.params.steps.reverse();
  await assert.rejects(h.app.api(path,'PUT',reordered));
  reordered.data.behavior.params.steps[0].template = 'changed';
  await assert.rejects(h.app.api(path,'PUT',reordered));
  assert.deepEqual(calls.map(c=>c.headers['x-jmodguard-save-lookup']),['0','1','0','0']);
  assert.equal(calls[0].headers['x-jmodguard-save'],calls[1].headers['x-jmodguard-save']);
  assert.notEqual(calls[1].headers['x-jmodguard-save'],calls[2].headers['x-jmodguard-save']);
  assert.notEqual(calls[2].headers['x-jmodguard-save'],calls[3].headers['x-jmodguard-save']);
});

test('global rule retry after detection edits preserves a newer guild override', async () => {
  const h = await ruleSaveHarness({scope:'global', override:true});
  h.app.state.config.enrollment_id = 'abcdef0123456789abcdef0123456789';
  h.failures.lost = true;
  const params = findNode(h.document.querySelector('.modal-overlay'), n => n.localName === 'label' && textOf(n) === 'Window (seconds)').control;
  params.value = '12'; await fire(params,'input'); await fire(h.save,'click');
  const first = h.calls.find(c=>c.method==='PUT');
  assert.equal(first.body.scope,'global');
  assert.equal(first.body.clear_guild_override,true);
  h.replaceOverride({...h.snapshot().rules[0].global, name:'Newer override'});
  h.failures.lost = false;
  params.value = '12'; await fire(params,'input'); await fire(h.save,'click');
  const retry = h.calls.filter(c=>c.method==='PUT')[1];
  assert.deepEqual(retry.body,first.body,'unchanged detection fields preserve complete payload values');
  assert.equal(retry.headers['x-jmodguard-save-lookup'],'1');
  assert.equal(retry.headers['x-jmodguard-save'],first.headers['x-jmodguard-save']);
  assert.equal(h.snapshot().rules[0].guild_override.name,'Newer override');
});

for (const count of [0, 1, 50]) test(`Cases renders ${count} summaries with one list request`, async () => {
  const ids = Array.from({length: count}, (_, i) => String(i + 1).padStart(32, '0'));
  const calls = [];
  const h = harness(async url => {
    calls.push(url);
    return response({cases: ids, summaries: Object.fromEntries(ids.map(id => [id, {
      action: 'ban', outcome: 'succeeded', subject_id: '9007199254740993', occurred_at_ms: 1,
    }]))});
  });
  const panel = h.app.tabCases();
  await settle();
  assert.equal(calls.length, 1);
  assert.match(calls[0], /\/cases\?/);
  if (count) {
    assert.equal(panel.querySelectorAll('tbody tr').length, count);
    // Without a directory name the subject keeps its exact ID; no moderator was recorded.
    assert.match(textOf(panel), /BanSucceeded9007199254740993Not recorded/);
  } else assert.match(textOf(panel), /No selected cases on this page/);
});

test('Cases retains rows without summaries without fetching details', async () => {
  const calls = [];
  const h = harness(async url => { calls.push(url); return response({cases: ['a'.repeat(32)]}); });
  const panel = h.app.tabCases();
  await settle();
  assert.equal(calls.length, 1);
  assert.match(textOf(panel), /aaaaaaaa/);
  assert.match(textOf(panel), /Summary unavailable/);
});

for (const audit of [false, true]) test(`Members waits for scheduled ${audit ? 'audit recovery' : 'import'} attempt`, async () => {
  const h = harness(async url => response(url.endsWith('/member-sync') ? {
    status: audit ? 'complete' : 'waiting', as_of: 1000,
    next_attempt_at: audit ? null : 301000,
    audit_recovery_status: audit ? 'waiting' : 'complete',
    audit_recovery_next_attempt_at: audit ? 301000 : null,
  } : {members: []}));
  h.app.state.tab = 'members';
  h.app.state.config = {enrollment_id: 'membership'};
  h.app.tabMembers();
  await settle();
  assert.ok([...h.timers.values()].some(timer => timer.delay >= 299000 && timer.delay <= 300000));
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 0);
});

for (const reason of ['permission_denied', 'pagination_stalled']) {
  test(`Members refreshes only scheduled audit recovery after ${reason}`, async () => {
    const now = Date.UTC(2026, 10, 23, 12);
    const retryAt = now + 3600000;
    const stalled = reason === 'pagination_stalled';
    const reconcileAt = now + 7200000;
    const savedImport = {
      status: 'complete', phase: 'complete', run_id: 'import-1', run_kind: stalled ? 'reconcile' : 'initial',
      initial_completed_at: now - 60000, progress_revision: 7, next_attempt_at: null,
    };
    let reads = 0;
    const h = harness(async url => {
      if (!url.endsWith('/member-sync')) return response({ members: [] });
      reads++;
      if (reads === 3) return response({
        ...savedImport, coverage: 'complete', as_of: retryAt + 20000,
        reconciliation_needed: false, gap_auto_clear: false, automatic_reconcile_at: null,
        audit_recovery_status: 'complete', audit_recovery_next_attempt_at: null,
      });
      return response({
        ...savedImport, coverage: 'uncertain', as_of: reads === 1 ? now : retryAt,
        reconciliation_needed: true, reconciliation_reason: 'bot restarted', gap_at: now,
        gap_auto_clear: true, automatic_reconcile_at: stalled ? reconcileAt : null,
        audit_recovery_status: 'needs_attention', audit_recovery_reason: reason,
        audit_recovery_phase: 'ban', audit_recovery_next_attempt_at: retryAt,
        audit_recovery_pending: !stalled && reads === 2,
      });
    });
    h.app.state.tab = 'members';
    h.app.state.config = { enrollment_id: 'membership' };
    const panel = h.app.tabMembers();
    await settle();
    assert.equal(reads, 1);
    assert.match(textOf(panel), /Member list may be out of date/);
    const delays = () => [...h.timers.values()].map(timer => timer.delay);
    if (stalled) {
      assert.ok(delays().includes(reconcileAt - now), 'the scheduled full Reconcile still activates polling');
      assert.ok(!delays().includes(3600000));
      assert.ok(!delays().includes(10000));
      return;
    }
    assert.ok(!delays().includes(10000), 'wait for the saved audit retry');
    await runMemberPoll(h, 3600000);
    assert.equal(reads, 2);
    assert.match(textOf(panel), /Member list may be out of date/);
    await runMemberPoll(h, 20000);
    assert.equal(reads, 3);
    assert.doesNotMatch(textOf(panel), /Member list may be out of date|Audit recovery next attempt:/);
    assert.ok(!delays().includes(10000) && !delays().includes(20000));
  });
}

const logJob = (event = 'member_join', guild_id = '987654321098765432') => ({
  id: `${guild_id}-${event}`, guild_id, enrollment_id: 'membership', state: 'pending',
  action: {kind: 'set_log_channel', event, channel_id: '222'},
});
function logView(h, guildId = h.app.state.guildId) {
  h.app.state.guildId = guildId;
  h.app.state.tab = 'logchannels';
  h.app.state.config = {enrollment_id: 'membership', settings: {}, settings_override: {}, global_settings: {}, log_channels:
    ['member_join', 'member_leave'].map(event => ({event, effective: '111', guild_override: '111'}))};
  h.app.renderTab();
}
function queueLog(h, job) {
  assert.equal(h.app.applyQueuedLogChannel(job), true);
  h.app.scheduleLogChannelReconcile(job);
}
async function runLogPoll(h, delay) {
  const pending = [...h.timers].find(([, timer]) => timer.delay === delay);
  assert.ok(pending, `expected log poll after ${delay}ms; timers=${JSON.stringify([...h.timers.values()].map(t => t.delay))}; guild=${h.app.state.guildId}; tab=${h.app.state.tab}`);
  h.timers.delete(pending[0]);
  h.advanceTime(delay);
  await pending[1].fn();
  await settle();
}
function visibility(h, value) {
  h.document.visibilityState = value;
  h.document.dispatchEvent(new h.window.Event('visibilitychange'));
}

test('log-channel events share one guild check and continue after the first event settles', async () => {
  let reads = 0;
  const first = logJob(), second = logJob('member_leave');
  const h = harness(async url => {
    assert.match(url, /\/actions$/);
    reads++;
    return response([{...first, state: 'succeeded'}, {...second, state: reads === 1 ? 'pending' : 'succeeded'}]);
  });
  logView(h);
  queueLog(h, first);
  queueLog(h, second);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 1000).length, 1);
  await runLogPoll(h, 1000);
  assert.equal(reads, 1);
  assert.equal(h.app.state.config.log_channels[0].pending_action, null);
  await runLogPoll(h, 1500);
  assert.equal(reads, 2);
  assert.equal(h.app.state.config.log_channels[1].pending_action, null);
});

for (const succeededFirst of [false, true]) test(`log-channel mapping failures do not strand successful receipts (succeeded first: ${succeededFirst})`, async () => {
  const failed = logJob(), succeeded = logJob('member_leave');
  let receiptReads = 0, mappingReads = 0;
  const h = harness(async url => {
    if (url.endsWith('/actions')) {
      receiptReads++;
      return response([{...failed, state: 'failed'}, {...succeeded, state: 'succeeded'}]);
    }
    assert.ok(url.endsWith('/logchannels/member_join'));
    mappingReads++;
    return {ok: false, status: 503, headers: {get: () => null}, text: async () => '{}'};
  });
  logView(h);
  for (const job of succeededFirst ? [succeeded, failed] : [failed, succeeded]) queueLog(h, job);
  for (const delay of h.app.actionReconcileDelays) {
    await runLogPoll(h, delay);
    assert.equal(h.app.state.config.log_channels[1].pending_action, null);
    assert.equal(h.app.state.config.log_channels[1].effective, '222');
    assert.equal(h.app.state.config.log_channels[0].pending_action.state, 'failed');
    assert.equal(h.app.state.config.log_channels[0].effective, '222');
  }
  assert.equal(receiptReads, 1, 'known terminal receipts need only mapping retries');
  assert.equal(mappingReads, 10, 'the unresolved mapping gets the full shared window');
  assert.equal(h.timers.size, 1, 'only the exhaustion toast expiry remains');
});

test('log-channel mapping 401 clears auth and stops the shared loop', async () => {
  const first = logJob(), second = logJob('member_leave');
  let reads = 0;
  const h = harness(async url => {
    reads++;
    if (url.endsWith('/actions')) return response([{...first, state: 'failed'}, {...second, state: 'succeeded'}]);
    assert.ok(url.endsWith('/logchannels/member_join'));
    return {ok: false, status: 401, headers: {get: () => null}, text: async () => '{}'};
  });
  logView(h);
  queueLog(h, first);
  queueLog(h, second);
  const secondRow = h.app.state.config.log_channels[1];
  await runLogPoll(h, 1000);
  assert.equal(h.app.state.me, null);
  assert.equal(h.app.state.guildId, null);
  assert.equal(secondRow.pending_action.state, 'pending', 'auth loss stops before the second receipt');
  visibility(h, 'hidden');
  visibility(h, 'visible');
  logView(h);
  await h.app.reconcileQueuedLogChannel(first);
  await h.app.reconcileQueuedLogChannel(second);
  assert.equal(reads, 2, 'auth cleanup removed both pending entries');
  assert.equal(h.timers.size, 0);
});

test('log-channel mapping Retry-After defers the shared timer while another receipt settles', async () => {
  const first = logJob(), second = logJob('member_leave');
  let reads = 0;
  const h = harness(async url => {
    reads++;
    if (url.endsWith('/actions')) return response([{...first, state: 'uncertain'}, {...second, state: 'succeeded'}]);
    assert.ok(url.endsWith('/logchannels/member_join'));
    return {ok: false, status: 429, headers: {get: () => '120'}, text: async () => '{}'};
  });
  logView(h);
  queueLog(h, first);
  queueLog(h, second);
  await runLogPoll(h, 1000);
  assert.equal(h.app.state.config.log_channels[1].pending_action, null);
  assert.equal(h.app.state.config.log_channels[0].pending_action.state, 'uncertain');
  await h.app.reconcileQueuedLogChannel(first);
  assert.equal(reads, 2, 'manual reconciliation cannot bypass shared Retry-After');
  visibility(h, 'hidden');
  h.advanceTime(500);
  visibility(h, 'visible');
  await runLogPoll(h, 119500);
  assert.equal(reads, 3);
});

for (const headers of [['120', '30'], ['30', '120']]) test(`log-channel mapping failures aggregate the latest deadline (${headers})`, async () => {
  const first = logJob(), second = logJob('member_leave');
  let mappingReads = 0;
  const h = harness(async url => {
    if (url.endsWith('/actions')) return response([{...first, state: 'failed'}, {...second, state: 'uncertain'}]);
    const header = headers[mappingReads++];
    if (mappingReads === 2) h.advanceTime(10000);
    return {ok: false, status: 429, headers: {get: () => header}, text: async () => '{}'};
  });
  logView(h);
  queueLog(h, first);
  queueLog(h, second);
  await runLogPoll(h, 1000);
  assert.equal(mappingReads, 2);
  assert.equal(h.timers.size, 1, 'both failures retain one shared timer');
  assert.equal([...h.timers.values()][0].delay, Math.max(Number(headers[0]) * 1000 - 10000, Number(headers[1]) * 1000));
});

for (const change of ['removed', 'replaced']) test(`log-channel loop fences a later entry ${change} during a mapping read`, async () => {
  const first = logJob(), second = logJob('member_leave');
  let finish, reads = 0;
  const h = harness(async url => {
    reads++;
    if (url.endsWith('/actions')) return response([{...first, state: 'failed'}, {...second, state: 'failed'}]);
    assert.ok(url.endsWith('/logchannels/member_join'), 'the stale second entry must not start a mapping read');
    return new Promise(resolve => { finish = resolve; });
  });
  logView(h);
  queueLog(h, first);
  queueLog(h, second);
  const read = runLogPoll(h, 1000);
  await settle();
  const shared = h.app.reconcileQueuedLogChannel(second);
  if (change === 'removed') h.app.applyQueuedLogChannel({...second, state: 'succeeded'});
  else queueLog(h, {...second, id: 'replacement', action: {...second.action, channel_id: '333'}});
  const snapshot = JSON.stringify(h.app.state.config.log_channels[1]);
  finish({ok: false, status: 503, headers: {get: () => null}, text: async () => '{}'});
  await Promise.all([read, shared]);
  assert.equal(JSON.stringify(h.app.state.config.log_channels[1]), snapshot);
  assert.equal(reads, 2, 'the mapping read remains single flight');
  assert.equal(h.app.state.config.log_channels[0].pending_action.state, 'failed');
  assert.equal([...h.timers.values()].filter(timer => timer.delay === (change === 'removed' ? 1500 : 1000)).length, 1);
});

for (const header of ['120', '1800', null, 'invalid', '-1']) test(`log-channel checks respect Retry-After ${header}`, async () => {
  let reads = 0;
  const h = harness(async () => {
    reads++;
    return {ok: false, status: 429, headers: {get: () => header}, text: async () => JSON.stringify({error: 'rate limited'})};
  });
  logView(h);
  queueLog(h, logJob());
  queueLog(h, logJob('member_leave'));
  await runLogPoll(h, 1000);
  assert.equal(reads, 1);
  const delay = Number(header) > 0 ? Number(header) * 1000 : 1500;
  assert.ok([...h.timers.values()].some(timer => timer.delay === delay));
  visibility(h, 'hidden');
  assert.equal([...h.timers.values()].filter(timer => timer.delay === delay).length, 0);
  h.advanceTime(500);
  visibility(h, 'visible');
  assert.equal(reads, 1);
  await runLogPoll(h, delay - 500);
  assert.equal(reads, 2);
});

test('log-channel checks remain paused when queued hidden and resume once visible', async () => {
  let reads = 0;
  const job = logJob();
  const h = harness(async () => { reads++; return response([job]); });
  logView(h);
  visibility(h, 'hidden');
  queueLog(h, job);
  assert.equal(h.timers.size, 0);
  h.advanceTime(10000);
  visibility(h, 'visible');
  visibility(h, 'visible');
  assert.equal(h.timers.size, 1);
  await runLogPoll(h, 0);
  assert.equal(reads, 1);
});

test('log-channel checks are single flight when another event is queued during a read', async () => {
  let resolve;
  const pending = {promise: new Promise(done => { resolve = done; }), resolve: value => resolve(value)};
  let reads = 0;
  const h = harness(async () => { reads++; return pending.promise; });
  logView(h);
  const first = logJob(), second = logJob('member_leave');
  queueLog(h, first);
  const read = h.app.reconcileQueuedLogChannel(first);
  queueLog(h, second);
  const shared = h.app.reconcileQueuedLogChannel(second);
  assert.equal(reads, 1);
  pending.resolve(response([first, second]));
  await Promise.all([read, shared]);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 1000).length, 1);
});

test('log-channel timers stop on navigation and keep guild schedules separate', async () => {
  const calls = [];
  const first = logJob(), second = logJob('member_join', '987654321098765433');
  const h = harness(async url => { calls.push(url); return response([url.includes(first.guild_id) ? first : second]); });
  logView(h);
  h.app.renderTab();
  queueLog(h, first);
  const firstConfig = h.app.state.config;
  h.app.navigate('cases');
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 1000).length, 0);
  logView(h, second.guild_id);
  h.app.renderTab();
  queueLog(h, second);
  await runLogPoll(h, 1000);
  assert.deepEqual(calls.filter(url => url.endsWith('/actions')), [`/api/guilds/${second.guild_id}/actions`]);
  logView(h, first.guild_id);
  h.app.state.config = firstConfig;
  h.app.renderTab();
  await settle();
  await runLogPoll(h, 0);
  assert.equal(calls.filter(url => url.endsWith('/actions')).at(-1), `/api/guilds/${first.guild_id}/actions`);
});

for (const failure of [false, true]) test(`Members backs off ${failure ? 'failed checks' : 'unchanged progress'} and stops on auth_lost mid-backoff`, async () => {
  let reads = 0;
  const h = harness(async url => {
    if (!url.endsWith('/member-sync')) return response({members: []});
    reads++;
    if (failure) throw new Error('offline');
    return response({status: 'running', progress_revision: 1});
  });
  memberView(h);
  await settle();
  await runMemberPoll(h);
  assert.equal(reads, 2);
  await runMemberPoll(h, 20000);
  assert.equal(reads, 3);
  assert.ok([...h.timers.values()].some(timer => timer.delay === 40000));
  h.app.handleAuthLoss({code: 'auth_lost', message: 'authorization expired'});
  visibility(h, 'hidden');
  h.advanceTime(40000);
  visibility(h, 'visible');
  assert.equal(reads, 3);
  assert.equal([...h.timers.values()].filter(timer => timer.delay >= 10000).length, 0);
});

test('Members stops when a backed-off status check returns auth_lost', async () => {
  let reads = 0;
  const h = harness(async url => {
    if (!url.endsWith('/member-sync')) return response({members: []});
    if (++reads < 3) return response({status: 'running'});
    return {ok: false, status: 400, headers: {get: () => null}, text: async () => JSON.stringify({code: 'auth_lost', error: 'expired'})};
  });
  memberView(h);
  await settle();
  await runMemberPoll(h);
  await runMemberPoll(h, 20000);
  visibility(h, 'visible');
  assert.equal(reads, 3);
  assert.equal([...h.timers.values()].filter(timer => timer.delay >= 10000).length, 0);
});

test('Members waits for the earlier of simultaneous import and audit schedules', async () => {
  const h = harness(async url => response(url.endsWith('/member-sync') ? {
    status: 'waiting', as_of: 1000, next_attempt_at: 301000,
    audit_recovery_status: 'waiting', audit_recovery_next_attempt_at: 121000,
  } : {members: []}));
  memberView(h);
  await settle();
  assert.ok([...h.timers.values()].some(timer => timer.delay === 120000));
});

test('Members cancels a backed-off poll on navigation', async () => {
  let reads = 0;
  const h = harness(async url => {
    if (url.endsWith('/member-sync')) { reads++; return response({status: 'running'}); }
    return response({members: [], log_channels: [], settings: {}});
  });
  h.app.state.config = {enrollment_id: 'membership'};
  h.app.navigate('members');
  await settle();
  await runMemberPoll(h);
  h.app.navigate('cases');
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 20000).length, 0);
  visibility(h, 'visible');
  assert.equal(reads, 2);
});

test('log-channel auth_lost cancels shared backoff and visibility cannot restart it', async () => {
  let reads = 0;
  const h = harness(async () => { reads++; throw new Error('offline'); });
  logView(h);
  queueLog(h, logJob());
  queueLog(h, logJob('member_leave'));
  await runLogPoll(h, 1000);
  h.app.handleAuthLoss({code: 'auth_lost', message: 'expired'});
  visibility(h, 'hidden');
  h.advanceTime(1500);
  visibility(h, 'visible');
  assert.equal(reads, 1);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 1500).length, 0);
});

test('new log-channel requests preserve an existing Retry-After deadline', async () => {
  let reads = 0;
  const h = harness(async () => {
    reads++;
    return {ok: false, status: 429, headers: {get: () => '120'}, text: async () => '{}'};
  });
  logView(h);
  queueLog(h, logJob());
  await runLogPoll(h, 1000);
  const terminal = {...logJob('member_leave'), state: 'failed'};
  queueLog(h, terminal);
  await h.app.reconcileQueuedLogChannel(terminal);
  assert.equal(reads, 1);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 120000).length, 1);
});

test('a newly queued log-channel request restarts an exhausted shared watcher', async () => {
  const first = logJob(), second = logJob('member_leave');
  let reads = 0;
  const h = harness(async () => { reads++; return response([first, second]); });
  logView(h);
  queueLog(h, first);
  for (const delay of h.app.actionReconcileDelays) await runLogPoll(h, delay);
  assert.equal(reads, 10);
  queueLog(h, second);
  await runLogPoll(h, 1000);
  assert.equal(reads, 11);
});

test('Members caps backoff and resets it only when progress changes', async () => {
  let revision = 1;
  const h = harness(async url => response(url.endsWith('/member-sync') ?
    {status: 'running', progress_revision: revision} : {members: []}));
  memberView(h);
  await settle();
  for (const delay of [10000, 20000, 40000, 80000, 160000, 300000]) await runMemberPoll(h, delay);
  revision++;
  await runMemberPoll(h, 300000);
  assert.ok([...h.timers.values()].some(timer => timer.delay === 10000));
});

test('Members preserves Retry-After through hidden-to-visible transitions', async () => {
  let reads = 0;
  const h = harness(async url => {
    if (!url.endsWith('/member-sync')) return response({members: []});
    reads++;
    return {ok: false, status: 429, headers: {get: () => '120'}, text: async () => '{}'};
  });
  memberView(h);
  await settle();
  visibility(h, 'hidden');
  h.advanceTime(20000);
  visibility(h, 'visible');
  assert.equal(reads, 1);
  await runMemberPoll(h, 100000);
  assert.equal(reads, 2);
});

test('restarting an exhausted log watcher still respects its last Retry-After', async () => {
  let reads = 0;
  const h = harness(async () => {
    reads++;
    return {ok: false, status: 429, headers: {get: () => '1800'}, text: async () => '{}'};
  });
  logView(h);
  queueLog(h, logJob());
  await runLogPoll(h, 1000);
  for (let attempt = 1; attempt < 10; attempt++) await runLogPoll(h, 1800000);
  const terminal = {...logJob('member_leave'), state: 'failed'};
  queueLog(h, terminal);
  await h.app.reconcileQueuedLogChannel(terminal);
  assert.equal(reads, 10);
  await runLogPoll(h, 1800000);
  assert.equal(reads, 11);
});

for (const timing of ['before', 'in-flight', 'after']) test(`new log admission gets a full window ${timing} exhaustion`, async () => {
  const first = logJob(), second = logJob('member_leave');
  let reads = 0, finish;
  const h = harness(async () => {
    reads++;
    if (timing === 'in-flight' && reads === 10) return new Promise(resolve => { finish = resolve; });
    return response([first, second]);
  });
  logView(h);
  queueLog(h, first);
  for (const delay of h.app.actionReconcileDelays.slice(0, 9)) await runLogPoll(h, delay);
  if (timing === 'before') queueLog(h, second);
  const final = runLogPoll(h, 150000);
  if (timing === 'in-flight') {
    queueLog(h, second);
    h.app.reconcileQueuedLogChannel(second);
    assert.equal(reads, 10);
  }
  if (finish) finish(response([first, second]));
  await final;
  if (timing === 'after') queueLog(h, second);
  await runLogPoll(h, timing === 'before' ? 1500 : 1000);
  assert.equal(reads, 11, 'new admission must keep the shared watcher alive');
  for (const delay of h.app.actionReconcileDelays.slice(timing === 'before' ? 2 : 1)) await runLogPoll(h, delay);
  assert.equal(reads, timing === 'before' ? 19 : 20, 'new action receives ten checks');
  assert.equal(h.timers.size, 1, 'only the informational toast expiry remains');
});

for (const status of ['paused', 'complete', 'needs_attention']) test(`Members discovers an externally resumed ${status} import on visibility return`, async () => {
  let reads = 0, finish;
  const h = harness(async url => {
    if (!url.endsWith('/member-sync')) return response({members: []});
    if (++reads === 1) return response({status});
    return new Promise(resolve => { finish = resolve; });
  });
  const panel = memberView(h);
  await settle();
  visibility(h, 'hidden');
  visibility(h, 'visible');
  visibility(h, 'visible');
  assert.equal(reads, 2, 'visibility performs one fresh read without duplicating an in-flight read');
  finish(response({status: 'running', progress_revision: 2}));
  await settle();
  assert.match(textOf(panel), /Running/);
  assert.ok([...h.timers.values()].some(timer => timer.delay === 10000));
});

for (const failure of [503, 429]) test(`new log admission preserves ${failure} cooldown and retries`, async () => {
  const first = logJob(), second = logJob('member_leave');
  let reads = 0;
  const h = harness(async () => {
    if (++reads === 1) return {ok: false, status: failure, headers: {get: () => failure === 429 ? '120' : null}, text: async () => '{}'};
    return response([first, {...second, state: 'succeeded'}]);
  });
  logView(h);
  queueLog(h, first);
  await runLogPoll(h, 1000);
  queueLog(h, second);
  await h.app.reconcileQueuedLogChannel(second);
  assert.equal(reads, 1);
  await runLogPoll(h, failure === 429 ? 120000 : 1500);
  assert.equal(h.app.state.config.log_channels[1].pending_action, null);
  assert.equal(reads, 2);
});

test('replayed admission does not extend the bounded log watcher', async () => {
  const job = logJob();
  const h = harness(async () => response([job]));
  logView(h);
  queueLog(h, job);
  for (const delay of h.app.actionReconcileDelays) {
    queueLog(h, job);
    await runLogPoll(h, delay);
  }
  assert.equal(h.timers.size, 1, 'only toast expiry remains');
});

for (const stage of ['receipt', 'mapping']) for (const exit of ['navigation', 'navigation return', 'auth loss', 'logout'])
  test(`late log ${stage} response after ${exit} cannot update the row`, async () => {
    const job = logJob();
    let finish, calls = 0;
    const h = harness(async url => {
      if (url.endsWith('/logout')) return new Promise(() => {});
      if (!url.endsWith('/actions') && !url.includes('/logchannels/')) return response({cases: []});
      calls++;
      if (stage === 'mapping' && url.endsWith('/actions')) return response([{...job, state: 'failed'}]);
      return new Promise(resolve => { finish = resolve; });
    });
    logView(h);
    queueLog(h, job);
    const pending = h.app.reconcileQueuedLogChannel(job);
    await settle();
    const row = h.app.state.config.log_channels[0];
    const snapshot = JSON.stringify(row);
    if (exit.startsWith('navigation')) {
      h.app.navigate('cases');
      if (exit === 'navigation return') h.app.navigate('logchannels');
    } else if (exit === 'logout') h.app.logout();
    else h.app.handleAuthLoss({code: 'auth_lost', message: 'expired'});
    await settle();
    finish(response(stage === 'receipt' ? [{...job, state: 'succeeded'}] : {effective: '999', guild_override: '999'}));
    await pending;
    await settle();
    assert.equal(JSON.stringify(row), snapshot);
    visibility(h, 'hidden');
    visibility(h, 'visible');
    assert.equal(calls, stage === 'receipt' ? 1 : 2);
    assert.equal([...h.timers.values()].filter(timer => timer.delay === 1500).length, exit === 'navigation return' ? 1 : 0);
  });

for (const failure of [503, 429]) test(`Members visibility refresh recovers from ${failure} without bypassing cooldown`, async () => {
  let reads = 0;
  const h = harness(async url => {
    if (!url.endsWith('/member-sync')) return response({members: []});
    if (++reads === 1) return response({status: 'paused'});
    if (reads === 2) return {ok: false, status: failure, headers: {get: () => failure === 429 ? '120' : null}, text: async () => '{}'};
    return response({status: 'running'});
  });
  const panel = memberView(h);
  await settle();
  visibility(h, 'hidden'); visibility(h, 'visible'); await settle();
  assert.equal(reads, 2);
  visibility(h, 'hidden'); h.advanceTime(5000); visibility(h, 'visible');
  assert.equal(reads, 2);
  await runMemberPoll(h, failure === 429 ? 115000 : 5000);
  assert.equal(reads, 3);
  assert.match(textOf(panel), /Running/);
});

for (const exit of ['navigation', 'auth loss', 'logout']) test(`Members visibility read ignores a late response after ${exit}`, async () => {
  let reads = 0, finish;
  const h = harness(async url => {
    if (url.endsWith('/logout')) return new Promise(() => {});
    if (!url.endsWith('/member-sync')) return response({members: [], cases: []});
    if (++reads === 1) return response({status: 'paused'});
    return new Promise(resolve => { finish = resolve; });
  });
  h.app.state.config = {enrollment_id: 'membership'};
  h.app.navigate('members');
  await settle();
  visibility(h, 'hidden'); visibility(h, 'visible');
  assert.equal(reads, 2);
  if (exit === 'navigation') h.app.navigate('cases');
  else if (exit === 'logout') h.app.logout();
  else h.app.handleAuthLoss({code: 'auth_lost', message: 'expired'});
  await settle();
  finish(response({status: 'running', progress_revision: 2}));
  await settle();
  visibility(h, 'hidden'); visibility(h, 'visible');
  assert.equal(reads, 2);
  assert.equal([...h.timers.values()].filter(timer => timer.delay >= 10000).length, 0);
  assert.doesNotMatch(h.nodes.get('#content')?.textContent || '', /running/i);
});

for (const failure of [false, true]) test(`Members preserves a ${failure ? 'rate limit' : 'worker deadline'} received while hidden`, async () => {
  let reads = 0, finish;
  const h = harness(async url => {
    if (!url.endsWith('/member-sync')) return response({members: []});
    if (++reads === 1) return response({status: 'paused'});
    return new Promise(resolve => { finish = resolve; });
  });
  memberView(h); await settle();
  visibility(h, 'hidden'); visibility(h, 'visible'); visibility(h, 'hidden');
  finish(failure
    ? {ok: false, status: 429, headers: {get: () => '120'}, text: async () => '{}'}
    : response({status: 'waiting', as_of: 1000, next_attempt_at: 121000}));
  await settle();
  h.advanceTime(20000); visibility(h, 'visible');
  assert.equal(reads, 2);
  assert.ok([...h.timers.values()].some(timer => timer.delay === 100000));
});

test('logout rejects an admission response that arrives before logout completes', async () => {
  const h = harness(async () => new Promise(() => {}));
  logView(h);
  h.app.logout();
  assert.equal(h.app.applyQueuedLogChannel(logJob()), false);
  assert.equal(h.app.state.config.log_channels[0].effective, '111');
});

test('a late authoritative mapping rate limit preserves its deadline after navigation', async () => {
  let finish;
  const job = {...logJob(), state: 'failed'};
  const h = harness(async url => {
    if (url.includes('/logchannels/')) return new Promise(resolve => { finish = resolve; });
    return response({cases: []});
  });
  logView(h);
  queueLog(h, job);
  const read = h.app.reconcileQueuedLogChannel(job);
  h.app.navigate('cases');
  finish({ok: false, status: 429, headers: {get: () => '120'}, text: async () => '{}'});
  await read;
  h.app.navigate('logchannels');
  assert.ok([...h.timers.values()].some(timer => timer.delay === 120000));
  assert.equal(h.app.state.config.log_channels[0].effective, '222');
});

test('Members refreshes on visibility after a rejected control leaves an idle status', async () => {
  let reads = 0;
  const action = {id: 'resume', guild_id: '987654321098765432', actor_id: '123456789012345678', enrollment_id: 'membership', state: 'pending'};
  const h = harness(async url => {
    if (url.endsWith('/member-sync/actions')) return response(action);
    if (url.endsWith('/actions')) return response([{...action, state: 'failed'}]);
    if (url.endsWith('/member-sync')) return response({status: ++reads <= 2 ? 'paused' : 'running', run_id: 'import', progress_revision: 1});
    return response({members: []});
  });
  const panel = memberView(h);
  await settle();
  await fire(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Resume'), 'click');
  assert.equal(reads, 2);
  assert.match(textOf(panel), /action failed/);
  assert.equal([...h.timers.values()].filter(timer => timer.delay >= 10000).length, 0);
  visibility(h, 'hidden'); visibility(h, 'visible'); await settle();
  assert.equal(reads, 3, 'an inactive status must not retain an obsolete poll deadline');
  assert.match(textOf(panel), /Running/);
});


for (const id of ['mention_spam', 'custom:0123456789abcdef', 'attachment_flood', 'repeat_text']) {
  test(`${id} ban editor defaults safely, persists purge and preserves legacy days`, async () => {
    const calls = [];
    const h = harness(async (_url, options) => {
      if (options.method === 'PUT') calls.push(JSON.parse(options.body));
      return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: []});
    });
    const spam = ['attachment_flood', 'repeat_text'].includes(id);
    const effective = {
      name: 'Spam', enabled: true, dry_run: false,
      params: id.startsWith('custom:') ? {kind:'word', words:['scam']} :
        id === 'attachment_flood' ? {mode:'exact_image', min_channels:3, min_attachments:2, window_secs:60} :
        id === 'repeat_text' ? {mode:'exact_text', min_channels:3, min_length:20, window_secs:60} : {},
      actions: [...(spam ? [{at:1, action:'delete'}] : []), {at:1, action:'ban', delete_days:0}],
    };
    const edit = data => h.app.editRule({name:'Spam', rule_id:id, effective:data});
    const banSelect = modal => [...modal.querySelectorAll('select')].find(select => [...select.options].some(o => o.textContent === 'Delete last hour'));
    const save = modal => fire(findNode(modal, n => n.localName === 'button' && n.textContent === 'Save'), 'click');
    let modal = await edit(effective);
    assert.equal(banSelect(modal).value, 'ban', 'missing option stays Ban');
    await save(modal);
    let action = calls.at(-1).data.actions.find(a=>a.action === 'ban');
    assert.equal(action.delete_days, 0);
    assert.ok(!action.purge_last_hour);
    modal = await edit(calls.at(-1).data);
    await chooseOption(banSelect(modal), 'Delete last hour');
    await save(modal);
    action = calls.at(-1).data.actions.find(a=>a.action === 'ban');
    assert.equal(action.purge_last_hour, true);
    assert.equal(action.delete_days, 0);
    modal = await edit(calls.at(-1).data);
    assert.equal(banSelect(modal).value, 'purge');
    await chooseOption(banSelect(modal), 'Keep messages');
    await save(modal);
    action = calls.at(-1).data.actions.find(a=>a.action === 'ban');
    assert.equal(action.purge_last_hour, false);
    assert.equal(action.delete_days, 0);
    const legacy = structuredClone(effective);
    legacy.actions.at(-1).delete_days = 1;
    modal = await edit(legacy);
    assert.equal(banSelect(modal).value, 'legacy');
    await save(modal);
    assert.equal(calls.at(-1).data.actions.at(-1).delete_days, 1, 'unchanged save keeps one day');
    modal = await edit(calls.at(-1).data);
    await chooseOption(banSelect(modal), 'Delete last hour');
    await save(modal);
    assert.equal(calls.at(-1).data.actions.at(-1).delete_days, 0);
    assert.equal(calls.at(-1).data.actions.at(-1).purge_last_hour, true);
    if (spam) {
      modal = await edit(calls.at(-1).data);
      const toggle = findNode(modal,n=>n.localName === 'label' && textOf(n).includes('Dry-run (log only)'));
      findNode(toggle,n=>n.localName === 'input').checked = true;
      await save(modal);
      assert.deepEqual(calls.at(-1).data.actions.map(a=>a.action), ['log']);
      assert.equal(calls.at(-1).data.actions[0].purge_last_hour, true, 'dry-run retains inert preference');
      modal = await edit(calls.at(-1).data);
      assert.equal(banSelect(modal).value, 'purge');
    }
  });
}

test('Cases shows a prominent loading state before the list resolves, then empty state', async () => {
  let resolve;
  const h = harness(() => new Promise(done => { resolve = done; }));
  const panel = h.app.tabCases();
  const status = panel.querySelector('[role="status"]');
  assert.ok(status, 'loading is visible on the initial render');
  assert.match(status.textContent, /Loading cases/);
  assert.equal(panel.querySelector('table'), null, 'hide the empty table while loading');
  resolve(response({cases: [], summaries: {}}));
  await settle();
  assert.equal(panel.querySelector('[role="status"]'), null);
  assert.match(textOf(panel), /No selected cases on this page/);
});

test('Cases replaces loading with the browser timeout error', async () => {
  const h = harness((_url, options) => new Promise((_resolve, reject) => {
    options.signal.addEventListener('abort', () => reject(Object.assign(new Error('aborted'), {name: 'AbortError'})));
  }));
  const panel = h.app.tabCases();
  await settle();
  const timer = [...h.timers.values()].find(timer => timer.delay === 30000);
  assert.ok(timer);
  await timer.fn();
  assert.equal(panel.querySelector('[role="status"]'), null);
  assert.match(panel.querySelector('[role="alert"]').textContent, /Could not load cases: Request timed out/);
});

test('Cases cancels the superseded list on refresh and displays server errors', async () => {
  const signals = [];
  let resolve;
  const h = harness((_url, options) => {
    signals.push(options.signal);
    return new Promise(done => { resolve = done; });
  });
  const panel = h.app.tabCases();
  await settle();
  const refresh = [...panel.querySelectorAll('button')].find(button => button.textContent === 'Refresh');
  await fire(refresh, 'click');
  assert.equal(signals.length, 2);
  assert.equal(signals[0].aborted, true);
  assert.equal(signals[1].aborted, false);
  resolve({ok: false, status: 503, headers: {get: () => null}, text: async () => JSON.stringify({error: 'guild store is unavailable'})});
  await settle();
  assert.match(panel.querySelector('[role="alert"]').textContent, /Could not load cases: guild store is unavailable/);
  assert.equal(panel.querySelector('[role="status"]'), null);
});

test('Badwords setup adds literal lists, displays entries and tests saved plus draft words', async () => {
  const calls = [];
  const word = {id: 7, guild_id: '987654321098765432', pattern: 'compiled', word: 'pump and dump', note: 'retained note', valid: true};
  const h = harness(async (url, options) => {
    const body = options.body && JSON.parse(options.body); calls.push({url, body, headers: options.headers});
    if (url.endsWith('/testbadwords')) return response({matched: true, matches: [{label: 'pump and dump', source: 'saved'}]});
    if (url.endsWith('/config')) return response({enrollment_id: 'membership', badwords: [word], rules: []});
    if (body.pattern) return response({ok: true, config_patch: {kind: 'badword', operation: 'add', value: {...word, id: 8, pattern: body.pattern, word: null}}});
    return response({ok: true, config_patch: {kind: 'badword', operation: 'add_many', ids: [word.id]}});
  });
  h.app.state.config = {enrollment_id: 'membership', badwords: [], rules: []};
  h.app.state.tab = 'badwords'; h.app.renderTab();
  const words = h.document.querySelector('textarea'); assert.ok(words);
  words.value = 'scam, pump and dump\nc++'; await fire(words, 'input');
  const button = text => [...h.document.querySelectorAll('button')].find(n => n.textContent === text);
  await fire(button('Add'), 'click');
  assert.equal(calls[0].body.words, 'scam, pump and dump\nc++');
  assert.equal(calls[0].body.pattern, undefined);
  assert.ok(calls[1].url.endsWith('/config'), 'compact batch acknowledgement reloads configuration');
  assert.equal(calls[1].headers['x-jmodguard-save'], undefined);
  assert.match(h.document.body.textContent, /retained note/);
  assert.equal(h.app.state.config.badwords.length, 1);
  assert.match(h.document.body.textContent, /pump and dump/);
  const draft = h.document.querySelector('textarea'); draft.value = 'draft'; await fire(draft, 'input');
  const sample = h.document.querySelector('input[placeholder*="sample"]'); sample.value = 'pump and dump'; await fire(sample, 'input');
  await fire(button('Test'), 'click');
  assert.equal(calls.at(-1).body.words, 'draft');
  assert.equal(calls.at(-1).headers['x-jmodguard-enrollment'], 'membership');
  assert.equal(calls.at(-1).headers['x-jmodguard-save'], undefined);
  assert.match(h.document.querySelector('.tester-result').textContent, /“pump and dump” matched:pump and dumpSaved list/);
  assert.equal(h.document.querySelector('#test-pattern'), null);
  const advanced = [...h.document.querySelectorAll('select')].find(n => [...n.options].some(o => /Advanced regex/.test(o.textContent)));
  assert.ok(advanced); advanced.value = 'regex'; await fire(advanced, 'change');
  const pattern = h.document.querySelector('textarea'); pattern.value = '^ADVANCED$'; await fire(pattern, 'input');
  await fire(button('Add'), 'click');
  assert.equal(calls.at(-1).body.pattern, '^ADVANCED$');
});

test('Badwords setup reaches existing rule enable escalation exemptions without empty JSON', async () => {
  const h = harness();
  const rule = {rule_id: 'badword', name: 'Badwords', effective: {enabled: true, dry_run: true, params: {}, actions: [{at: 1, action: 'warn'}]}};
  h.app.state.config = {badwords: [], rules: [rule]}; h.app.state.tab = 'badwords'; h.app.renderTab();
  const settings = [...h.document.querySelectorAll('button')].find(n => n.textContent === 'Edit actions & exemptions');
  assert.ok(settings); await fire(settings, 'click');
  const modal = h.document.querySelector('.modal-overlay');
  for (const text of ['Enabled', 'Dry-run', 'Actions', 'Skip roles', 'Skip moderators']) assert.ok(modal.textContent.includes(text));
  assert.doesNotMatch(modal.textContent, /Parameters \(JSON\)/);
  const other = await h.app.editRule({...rule, rule_id: 'mention_spam'});
  assert.doesNotMatch(other.textContent, /Parameters \(JSON\)/);
  assert.match(other.textContent, /Window \(seconds\)/);
  assert.match(other.textContent, /Maximum mentions in window/);
});

// #620: visible help is one short idea per line; longer notes wait in a collapsed Good to know.
function visibleHelp(root) {
  return [...root.querySelectorAll('p')]
    .filter((p) => !p.closest('details:not([open]), [role="tooltip"], table'))
    .map((p) => p.textContent.trim())
    .filter(Boolean);
}
function assertShortHelp(root, page, maxWords = 20) {
  for (const text of visibleHelp(root)) assert.ok(text.split(/\s+/).length <= maxWords, `${page}: "${text}"`);
  for (const notes of root.querySelectorAll('details.good-to-know')) {
    assert.equal(notes.open, false, `${page}: Good to know starts collapsed`);
    assert.ok(notes.querySelectorAll('li').length > 0, `${page}: Good to know has one note per line`);
  }
}

test('Workspace pages keep explanatory text short and move details into collapsed notes', async () => {
  const badword = { rule_id: 'badword', name: 'Badwords', description: 'Blocks listed words.', effective: { enabled: true, dry_run: false, params: {}, actions: [{ at: 1, action: 'warn' }] } };
  const knownSpam = { rule_id: 'known_spam', name: 'Known spam', description: 'Bans confirmed spam.', effective: { enabled: true, dry_run: true, params: {}, actions: [] } };
  const config = {
    enrollment_id: 'membership', settings: { prefix: '!', bot_name: '' }, badwords: [], known_spam: [], known_bad_images: [], log_channels: [],
    rules: [badword, knownSpam], commands: [{ name: 'ping', scope: 'guild', effective: { name: 'ping', category: 'util', description: 'Ping', permission: 'everyone', enabled: true } }],
  };
  const expected = {
    dashboard: /Save in each editor/,
    rules: /Each rule catches one kind of abuse/,
    badwords: /Block words and phrases/,
    'known-spam': /Ban members who post spam/,
    'known-bad-images': /Ban images you've already confirmed/,
    commands: /Change command replies/,
  };
  for (const [tab, intro] of Object.entries(expected)) {
    const h = harness(async () => response({ events: 0, warns: 0, bans: 0, cases: 0 }));
    h.app.state.config = config;
    h.app.state.tab = tab;
    h.app.renderTab();
    await settle();
    const content = h.nodes.get('#content');
    assert.match(content.textContent, intro, tab);
    assertShortHelp(content, tab);
  }
});

test('Community pages keep explanatory text short and move details into collapsed notes', async () => {
  const config = {
    enrollment_id: 'membership', settings: { prefix: '!', bot_name: 'Guard' }, settings_override: {}, global_settings: { prefix: '!' },
    rules: [], commands: [], badwords: [], log_channels: [{ event: 'message_delete', effective: null, scope: 'guild' }],
  };
  const expected = {
    logchannels: /Pick a channel in this server for each kind of event report/,
    bans: /Bans the bot made or saw in Discord/,
    actions: /The latest 50 requests sent to the bot/,
    cases: /Moderation cases for this server/,
    settings: /Members with a listed role can sign in and open this server only/,
  };
  for (const [tab, intro] of Object.entries(expected)) {
    const h = harness(async (url) => response(/access-roles/.test(url) ? { roles: [], revision: 'r1', ttl_secs: 30 }
      : /case-delete-roles/.test(url) ? { roles: [], revision: 'r1' } : /cases/.test(url) ? { cases: [] } : []));
    h.app.state.config = config;
    h.app.state.tab = tab;
    h.app.renderTab();
    await settle();
    const content = h.nodes.get('#content');
    assert.match(content.textContent, intro, tab);
    assertShortHelp(content, tab);
  }
  // The Analytics tooltip is one short idea per line.
  const h = harness(async () => response(analyticsSummary(30)));
  h.app.state.config = ANALYTICS_CONFIG;
  const panel = h.app.tabAnalytics();
  await settle();
  const tip = await openTooltip(panel.querySelector('.tooltip-trigger'));
  const lines = [...tip.querySelectorAll('.tooltip-line')].map((line) => line.textContent);
  assert.ok(lines.length > 1, 'the tooltip is split into lines');
  for (const line of lines) assert.ok(line.split(/\s+/).length <= 20, line);
});

test('Badwords shows what is handled automatically, an entry counter, the action in words and results only after a test', async () => {
  const requests = [];
  const h = harness(async (url, options) => {
    requests.push({ url, body: JSON.parse(options.body) });
    return response({ matched: true, matches: [{ label: 'scam', source: 'saved' }, { label: 'Regex · c.m', source: 'draft' }] });
  });
  const rule = { rule_id: 'badword', name: 'Badwords', effective: { enabled: true, dry_run: false, params: {}, actions: [
    { at: 3, action: 'timeout', duration_minutes: 10 }, { at: 1, action: 'warn' }, { at: 5, action: 'ban', purge_last_hour: true },
  ] } };
  h.app.state.config = { enrollment_id: 'membership', badwords: [], rules: [rule] };
  h.app.state.tab = 'badwords'; h.app.renderTab(); await settle();
  const content = h.nodes.get('#content');
  const auto = content.querySelector('[aria-label="Words and phrases handle automatically"]');
  assert.match(auto.textContent, /^Words and phrases handle automatically:/);
  assert.deepEqual([...auto.querySelectorAll('.badge')].map((chip) => chip.textContent),
    ['Upper and lower case', 'Accents', 'Hidden characters', 'Spacing', 'Leetspeak', 'Whole words']);
  for (const chip of auto.querySelectorAll('.badge')) assert.ok(chip.title, `${chip.textContent} explains itself on hover`);
  assert.equal(textOf(content.querySelector('.list-status .rule-summary')),
    'When a message matches your Badwords list: Strike 1: Warn · Strike 3: Timeout 10 min · Strike 5: Ban (delete last hour).');
  assert.match(content.textContent, /No words yet\. Add some above, for example: scam, free nitro/);
  assert.match(content.textContent, /0\/32 entries/);
  const words = content.querySelector('textarea[aria-label="Words or phrases"]');
  words.value = 'scam, free nitro\n\nspam,'; await fire(words, 'input');
  assert.match(content.textContent, /3\/32 entries/);
  assert.equal(content.querySelector('.tester-result'), null, 'no empty results box before a test');
  const sample = content.querySelector('input[placeholder^="sample text"]');
  sample.value = '5c4m'; await fire(sample, 'input');
  await fire([...content.querySelectorAll('button')].find((b) => b.textContent === 'Test'), 'click');
  assert.equal(requests.at(-1).body.sample, '5c4m');
  const result = content.querySelector('.tester-result');
  assert.equal(result.querySelector('.tester-result-title').textContent, '“5c4m” matched:');
  assert.deepEqual([...result.querySelectorAll('li')].map((li) => [...li.children].map((n) => n.textContent)),
    [['scam', 'Saved list'], ['Regex · c.m', 'Draft above']], 'each matching entry and where it came from');

  // Advanced regex is also checked against the disguise-free lowercase forms (normalize::matches_badword),
  // but only ordinary words get automatic whole-word boundaries (normalize::literal_badword_pattern).
  const entryHelp = () => content.querySelector('.list-add .entry-help').textContent;
  assert.equal(entryHelp(), 'Matches whole words and catches common disguises.');
  await chooseOption(content.querySelector('.list-add select'), 'Advanced regex');
  assert.equal(entryHelp(), 'Checked as written and as a lowercase copy with disguises removed. Add \\b for whole words.');
  assert.ok(content.querySelector('textarea[aria-label="Advanced regex pattern"]'));
  assert.match(content.textContent, /One pattern, up to 512 bytes\./);
  assert.doesNotMatch(content.textContent, /Disguises are not handled/);

  // The summary names what the bot runs (RuleDef::action_for_strike, timeout of at least one minute).
  const summary = () => textOf(h.nodes.get('#content').querySelector('.list-status .rule-summary'));
  const when = 'When a message matches your Badwords list: ';
  for (const [actions, expected] of [
    [[{ at: 1, action: 'timeout', duration_minutes: 0 }], 'Timeout 1 min'],
    [[{ at: 1, action: 'timeout' }], 'Timeout 1 min'],
    [[{ at: 1, action: 'ban' }, { at: 1, action: 'warn' }], 'Warn'],
    [[{ at: 1, action: 'warn' }, { at: 1, action: 'ban' }], 'Ban (keep messages)'],
    [[{ at: 0, action: 'warn' }, { at: 2, action: 'kick' }], 'Strike 1: Warn · Strike 2: Kick'],
    [[{ at: 0, action: 'warn' }, { at: 1, action: 'kick' }], 'Kick'],
    [[], 'no action'],
  ]) {
    rule.effective.actions = actions;
    rule.effective.dry_run = false;
    h.app.renderTab(); await settle();
    assert.equal(summary(), `${when}${expected}.`, JSON.stringify(actions));
    rule.effective.dry_run = true;
    h.app.renderTab(); await settle();
    assert.equal(summary(), `${when}${expected}. Dry-run: only logs.`, JSON.stringify(actions));
  }
  rule.effective.enabled = false;
  h.app.renderTab(); await settle();
  assert.equal(summary(), `${when}no action. Off: the rule is ignored.`);
});

test('Badwords rule saves enable actions and exemptions through the setup path', async () => {
  let submitted;
  const h = harness(async (url, options) => {
    submitted = JSON.parse(options.body);
    return response({config_patch: {kind: 'rule', id: 'badword', scope: 'guild', value: submitted.data}});
  });
  const rule = {rule_id: 'badword', name: 'Badwords', effective: {enabled: false, dry_run: true, params: {}, actions: [{at: 1, action: 'warn'}]}};
  h.app.state.config = {enrollment_id: 'membership', badwords: [], rules: [rule]};
  h.app.state.tab = 'badwords'; h.app.renderTab();
  await fire([...h.document.querySelectorAll('button')].find(n => n.textContent === 'Edit actions & exemptions'), 'click');
  const modal = h.document.querySelector('.modal-overlay');
  await fire(modal.querySelector('input[type="checkbox"]'), 'change', {target: {checked: true}});
  await chooseOption(modal.querySelector('.escalation-step select'), 'Timeout');
  const roles = findNode(modal, n => n.localName === 'label' && textOf(n).startsWith('Skip roles')).control;
  roles.value = '9007199254740993'; await fire(roles, 'input'); await fire(roles, 'keydown', {key: 'Enter'});
  await fire(findNode(modal, n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  assert.equal(submitted.data.enabled, true);
  assert.equal(submitted.data.dry_run, true);
  assert.equal(submitted.data.actions[0].action, 'timeout');
  assert.deepEqual(submitted.data.whitelist_roles, ['9007199254740993']);
  assert.deepEqual(submitted.data.params, {});
  assert.equal(h.app.state.tab, 'badwords');
  assert.equal(h.document.querySelector('.modal-overlay'), null);
});

// #622: Badwords, Known spam and Known-bad images share one page pattern.
const LIST_RULES = () => [
  { rule_id: 'badword', name: 'Badwords', guild_override: true, effective: { enabled: true, dry_run: false, params: {}, actions: [{ at: 1, action: 'warn' }] } },
  { rule_id: 'known_spam', name: 'Known spam', global: true, effective: { enabled: true, dry_run: true, params: {}, actions: [{ at: 1, action: 'ban', purge_last_hour: true }] } },
  { rule_id: 'attachment_flood', name: 'Exact image spam', effective: { enabled: true, dry_run: false,
    params: { mode: 'exact_image', min_channels: 3, min_attachments: 2, window_secs: 90 },
    actions: [{ at: 1, action: 'delete', reason: 'spam match' }, { at: 1, action: 'ban', reason: 'spam match', delete_days: 0, purge_last_hour: true }] } },
];

test('list pages show status, add form, list, then tester or preview, with search and filters once the list has items', async () => {
  const guild = '987654321098765432';
  const config = {
    enrollment_id: 'membership', rules: LIST_RULES(),
    badwords: [
      { id: 1, guild_id: guild, word: 'free nitro', pattern: 'x', note: 'nitro wave', valid: true },
      { id: 2, guild_id: '0', word: 'scam', pattern: 'x', note: '', valid: true },
      { id: 3, guild_id: guild, word: null, pattern: '(a+)+$', note: '', valid: false, error: 'failed compile limits' },
    ],
    known_spam: [{ id: '1', guild_id: guild, kind: 'url', value: 'tinyurl.com/*', note: null }],
    known_bad_images: [{ hash: 'ab'.repeat(32), added_at: '2026-01-01', added_via: 'webui', actor: 'unknown', note: 'qr' }],
  };
  const expected = {
    badwords: [['list-status', 'list-add', 'list-table', 'list-extra'], 'When a message matches your Badwords list: Warn.'],
    'known-spam': [['list-status', 'list-add', 'list-table', 'list-extra'], 'When a message matches Known spam: Ban and delete the last hour of messages. Dry-run: only logs.'],
    'known-bad-images': [['list-status', 'list-add', 'list-table'], 'When someone posts a listed image, or posts the same 2 or more images in 3 or more channels within 90 seconds: Delete the messages and ban (delete last hour).'],
  };
  for (const [tab, [order, summary]] of Object.entries(expected)) {
    const h = harness();
    h.app.state.config = structuredClone(config);
    h.app.state.tab = tab; h.app.renderTab(); await settle();
    const page = h.nodes.get('#content .list-page');
    const sections = [...page.querySelectorAll('.list-card')].map((card) => order.find((name) => card.classList.contains(name)));
    assert.deepEqual(sections, order, tab);
    assert.equal(textOf(page.querySelector('.list-status .rule-summary')), summary, tab);
    const editButton = page.querySelector('.list-status .mantine-Button-root');
    assert.equal(editButton.textContent, 'Edit actions & exemptions', tab);
    assert.equal(editButton.getAttribute('data-size'), 'md', `${tab}: normal-size edit button`);
    assert.ok(page.querySelector('.list-add .list-form-submit .mantine-Button-root[data-variant="filled"]'), `${tab}: Add is the primary button under the entry`);
    assert.ok(page.querySelector('.list-table input[data-search]'), `${tab}: search once the list has items`);
    const tester = page.querySelector('details.list-extra');
    if (tester) assert.equal(tester.open, false, `${tab}: the tester or preview starts collapsed`);
  }

  // Badwords: the table has the issue's columns; search and filters narrow the rows without a request.
  const requests = [];
  const h = harness(async (url) => { requests.push(url); return response({}); });
  h.app.state.config = structuredClone(config);
  h.app.state.tab = 'badwords'; h.app.renderTab(); await settle();
  const table = () => h.nodes.get('#content .list-table');
  const entries = () => [...table().querySelectorAll('tbody tr')].map((row) => row.cells[0].textContent);
  assert.deepEqual([...table().querySelectorAll('th')].map((th) => th.textContent), ['Entry', 'Type', 'Scope', 'Note', 'Actions']);
  assert.deepEqual([...table().querySelectorAll('tbody tr')][2].cells[0].textContent, '(a+)+$not enforced');
  assert.equal([...table().querySelectorAll('tbody tr')][1].cells[2].textContent, 'Global');
  const search = table().querySelector('input[data-search]');
  search.value = 'NITRO'; await fire(search, 'input');
  assert.deepEqual(entries(), ['free nitro'], 'search matches entries and notes, ignoring case');
  search.value = ''; await fire(search, 'input');
  await chooseOption(table().querySelector('select[aria-label="Filter by type"]'), 'Advanced regex');
  assert.deepEqual(entries(), ['(a+)+$not enforced']);
  await chooseOption(table().querySelector('select[aria-label="Filter by scope"]'), 'Global');
  assert.deepEqual(entries(), ['Nothing matches the search.']);
  await chooseOption(table().querySelector('select[aria-label="Filter by type"]'), 'All types');
  assert.deepEqual(entries(), ['scam']);
  assert.deepEqual(requests, [], 'filtering never re-fetches');
  assert.equal(h.app.isDirty(), false, 'search and filters are not unsaved edits');

  // The tester stays open across the remount after a save.
  const tester = () => h.nodes.get('#content details.list-extra');
  tester().open = true; await fire(tester(), 'toggle');
  h.app.renderTab(); await settle();
  assert.equal(tester().open, true);

  // An empty list shows its hint without search or filters.
  h.app.state.config = { ...structuredClone(config), badwords: [] };
  h.app.renderTab(); await settle();
  assert.equal(table().querySelector('input[data-search], select'), null);
  assert.match(table().textContent, /No words yet/);
});

test('list page status toggles save the rule with only that change and show the saved state after a failure', async () => {
  const puts = [];
  let fail = false;
  const h = harness(async (url, options) => {
    if (options.method !== 'PUT') return response({});
    const body = JSON.parse(options.body);
    puts.push({ url, body });
    if (fail) return { ok: false, status: 500, headers: { get: () => null }, text: async () => JSON.stringify({ error: 'database unavailable' }) };
    return response({ config_patch: { kind: 'rule', id: url.split('/').pop(), scope: 'guild', value: body.data } });
  });
  h.app.state.config = { enrollment_id: 'membership', rules: LIST_RULES(), badwords: [], known_spam: [], known_bad_images: [] };
  const toggle = (label) => findNode(h.nodes.get('#content .list-status'), (n) => n.localName === 'label' && textOf(n).startsWith(label)).querySelector('input');

  h.app.state.tab = 'badwords'; h.app.renderTab(); await settle();
  await fire(toggle('Enabled'), 'change', { target: { checked: false } });
  assert.ok(puts[0].url.endsWith('/rules/badword'));
  assert.deepEqual(puts[0].body, { scope: 'guild', clear_guild_override: false, data: { enabled: false, dry_run: false, params: {}, actions: [{ at: 1, action: 'warn' }] } });
  assert.equal(textOf(h.nodes.get('#content .rule-summary')), 'When a message matches your Badwords list: Warn. Off: the rule is ignored.');
  assert.equal(toggle('Enabled').checked, false);
  assert.equal(h.app.isDirty(), false, 'a toggle saves at once, so it leaves no unsaved edit');

  // Exact image spam keeps its test and enforce shapes, as the rule editor saves them.
  h.app.state.tab = 'known-bad-images'; h.app.renderTab(); await settle();
  await fire(toggle('Dry-run'), 'change', { target: { checked: true } });
  const image = puts[1];
  assert.ok(image.url.endsWith('/rules/attachment_flood'));
  assert.equal(image.body.data.dry_run, true);
  assert.deepEqual(image.body.data.params, { mode: 'exact_image_test', min_channels: 3, min_attachments: 2, window_secs: 90 });
  assert.deepEqual(image.body.data.actions.map((a) => [a.action, a.purge_last_hour]), [['log', true]]);
  assert.equal(h.app.spamConfigured('attachment_flood', image.body.data), true);
  await fire(toggle('Dry-run'), 'change', { target: { checked: false } });
  assert.deepEqual(puts[2].body.data.params.mode, 'exact_image');
  assert.deepEqual(puts[2].body.data.actions.map((a) => a.action), ['delete', 'ban']);
  assert.equal(puts[2].body.data.actions[1].purge_last_hour, true);

  // A failed save leaves the toggle on the saved state.
  fail = true;
  await fire(toggle('Enabled'), 'change', { target: { checked: false } });
  assert.equal(puts.length, 4);
  assert.equal(toggle('Enabled').checked, true);
  assert.equal(h.app.state.config.rules.find((r) => r.rule_id === 'attachment_flood').effective.enabled, true);
  assert.equal(h.app.isDirty(), false);

  // An unconverted legacy image rule can only be fixed in the editor.
  h.app.state.config.rules.find((r) => r.rule_id === 'attachment_flood').effective = { enabled: true, dry_run: false, params: {}, actions: [{ at: 1, action: 'warn' }] };
  h.app.renderTab(); await settle();
  assert.equal(toggle('Enabled').disabled, true);
  assert.equal(toggle('Dry-run').disabled, true);
  assert.equal(textOf(h.nodes.get('#content .rule-summary')), 'Exact image spam is inactive. Open it to convert it.');
});

// Known spam's add form shows the sample or the URL entry, picked by its Entry type.
const knownSpamType = root => [...root.querySelectorAll('select')].find(s => [...s.options].some(o => o.textContent === 'URL pattern'));

test('known spam dedicated page adds samples and URL wildcards and confirms scoped removal', async () => {
  let rows = [], revision = '1'.repeat(32);
  const requests = [];
  const prompts = [];
  const removalPrompt = 'Remove this known spam entry?';
  let allowRemoval = false;
  const config = () => ({ enrollment_id: 'fixture-membership', known_spam: rows, config_revision: revision, rules: [], log_channels: [] });
  const h = harness(async (url, options) => {
    requests.push({url, options});
    if (url.endsWith('/config')) return response(config());
    const previous_revision = revision;
    revision = String(Number(revision[0]) + 1).repeat(32);
    let patch;
    if (options.method === 'POST') {
      const body = JSON.parse(options.body);
      const row = { id: String(rows.length + 1), guild_id: body.scope === 'global' ? '0' : h.app.state.guildId,
        kind: body.kind, value: body.value.trim(), note: body.note?.trim() || null };
      rows = [...rows, row];
      patch = { operation: 'add', value: row };
    } else {
      const removed = rows.find(row => url.endsWith('/' + row.id));
      rows = rows.filter(row => row !== removed);
      patch = { operation: 'delete', value: removed.id };
    }
    return response({ok: true, config_patch: { ...patch, kind: 'known_spam', previous_revision, revision }});
  }, new Map(), new Map(), message => {
    prompts.push(message);
    return allowRemoval;
  });
  h.app.state.config = config();
  h.app.state.tab = 'known-spam';
  let panel = h.app.tabKnownSpam();
  await settle();
  assert.match(panel.textContent, /reworded copy may not match/i);
  // Samples and URL patterns count against one 1024-entry limit per scope (db::known_spam).
  assert.match(panel.textContent, /This server and global each hold up to 1024 entries, samples and URL patterns combined\./);
  assert.doesNotMatch(panel.textContent, /1024 patterns/);
  const sample = panel.querySelector('textarea');
  sample.value = 'I used to work as Full Stack AI developer'; await fire(sample, 'input');
  const note = panel.querySelector('input[data-note]');
  note.value = 'Owner sample'; await fire(note, 'input');
  await fire([...panel.querySelectorAll('button')].find(b => b.textContent === 'Add sample'), 'click');
  assert.equal(requests.length, 1, 'ordinary add sends only the write');
  assert.equal(requests[0].options.method, 'POST');
  assert.equal(JSON.parse(requests[0].options.body).kind, 'sample');
  assert.equal(JSON.parse(requests[0].options.body).note, 'Owner sample');
  panel = h.app.tabKnownSpam(); await settle();
  assert.match(panel.textContent, /Full Stack AI developer/);
  await chooseOption(knownSpamType(panel), 'URL pattern');
  const url = panel.querySelector('input[data-url]');
  url.value = 'tinyurl.com/*'; await fire(url, 'input');
  await fire([...panel.querySelectorAll('button')].find(b => b.textContent === 'Add URL pattern'), 'click');
  assert.equal(requests.length, 2, 'each add sends only the write');
  assert.equal(JSON.parse(requests[1].options.body).kind, 'url');
  panel = h.app.tabKnownSpam(); await settle();
  assert.match(panel.textContent, /tinyurl.com/);
  const findUrlRow = () => [...panel.querySelectorAll('tbody tr')].find(row => row.cells[0].textContent === 'tinyurl.com/*');
  const urlRow = findUrlRow();
  assert.ok(urlRow, 'the URL pattern has its own row');
  const remove = iconAction(urlRow, 'Remove');
  const removals = () => requests.filter(({ options }) => options.method === 'DELETE').map(({ url }) => url);
  await fire(remove, 'click');
  assert.deepEqual(removals(), [], 'declining sends no removal request');
  assert.deepEqual(prompts, [removalPrompt]);
  assert.ok(findUrlRow(), 'declining leaves the URL pattern in the table');

  allowRemoval = true;
  await fire(remove, 'click');
  assert.deepEqual(prompts, [removalPrompt, removalPrompt]);
  assert.deepEqual(removals(), [`/api/guilds/${h.app.state.guildId}/known-spam/2`]);
  assert.deepEqual(Array.from(h.app.state.config.known_spam, row => row.id), ['1']);
  assert.equal(requests.length, 3, 'ordinary delete sends only the write');
});

test('known spam Global add keeps Global selected without an unsaved draft and keeps the other unsaved entry', async () => {
  let rows = [], revision = '1'.repeat(32);
  const posts = [];
  const config = () => ({ enrollment_id: 'fixture-membership', known_spam: structuredClone(rows), config_revision: revision, rules: [], log_channels: [] });
  const h = harness(async (url, options) => {
    if (url.endsWith('/config')) return response(config());
    if (!url.endsWith('/known-spam')) return response({});
    const body = JSON.parse(options.body);
    posts.push(body);
    const previous_revision = revision;
    revision = String(Number(revision[0]) + 1).repeat(32);
    const value = { id: String(rows.length + 1), guild_id: body.scope === 'global' ? '0' : h.app.state.guildId, ...body };
    rows = [...rows, value];
    return response({ ok: true, id: rows.length, config_patch: {
      kind: 'known_spam', operation: 'add', previous_revision, revision, value,
    } });
  });
  h.app.state.me.is_bot_owner = true;
  h.app.state.config = config();
  h.app.navigate('known-spam');
  const content = () => h.document.querySelector('#app');
  const scopeSelect = () => [...content().querySelectorAll('select')].find(s => [...s.options].some(o => o.textContent === 'This server'));
  await chooseOption(scopeSelect(), 'Global');
  await chooseOption(knownSpamType(content()), 'URL pattern');
  const url = content().querySelector('input[data-url]');
  url.value = 'tinyurl.com/*'; await fire(url, 'input');
  await chooseOption(knownSpamType(content()), 'Full message sample');
  const sample = content().querySelector('textarea');
  sample.value = 'Join our stocks community'; await fire(sample, 'input');
  await fire([...content().querySelectorAll('button')].find(b => b.textContent === 'Add sample'), 'click');
  assert.equal(posts[0].scope, 'global');
  assert.deepEqual(Object.keys(h.app.currentDrafts()), ['known-spam:url'], 'only the unsaved URL remains a draft');
  assert.equal(h.app.isDirty(), true);
  assert.equal(scopeSelect().value, 'global', 'the saved scope stays selected for the next add');
  await chooseOption(knownSpamType(content()), 'URL pattern');
  assert.equal(content().querySelector('input[data-url]').value, 'tinyurl.com/*', 'the URL draft survives switching forms');
  await fire([...content().querySelectorAll('button')].find(b => b.textContent === 'Add URL pattern'), 'click');
  assert.equal(posts[1].scope, 'global');
  assert.equal(posts[1].kind, 'url');
  assert.deepEqual(Object.keys(h.app.currentDrafts()), []);
  assert.equal(h.app.isDirty(), false, 'a successful Global add must not prompt to discard changes');
  assert.equal(scopeSelect().value, 'global');
  assert.ok(content().querySelector('input[data-url]'), 'the URL form stays chosen after its save');
  assert.match(content().textContent, /Join our stocks community/);
  assert.deepEqual(Array.from(h.app.state.config.known_spam, row => [row.id, row.guild_id]), [['1', '0'], ['2', '0']]);
  h.app.navigate('known-bad-images'); await settle();
  h.app.navigate('known-spam'); await settle();
  assert.equal(scopeSelect().value, 'guild', 'leaving the page resets the scope, as it cleared the Global draft before');
  assert.equal(knownSpamType(content()).value, 'sample', 'and the entry type');
  assert.equal(h.app.isDirty(), false);
});

test('known spam acknowledged Global add keeps Global selected when the refresh fails', async () => {
  let configFails = false;
  const posts = [];
  const config = () => ({ enrollment_id: 'fixture-membership', known_spam: [], rules: [], log_channels: [] });
  const h = harness(async (url, options) => {
    if (url.endsWith('/config')) {
      if (configFails) { configFails = false; return { ok: false, status: 500, headers: { get: () => null }, text: async () => JSON.stringify({ error: 'database unavailable' }) }; }
      return response(config());
    }
    posts.push(JSON.parse(options.body));
    configFails = true;
    return response({ ok: true, id: 1 });
  });
  h.app.state.me.is_bot_owner = true;
  h.app.state.config = config();
  h.app.navigate('known-spam');
  const content = () => h.document.querySelector('#app');
  const scopeSelect = () => [...content().querySelectorAll('select')].find(s => [...s.options].some(o => o.textContent === 'This server'));
  await chooseOption(scopeSelect(), 'Global');
  const sample = content().querySelector('textarea');
  sample.value = 'Join our stocks community'; await fire(sample, 'input');
  await fire([...content().querySelectorAll('button')].find(b => b.textContent === 'Add sample'), 'click');
  assert.equal(posts[0].scope, 'global');
  assert.match(content().textContent, /Configuration unavailable/);
  await fire([...content().querySelectorAll('button')].find(b => b.textContent === 'Retry'), 'click');
  assert.equal(scopeSelect().value, 'global', 'the acknowledged scope stays selected after the refresh recovers');
  assert.equal(content().querySelector('.card [role="alert"]'), null, 'an acknowledged add is not reported as unconfirmed');
  assert.deepEqual(Object.keys(h.app.currentDrafts()), []);
  assert.equal(h.app.isDirty(), false);
});

test('known spam add failure stays with its draft without claiming an outcome the browser cannot know', async () => {
  const lookups = [];
  const replies = [
    () => ({ ok: false, status: 400, headers: { get: () => null }, text: async () => JSON.stringify({ error: 'known spam entry already exists' }) }),
    () => ({ ok: false, status: 409, headers: { get: () => null }, text: async () => JSON.stringify({ code: 'save_unknown', error: 'Save outcome unavailable. Check the current configuration before saving again.' }) }),
    () => { throw new TypeError('Failed to fetch'); },
  ];
  const h = harness(async (url, options) => {
    if (url.endsWith('/config')) return response({ enrollment_id: 'fixture-membership', known_spam: [], rules: [], log_channels: [] });
    if (JSON.parse(options.body).kind === 'url') return response({ ok: true, id: 1 });
    lookups.push(options.headers['x-jmodguard-save-lookup']);
    return replies[lookups.length - 1]();
  }, new Map(), new Map(), () => false);
  h.app.state.config = { enrollment_id: 'fixture-membership', known_spam: [], rules: [], log_channels: [] };
  h.app.navigate('known-spam');
  const content = () => h.document.querySelector('#app');
  const sample = content().querySelector('textarea');
  sample.value = 'Join our stocks community'; await fire(sample, 'input');
  const add = label => fire([...content().querySelectorAll('button')].find(b => b.textContent === label), 'click');
  const alert = () => content().querySelector('.card [role="alert"]')?.textContent || '';
  await add('Add sample');
  assert.equal(alert(), 'Sample not confirmed as added: known spam entry already exists');
  assert.equal(h.app.currentDrafts()['known-spam:sample'].value, 'Join our stocks community');
  await add('Add sample');
  assert.equal(alert(), 'Sample not confirmed as added: Save outcome unavailable. Check the current configuration before saving again. Retrying the same entry, note and scope only looks up the earlier request; no new save was sent.');
  await add('Add sample');
  const unconfirmed = 'Sample not confirmed as added: Failed to fetch Retrying the same entry, note and scope only looks up the earlier request; no new save was sent.';
  assert.equal(alert(), unconfirmed);
  assert.deepEqual(lookups, ['0', '1', '1']);
  assert.doesNotMatch(alert(), /checked|did not complete/);
  await chooseOption(knownSpamType(content()), 'URL pattern');
  assert.equal(alert(), '', 'the sample warning stays with the sample form');
  assert.deepEqual(Object.keys(h.app.currentDrafts()), ['known-spam:sample'], 'switching forms is not an edit');
  const url = content().querySelector('input[data-url]');
  url.value = 'tinyurl.com/*'; await fire(url, 'input');
  await add('Add URL pattern');
  assert.deepEqual(Object.keys(h.app.currentDrafts()), ['known-spam:sample'], 'the URL add saved; the unconfirmed sample remains');
  await chooseOption(knownSpamType(content()), 'Full message sample');
  assert.equal(alert(), unconfirmed, 'the other entry\'s add keeps the sample warning');
  const edited = content().querySelector('textarea');
  edited.value = 'Join our stocks community today'; await fire(edited, 'input');
  assert.equal(alert(), '', 'editing the sample starts a new request, so the old warning goes');
});

test('known spam settings reuse exemptions and dry-run with a fixed action', async () => {
  const calls = [];
  const h = harness(async (_url, options) => {
    if (options.method === 'PUT') calls.push(JSON.parse(options.body));
    return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: [], known_spam: []});
  });
  const rule = {name:'Known spam', enabled:true, dry_run:false, params:{}, actions:[{at:1,action:'ban',delete_days:0,purge_last_hour:true}], whitelist_users:[],whitelist_roles:[],whitelist_channels:[],include_channels:[],skip_moderators:false};
  const modal = await h.app.editRule({name:'Known spam',rule_id:'known_spam',effective:rule});
  assert.match(modal.textContent,/3600 seconds/);
  assert.equal(modal.querySelector('.escalation-step'), null, 'no strike ladder');
  const dryLabel = findNode(modal,n=>n.localName === 'label' && textOf(n).includes('Dry-run (log only)'));
  await fire(findNode(dryLabel,n=>n.localName === 'input'),'change',{target:{checked:true}});
  const skipLabel = findNode(modal,n=>n.localName === 'label' && textOf(n).includes('Skip moderators'));
  await fire(findNode(skipLabel,n=>n.localName === 'input'),'change',{target:{checked:true}});
  await fire(findNode(modal,n=>n.localName === 'button' && n.textContent === 'Save'),'click');
  assert.equal(calls[0].data.dry_run,true);
  assert.equal(calls[0].data.skip_moderators,true);
  assert.equal(calls[0].data.actions[0].purge_last_hour,true);
});

test('known spam inherited globals are visible and removal is owner only', async () => {
  const h = harness();
  h.app.state.config = {rules: [], known_spam: [{id:'7',guild_id:'0',kind:'url',value:'tinyurl.com/*',note:null}]};
  const panel = h.app.tabKnownSpam(); await settle();
  const row = [...panel.querySelectorAll('tr')].find(r=>[...r.querySelectorAll('td')].some(c=>c.textContent === 'tinyurl.com/*'));
  assert.ok(row, 'the inherited global entry is listed');
  assert.match(row.textContent,/Owner only/);
  // No control of any rendering (icon with aria-label or text) may remove it.
  assert.equal(row.querySelectorAll('button').length,0);
});

test('template preview shows embed color, title and fields, then live custom description', async () => {
  const h = harness();
  const shipped = 'Message deleted\n\n**Channel:** {channel}\n**Author:** {mention}\n**Time:** `{time}`\n**Last observed text:** {content}';
  h.app.state.config = { templates: [{
    event: 'message_delete', effective: shipped, shipped,
    embed_style: {title: 'Message deleted', color: 0xff6666, action_colors: {}, removal_color: null},
  }] };
  h.app.navigate('templates');
  let embed = h.document.querySelector('.log-embed');
  assert.equal(embed.style.borderLeftColor, 'rgb(255, 102, 102)');
  assert.equal(embed.querySelector('.log-embed-title').textContent, 'Message deleted');
  assert.deepEqual([...embed.querySelectorAll('.log-embed-field > strong')].map(el => el.textContent), ['Channel', 'Author', 'Time', 'Last observed text']);
  assert.match(embed.textContent, /#general/);
  assert.match(embed.textContent, /@alice/);
  assert.equal(embed.querySelector('code').textContent, 'Nov 09, 2026 • 22:35:54 UTC');
  const input = h.document.querySelector('.template-card textarea');
  input.value = 'My custom wording: {user} {reason} <script>alert(1)</script>';
  await fire(input, 'input');
  embed = h.document.querySelector('.log-embed');
  assert.equal(embed.querySelectorAll('.log-embed-field').length, 0);
  assert.equal(embed.querySelector('.log-embed-description').textContent, 'My custom wording: Alice spam <script>alert(1)</script>');
  assert.equal(embed.querySelector('script'), null);
  assert.equal(embed.style.borderLeftColor, 'rgb(255, 102, 102)');
  input.value = '🦀'.repeat(3000);
  await fire(input, 'input');
  const description = h.document.querySelector('.log-embed-description').textContent;
  assert.equal(description.length, 4095);
  assert.ok(description.endsWith('…'));
});

test('embed preview applies dynamic action/removal accents and aggregate field limits', () => {
  const previewSource = source.slice(source.indexOf('function continuesEmojiSequence('), source.indexOf('function logPreviewText('));
  const preview = vm.runInNewContext(`${previewSource}\ntemplateEmbedPreview`);
  assert.equal(preview({embed_style: {title: 'Log event', color: 0xffb347}}, 'Unknown {constructor} {__proto__} {missing}', {}).description, 'Unknown {constructor} {__proto__} {missing}');
  const record = {
    shipped: 'Role changed\n\n**Action:** {action}',
    embed_style: {title: 'Role changed', color: 0xffb347, action_colors: {created: 0x77dd77, deleted: 0xff6666}},
  };
  assert.equal(preview(record, record.shipped, {action: 'created'}).color, 0x77dd77);
  assert.equal(preview(record, record.shipped, {action: 'deleted'}).color, 0xff6666);
  assert.equal(preview(record, record.shipped, {action: 'updated'}).color, 0xffb347);
  record.embed_style.removal_color = 0xff6666;
  assert.equal(preview(record, record.shipped, {removed: '<@&123>'}).color, 0xff6666);
  record.shipped = 'Role changed\n\n' + Array.from({length: 30}, (_, i) => `**Field ${i}:** {content}`).join('\n');
  const embed = preview(record, record.shipped, {content: '🦀'.repeat(1000)});
  const total = embed.title.length + embed.description.length + embed.fields.reduce((sum, f) => sum + f.name.length + f.value.length, 0);
  assert.ok(embed.fields.length <= 25);
  assert.ok(embed.fields.every(f => f.name.length <= 256 && f.value.length <= 1024));
  assert.ok(total <= 6000);
  assert.equal(embed.fields[0].value.length, 1023);
  assert.equal(embed.fields[0].value.at(-1), '…');
});

test('Discord preview matches the bot renderer for every template type, including emoji', () => {
  const previewSource = source.slice(source.indexOf('function continuesEmojiSequence('), source.indexOf('function logPreviewText('));
  const preview = vm.runInNewContext(`${previewSource}\ntemplateEmbedPreview`);
  // Golden cases written by the API test template_preview_cases_match_the_bot_renderer.
  const golden = JSON.parse(fs.readFileSync(new URL('../crates/api/src/web/template_preview_cases.json', import.meta.url), 'utf8'));
  const cases = golden.cases.map(c => ({...c, vars: {...golden.vars, action: c.action}}));
  const emoji = /\p{Extended_Pictographic}/u;
  let decorated = 0;
  for (const c of cases) {
    const got = preview(c.record, c.template, c.vars);
    // JSON round-trip drops the vm realm's prototypes before a strict comparison.
    const actual = JSON.parse(JSON.stringify({title: got.title, color: got.color, description: got.description, fields: got.fields.map(({name, value}) => ({name, value}))}));
    assert.deepEqual(actual, c.discord, c.name);
    if (c.template === c.record.shipped) {
      assert.ok(emoji.test(got.title.split(' ')[0]), `${c.name}: title emoji`);
      assert.ok(got.fields.every(f => emoji.test(f.name.split(' ')[0])), `${c.name}: label emoji`);
      decorated++;
    }
  }
  assert.ok(decorated >= 26, 'every shipped template type is replayed');
  const custom = cases.find(c => c.name === 'member_ban custom with emoji');
  assert.ok(preview(custom.record, custom.template, custom.vars).description.startsWith('\u{1F528} '));
  const plain = cases.find(c => c.name === 'member_ban custom without emoji');
  assert.equal(preview(plain.record, plain.template, plain.vars).description, 'Plain v-user {emoji} \u{1F528} own wording');
  // Without preview data (older API) the preview stays as before.
  const legacy = {...custom.record, preview_emoji: undefined};
  assert.equal(preview(legacy, legacy.shipped, custom.vars).title, legacy.embed_style.title);
});

test('Discord preview clipping never splits an emoji sequence', () => {
  const clipSource = source.slice(source.indexOf('function continuesEmojiSequence('), source.indexOf('function renderEmbedText('));
  const clip = vm.runInNewContext(`${clipSource}\nclipEmbedText`);
  for (const text of ['\u{1F9D1}\u200d\u2696\ufe0f Moderator', '\u2139\ufe0f Details', '\u23f1\ufe0f Timeout added', '\u{1F5D1}\ufe0f x']) {
    const lead = text.split(' ')[0];
    for (let limit = 0; limit <= text.length + 1; limit++) {
      const out = clip(text, limit);
      assert.ok(out.length <= limit, `${limit}`);
      const kept = out.replace(/…$/, '');
      assert.ok(kept === '' || kept.startsWith(lead), `${JSON.stringify(text)} ${limit}: ${JSON.stringify(out)}`);
    }
  }
  assert.equal(clip('\u{1F9D1}\u200d\u2696\ufe0f Moderator', 4), '…');
  assert.equal(clip('\u{1F980}', 1), '…');
  assert.equal(clip('abc', 3), 'abc');
});

const directoryServer = {
  guild_id: '111111111111111111',
  enrollment_id: 'enrollment-a',
  name: 'Alpha',
  icon_hash: 'hash01',
  member_count: 42,
  added_by: '222222222222222222',
  added_by_name: 'Admin Ada',
  joined_at_ns: '1790000000000000000',
  active: true,
};

async function runDirectoryPoll(h, delay) {
  const pending = [...h.timers].find(([, timer]) => timer.delay === delay);
  assert(pending, 'expected a queued directory receipt poll');
  h.timers.delete(pending[0]);
  h.advanceTime(pending[1].delay);
  await pending[1].fn();
  await settle();
}

function ownerHarness(fetchImpl) {
  const h = harness(fetchImpl);
  h.app.state.me.is_bot_owner = true;
  h.app.state.config = null;
  return h;
}

test('Bot servers is hidden from users without instance authority', () => {
  const navLabels = (h) => [...h.document.querySelectorAll('#tabs [data-tab]')].map(n => n.textContent.trim());
  const owner = ownerHarness(async () => response({ servers: [] }));
  owner.app.navigate('servers');
  assert.ok(navLabels(owner).some(label => label.includes('Bot servers')), 'owner sees the section in the Fleet hub');
  const nonOwner = harness(async () => response({ servers: [] }));
  nonOwner.app.navigate('dashboard');
  assert.equal(nonOwner.document.querySelector('#hub-nav [data-hub="fleet"]'), null, 'a user without a system admin grant never sees the Fleet hub');
  assert.ok(!navLabels(nonOwner).some(label => label.includes('Bot servers')), 'a user without a system admin grant never sees the section');
  nonOwner.app.navigate('servers');
  assert.equal(nonOwner.app.state.tab, 'dashboard');
});

test('the Server admins page is available only to the owner', async () => {
  const calls = [];
  const owner = ownerHarness(async (url, options) => {
    calls.push([url, options.method]);
    return url.endsWith('/pending') ? response({ requests: [] }) : response({ admins: [] });
  });
  owner.app.navigate('server-admins');
  await settle();
  assert.equal(owner.document.querySelector('#tabs [aria-current="page"]').textContent, 'Server admins');
  assert.match(owner.document.querySelector('#content').textContent, /No server admins/);
  assert.deepEqual(calls, [['/api/server-admins', 'POST'], ['/api/server-enrollments/pending', 'POST']]);

  const regular = harness(async (url) => { throw new Error(`unexpected fetch ${url}`); });
  regular.app.navigate('server-admins');
  assert.equal(regular.app.state.tab, 'dashboard');
  assert.equal(regular.document.querySelector('#tabs [data-tab="server-admins"]'), null);
});

test('the Server admins page uses the reviewed grant and request when updating access', async () => {
  const userId = '222222222222222222';
  const grantId = 'a'.repeat(32);
  const requestId = 'b'.repeat(32);
  const first = { guild_id: '111111111111111111', guild_name: 'Alpha', status: 'active', request_id: requestId };
  const second = { guild_id: '333333333333333333', guild_name: 'Beta', status: 'pending', request_id: 'c'.repeat(32) };
  const admin = { user_id: userId, grant_id: grantId, server_limit: 1, guilds: [first, second] };
  const unused = { user_id: '444444444444444444', grant_id: 'd'.repeat(32), server_limit: 1, guilds: [] };
  let admins = [admin, unused];
  let pending = [{ ...second, user_id: userId }];
  const changes = [];
  const h = ownerHarness(async (url, options) => {
    if (url === '/api/server-admins') return response({ admins });
    if (url === '/api/server-enrollments/pending') return response({ requests: pending });
    const body = JSON.parse(options.body);
    changes.push([url, options.method, body]);
    if (url.endsWith('/approve')) {
      pending = [];
      second.status = 'active';
      unused.server_limit = 5;
    } else if (options.method === 'PUT') admin.server_limit = body.server_limit;
    else if (url.includes('/servers/')) admin.guilds = [second];
    else admins = [unused];
    return response(null);
  });
  h.app.navigate('server-admins');
  await settle();
  const content = () => h.document.querySelector('#content');
  const row = () => Array.from(content().querySelectorAll('tbody tr')).find(node => node.textContent.includes(userId));
  assert.match(row().textContent, /Alpha.*Active.*Beta.*Pending approval/);
  assert.match(content().textContent, /444444444444444444No servers/);
  const limit = row().querySelector('input[type="number"]');
  const submit = row().querySelector('[type="submit"]');
  assert.ok(submit.disabled);
  limit.value = '-1';
  await fire(limit, 'input');
  assert.ok(submit.disabled, 'negative limits cannot be submitted');
  limit.value = '0';
  await fire(limit, 'input');
  assert.ok(!submit.disabled, 'the owner can pause new requests with a zero limit');
  limit.value = '3';
  await fire(limit, 'input');
  assert.ok(!submit.disabled);
  await fire(Array.from(content().querySelectorAll('button')).find(node => node.textContent === 'Approve'), 'click');
  assert.equal(row().querySelector('input').value, '3', 'approval refresh preserves the unsaved limit');
  assert.equal(content().querySelector(`[aria-label="Enrollment limit for ${unused.user_id}"]`).value, '5',
    'a clean row follows the latest saved limit');
  await fire(row().querySelector('form'), 'submit');
  assert.equal(row().querySelector('input').value, '3');
  assert.ok(row().querySelector('[type="submit"]').disabled, 'a successful save clears the draft');
  const refresh = () => fire(Array.from(content().querySelectorAll('button')).find(node => node.textContent === 'Refresh'), 'click');
  const editedLimit = row().querySelector('input');
  editedLimit.value = '04';
  await fire(editedLimit, 'input');
  admin.server_limit = 4;
  await refresh();
  assert.ok(row().querySelector('[type="submit"]').disabled, 'the saved limit now agrees with the draft');
  admin.server_limit = 5;
  await refresh();
  assert.equal(row().querySelector('input').value, '5', 'a confirmed draft no longer overrides a later saved limit');
  assert.ok(row().querySelector('[type="submit"]').disabled, 'the later limit does not revive a draft');
  await fire(row().querySelector('[aria-label="Revoke access to Alpha"]'), 'click');
  assert.doesNotMatch(row().textContent, /Alpha/);
  await fire(Array.from(row().querySelectorAll('button')).find(node => node.textContent === 'Revoke grant'), 'click');
  assert.equal(row(), undefined);
  assert.match(content().textContent, /444444444444444444/);
  assert.deepEqual(changes, [
    [`/api/server-enrollments/${second.guild_id}/approve`, 'POST', { request_id: second.request_id }],
    [`/api/server-admins/${userId}`, 'PUT', { grant_id: grantId, server_limit: 3 }],
    [`/api/server-admins/${userId}/servers/${first.guild_id}`, 'DELETE', { grant_id: grantId, request_id: requestId }],
    [`/api/server-admins/${userId}`, 'DELETE', { grant_id: grantId }],
  ]);
});

test('Bot servers directory renders server facts without guild-scoped reads', async () => {
  const calls = [];
  const h = ownerHarness(async url => {
    calls.push(url);
    if (url.endsWith('/api/owner-servers')) return response({ servers: [directoryServer, { ...directoryServer, guild_id: '333333333333333333', name: null, icon_hash: null, member_count: null, added_by: null, added_by_name: null, active: false }] });
    throw new Error(`unexpected fetch ${url}`);
  });
  const panel = h.app.TabOwnerServers();
  await settle();
  const text = textOf(panel);
  assert.match(text, /Every server the bot is in or has left, who added it and when\./);
  assertShortHelp(panel, 'Bot servers');
  assert.match(text, /Alpha/);
  assert.match(text, /111111111111111111/);
  assert.match(text, /Admin Ada \(222222222222222222\)/);
  assert.match(text, /Unknown server/);
  assert.match(text, /Departed/);
  assert.match(text, /Active/);
  assert.ok(calls.every(url => url.endsWith('/api/owner-servers')), 'the directory never reads guild-scoped routes');
});

test('Bot servers offers repeat enrollment and refresh discovers the joined server', async () => {
  const installUrl = 'https://discord.com/oauth2/authorize?client_id=123456789012345678&scope=bot%20applications.commands&integration_type=0&permissions=1099645922438';
  let servers = [directoryServer];
  const h = ownerHarness(async (url, options) => {
    assert.match(url, /\/api\/owner-servers$/);
    assert.equal(options.method, 'POST');
    return response({ servers });
  });
  h.app.state.me.install_url = installUrl;
  const panel = h.app.TabOwnerServers();
  await settle();
  const addServer = () => findNode(panel, n => n.localName === 'a' && n.textContent === 'Add server');
  assert.equal(addServer()?.getAttribute('href'), installUrl);
  assert.equal(addServer().target, '_blank');
  assert.ok(addServer().relList.contains('noopener'));
  assert.doesNotMatch(textOf(panel), /New Server/);

  servers = [...servers, { ...directoryServer, guild_id: '333333333333333333', name: 'New Server' }];
  await fire(findNode(panel, n => n.localName === 'button' && n.textContent === 'Refresh'), 'click');
  assert.match(textOf(panel), /New Server/);
  assert.match(textOf(panel), /Alpha/);
  assert.equal(addServer()?.getAttribute('href'), installUrl);
});

test('Bot servers can start enrollment when the directory read fails on first load', async () => {
  const installUrl = 'https://discord.com/oauth2/authorize?client_id=123456789012345678&scope=bot%20applications.commands&integration_type=0&permissions=1099645922438';
  const h = ownerHarness(async () => ({
    ok: false,
    status: 503,
    headers: { get: () => null },
    text: async () => JSON.stringify({ error: 'directory unavailable' }),
  }));
  h.app.state.me.install_url = installUrl;
  const panel = h.app.TabOwnerServers();
  await settle();
  assert.match(textOf(panel), /Could not load the directory: directory unavailable/);
  const addServer = findNode(panel, n => n.localName === 'a' && n.textContent === 'Add server');
  assert.equal(addServer?.getAttribute('href'), installUrl);
});

test('Bot servers removal queues the leave action and follows its receipt to departure', async () => {
  const calls = [];
  let directory = { servers: [{ ...directoryServer }] };
  const h = ownerHarness(async url => {
    calls.push(url);
    if (url.endsWith('/api/owner-servers')) return response(directory);
    if (url.endsWith('/api/owner-servers/111111111111111111/leave')) {
      directory = { servers: [{ ...directoryServer, active: false }] };
      return response({ id: 'job-1', guild_id: '111111111111111111', actor_id: '123456789012345678', state: 'pending', outcome: null });
    }
    if (url.endsWith('/api/owner-servers/111111111111111111/actions/job-1')) return response({ id: 'job-1', guild_id: '111111111111111111', actor_id: '123456789012345678', state: 'succeeded', outcome: 'left_guild' });
    throw new Error(`unexpected fetch ${url}`);
  });
  const panel = h.app.TabOwnerServers();
  await settle();
  const remove = findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === 'Remove');
  assert(remove, 'an active server offers removal');
  await fire(remove, 'click', {});
  await settle();
  const leave = calls.filter(url => url.endsWith('/api/owner-servers/111111111111111111/leave'));
  assert.equal(leave.length, 1, 'removal queues exactly one durable action');
  await runDirectoryPoll(h, 1000);
  assert.match(textOf(panel), /Departed/, 'the directory reflects the departure after the receipt');
});

test('Bot servers removal refuses to continue without confirmation', async () => {
  const calls = [];
  const h = harness(async url => {
    calls.push(url);
    if (url.endsWith('/api/owner-servers')) return response({ servers: [{ ...directoryServer }] });
    throw new Error(`unexpected fetch ${url}`);
  }, new Map(), new Map(), () => false);
  h.app.state.me.is_bot_owner = true;
  h.app.state.config = null;
  const panel = h.app.TabOwnerServers();
  await settle();
  const remove = findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === 'Remove');
  await fire(remove, 'click', {});
  await settle();
  assert.equal(calls.filter(url => url.endsWith('/leave')).length, 0, 'no departure is queued without confirmation');
});

test('Bot servers removal keeps its request identity across a lost admission response and a reload', async () => {
  const session = new Map();
  const bodies = [], enrollments = [];
  const job = { id: 'job-1', guild_id: '111111111111111111', actor_id: '123456789012345678', state: 'pending', outcome: null };
  let admitted = false;
  const fetchImpl = async (url, opts) => {
    if (url.endsWith('/api/owner-servers')) return response({ servers: [{ ...directoryServer }] });
    if (url.endsWith('/api/owner-servers/111111111111111111/leave')) {
      bodies.push(JSON.parse(opts.body));
      enrollments.push(opts.headers['x-jmodguard-enrollment']);
      // The first request reaches the server but its response is lost.
      if (!admitted) { admitted = true; throw new TypeError('Failed to fetch'); }
      return response(job);
    }
    if (url.endsWith('/api/owner-servers/111111111111111111/actions/job-1')) return response({ ...job, state: 'succeeded', outcome: 'left_guild' });
    throw new Error(`unexpected fetch ${url}`);
  };
  const first = harness(fetchImpl, new Map(), session);
  first.app.state.me.is_bot_owner = true;
  first.app.state.config = null;
  const panel = first.app.TabOwnerServers();
  await settle();
  await fire(findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === 'Remove'), 'click', {});
  await settle();
  assert.equal(bodies.length, 1);
  assert.equal([...session.keys()].filter(key => key.includes(':owner-leave:')).length, 1, 'the identity is saved before the first submission');

  // A reload mounts a fresh app over the same browser session; the next click
  // resubmits the original identity so the server recovers its receipt.
  const second = harness(fetchImpl, new Map(), session);
  second.app.state.me.is_bot_owner = true;
  second.app.state.config = null;
  const reloaded = second.app.TabOwnerServers();
  await settle();
  await fire(findNode(reloaded, n => n.localName === 'button' && n.getAttribute('aria-label') === 'Remove'), 'click', {});
  await settle();
  assert.equal(bodies.length, 2);
  assert.equal(bodies[1].request_id, bodies[0].request_id, 'a retry never invents a second departure');
  assert.deepEqual(enrollments, ['enrollment-a', 'enrollment-a'], 'every attempt carries the membership the owner reviewed');

  // Once the receipt reaches a final outcome the saved identity is released,
  // so a later removal starts a new request.
  await runDirectoryPoll(second, 1000);
  assert.equal([...session.keys()].filter(key => key.includes(':owner-leave:')).length, 0);
});

test('Bot servers removal releases a request identity the server refuses for good', async () => {
  const session = new Map();
  const bodies = [];
  const h = harness(async (url, opts) => {
    if (url.endsWith('/api/owner-servers')) return response({ servers: [{ ...directoryServer }] });
    if (url.endsWith('/leave')) {
      bodies.push(JSON.parse(opts.body));
      return { ok: false, status: 409, headers: { get: () => null }, text: async () => JSON.stringify({ error: 'Server membership changed.', code: 'action_enrollment_changed' }) };
    }
    throw new Error(`unexpected fetch ${url}`);
  }, new Map(), session);
  h.app.state.me.is_bot_owner = true;
  h.app.state.config = null;
  const panel = h.app.TabOwnerServers();
  await settle();
  const click = () => fire(findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === 'Remove'), 'click', {});
  await click();
  await settle();
  assert.equal([...session.keys()].filter(key => key.includes(':owner-leave:')).length, 0);
  await click();
  await settle();
  assert.equal(bodies.length, 2);
  assert.notEqual(bodies[1].request_id, bodies[0].request_id, 'a refused identity is never reused');
});

test('dashboard role access hides settings tabs and keeps reads in place', async () => {
  const h = harness(async () => response({}));
  h.app.state.guilds[0].access = 'dashboard';
  h.app.state.guilds[0].can_ban_members = false;
  h.app.state.config = null;
  h.app.navigate('rules');
  assert.equal(h.app.state.tab, 'dashboard');
  h.app.navigate('cases');
  assert.equal(h.app.state.tab, 'cases');
  assert.equal(h.document.querySelector('[data-tab="rules"]'), null);
  assert.equal(h.document.querySelector('[data-tab="settings"]'), null);
  assert.ok(h.document.querySelector('[data-tab="members"]'));
  assert.equal(h.document.querySelector('#workspace-status').textContent, 'Read-only access');
  const guildId = h.app.state.guilds[0].id;
  h.storage.set(h.app.workspaceKey(), JSON.stringify({ guildId, tab: 'settings' }));
  h.location.search = `?tab=settings&guild=${guildId}`;
  h.app.restoreWorkspace();
  assert.equal(h.app.state.tab, 'dashboard');
  assert.equal(h.location.search, `?tab=dashboard&guild=${guildId}`);
});

test('workspace access and preview profiles match navigation and available controls', async () => {
  const dashboard = ['dashboard', 'analytics', 'cases', 'bans', 'members', 'actions', 'events'];
  const settings = [...dashboard, 'rules', 'badwords', 'known-spam', 'known-bad-images', 'settings', 'logchannels', 'commands', 'templates'];
  const banControls = ['ban', 'edit reason', 'unban', 'cancel ban', 'cancel unban'];
  const settingsEdits = ['custom rule', 'add words', 'add spam', 'add image', 'template save', 'log routing'];
  const previewStatus = 'Preview — changes disabled';
  const cfg = {
    enrollment_id: 'membership', settings: { prefix: '!', bot_name: 'Guard' }, global_settings: { prefix: '!' },
    rules: [], commands: [], badwords: [],
    log_channels: [{ event: 'member_join', effective: '0' }],
    templates: [{ event: 'member_join', effective: 'Welcome {user}' }],
  };
  for (const [label, access, profile, expectedStatus, expectedNav, expectedControls] of [
    ['no servers', null, null, '', [], []],
    ['missing access', undefined, null, '', [], []],
    ['unknown access', 'unrecognized', null, '', [], []],
    ['dashboard', 'dashboard', null, 'Read-only access', dashboard, []],
    ['dashboard with Ban Members', 'dashboard', null, 'Dashboard access', dashboard, banControls],
    ['settings', 'settings', null, 'Changes saved with each action', settings, ['protection', 'settings save', ...settingsEdits]],
    ['Discord admin', 'manage', null, 'Changes saved with each action', settings, ['protection', ...banControls, 'settings save', 'access roles', 'case removal', 'copy', 'custom command', ...settingsEdits]],
    ['manage only', 'manage', null, 'Changes saved with each action', settings, ['protection', 'settings save', 'access roles', 'copy', 'custom command', ...settingsEdits]],
    ['member preview', null, 'member', previewStatus, [], []],
    ['moderator preview', 'dashboard', 'moderator', previewStatus, dashboard, []],
    ['settings preview', 'settings', 'settings', previewStatus, settings, ['protection']],
    ['administrator preview', 'manage', 'administrator', previewStatus, settings, ['protection', 'access roles']],
  ]) {
    const guilds = access === null ? [] : [{
      id: '10', name: 'First', access, manage: access === 'manage',
      can_ban_members: ['Discord admin', 'dashboard with Ban Members', 'missing access'].includes(label) || profile === 'administrator',
      can_delete_cases: label === 'Discord admin' || profile === 'administrator',
    }];
    const calls = [];
    const h = harness(async (url, options) => {
      calls.push(url);
      if (profile) assert.equal(options.headers['x-jmodguard-preview'], 'fixture-preview', label);
      if (url.endsWith('/api/me')) return response({
        user: { id: '42' }, guilds, is_bot_owner: false, preview: profile ? { profile, guild_id: '10' } : null,
      });
      if (url.endsWith('/config')) return response(cfg);
      if (url.includes('/bans?')) return response(banRows());
      if (url.endsWith('/actions')) return response([
        { ...queuedAction(), id: 'ban-job', action: { kind: 'ban', user_id: '42' } },
        { ...queuedAction(), id: 'unban-job' },
        { ...queuedAction('running'), id: 'log-job', action: { kind: 'set_log_channel', event: 'member_join' } },
      ]);
      if (/\/(access-roles|case-delete-roles)$/.test(url)) return response({ roles: [], revision: 'r1' });
      return response({});
    });
    h.location.search = expectedNav.length ? '' : '?list=bans&guild=10&status=active';
    if (profile) {
      h.location.hash = '#preview=fixture-preview';
      h.app.capturePreviewToken();
    }
    await h.app.init();
    await settle();
    assert.equal(h.nodes.get('#workspace-status').textContent, expectedStatus, label);
    const collectNavTabs = () => {
      const seen = [];
      const hubButtons = [...h.document.querySelectorAll('#hub-nav [data-hub]')];
      for (const hubBtn of hubButtons) {
        if (hubBtn.dataset.tab) seen.push(hubBtn.dataset.tab);
        else {
          h.app.navigate(hubBtn.dataset.hub === 'analytics' ? 'analytics' : hubBtn.dataset.hub === 'config' ? 'rules' : 'events');
          for (const item of h.document.querySelectorAll('#tabs [data-tab]')) seen.push(item.dataset.tab);
        }
      }
      if (expectedNav.length) h.app.navigate('dashboard');
      return seen;
    };
    assert.deepEqual(collectNavTabs().sort(), [...expectedNav].sort(), label);
    assert.equal(Boolean(h.document.querySelector('#hub-nav')), !!expectedNav.length, label);
    assert.equal(Boolean(h.nodes.get('#guild-select')), !!guilds.length, label);
    assert.ok(h.nodes.get('#logout-btn'), label);
    assert.equal(h.nodes.get('#owner-tools a'), null, label);
    assert.doesNotMatch(h.document.body.textContent, /View as…|OWNER ADMINISTRATION/, label);
    if (!expectedNav.length) {
      assert.match(h.nodes.get('#content').textContent, /You don't have access to any servers using jModGuard/, label);
      assert.equal(h.location.search, '', label);
      assert.deepEqual(calls, ['/api/me'], label);
    }
    const controls = [];
    const has = (selector) => h.nodes.get(selector);
    const button = (name) => [...h.document.querySelectorAll('#content button')].some(n => n.textContent === name);
    if (button('Review protection')) controls.push('protection');
    h.app.navigate('bans');
    await settle();
    if (button('Ban user')) controls.push('ban');
    if (has('#content [aria-label="Edit reason"]')) controls.push('edit reason');
    if (has('#content [aria-label^="Unban "]')) controls.push('unban');
    h.app.navigate('actions');
    await settle();
    const cancels = [...h.document.querySelectorAll('#content [aria-label="Cancel"]')];
    for (const [kind, text] of [['ban', 'Ban 42'], ['unban', 'Unban 99']]) {
      if (cancels.some(cancel => cancel.closest('tr').textContent.includes(text))) controls.push(`cancel ${kind}`);
    }
    if (access === 'dashboard') assert.equal(has('#content [aria-label="Force cancel"]'), null, label);
    h.app.navigate('settings');
    await settle();
    if (button('Save')) controls.push('settings save');
    if (h.nodes.get('#content').textContent.includes('Web UI access by role')) controls.push('access roles');
    if (button('Save case-removal roles')) controls.push('case removal');
    if (button('Copy')) controls.push('copy');
    h.app.navigate('commands');
    if (button('+ New custom command')) controls.push('custom command');
    for (const [tab, name, control] of [
      ['rules', 'Add custom rule', 'custom rule'],
      ['badwords', 'Add words', 'add words'],
      ['known-spam', 'Add sample', 'add spam'],
      ['known-bad-images', 'Add hash', 'add image'],
      ['templates', 'Save', 'template save'],
      ['logchannels', 'Set', 'log routing'],
    ]) {
      h.app.navigate(tab);
      if (tab === 'badwords' ? has('#content .list-add') : button(name)) controls.push(control);
    }
    assert.deepEqual(controls, expectedControls, label);
    if (label === 'Discord admin' || profile === 'administrator') {
      for (const tab of ['servers', 'server-admins', 'resources', 'usage', 'platform-analytics']) {
        h.app.navigate(tab);
        assert.equal(h.app.state.tab, 'dashboard', label);
      }
      assert.ok(!calls.some(url => /\/api\/(owner|database-usage|platform|preview|updates)/.test(url)), label);
    }
  }
});

test('configured bot owner can open the fleet workspace without a server selection', async () => {
  const calls = [];
  const h = harness(async (url) => {
    calls.push(url);
    return response(url.endsWith('/api/me')
      ? { user: { id: '42' }, is_bot_owner: true, guilds: [] }
      : { servers: [] });
  });
  await h.app.init();
  await settle();
  assert.deepEqual([...h.document.querySelectorAll('#hub-nav [data-hub]')].map(n => n.dataset.hub), ['analytics', 'fleet']);
  assert.deepEqual([...h.document.querySelectorAll('#tabs [data-tab]')].map(n => n.dataset.tab),
    ['platform-analytics', 'resources', 'usage']);
  assert.equal(h.nodes.get('#guild-select'), null);
  assert.ok(h.nodes.get('#owner-tools a'));
  assert.deepEqual(calls, ['/api/me']);
  h.app.navigate('servers');
  assert.deepEqual([...h.document.querySelectorAll('#tabs [data-tab]')].map(n => n.dataset.tab),
    ['servers', 'system-log-channels', 'server-admins', 'owner-deletions', 'system-admins']);
  await settle();
  assert.deepEqual(calls, ['/api/me', '/api/owner-servers']);
});

test('a list link for an inaccessible server falls back to Dashboard on an accessible server', async () => {
  const h = harness(async (url) => response(url.endsWith('/api/me')
    ? { user: { id: '42' }, guilds: [{ id: '20', name: 'Second', access: 'dashboard' }] }
    : { enrollment_id: 'membership', rules: [], commands: [] }));
  h.location.search = `?list=cases&guild=10&sort=date&case=${CASE_ID}`;
  await h.app.init();
  assert.equal(h.app.state.guildId, '20');
  assert.equal(h.app.state.tab, 'dashboard');
  assert.equal(h.location.search, '?tab=dashboard&guild=20');
});

test('settings role access omits Manage Server cards from Settings', async () => {
  const calls = [];
  const cfg = { settings: { prefix: '!', bot_name: 'Guard' }, settings_override: {}, global_settings: { prefix: '/' } };
  const h = harness(async (url, options) => {
    calls.push({ url, method: options.method });
    return response(cfg);
  });
  h.app.state.guilds[0].access = 'settings';
  h.app.state.config = cfg;
  h.app.state.tab = 'settings';
  h.app.tabSettings();
  await settle();
  const text = h.document.querySelector('.test-panel').textContent;
  assert.match(text, /This server/);
  assert.doesNotMatch(text, /Copy configuration|Web UI access by role|Case removal/);
  assert.equal(calls.filter((c) => /access-roles|case-delete-roles/.test(c.url)).length, 0);
});

test('access-role saves send string role IDs, levels and the loaded revision', async () => {
  const calls = [];
  const cfg = { settings: { prefix: '!', bot_name: 'Guard' }, settings_override: {}, global_settings: { prefix: '/' } };
  const h = harness(async (url, options) => {
    const body = options.body ? JSON.parse(options.body) : null;
    calls.push({ url, method: options.method, body });
    if (url.endsWith('/access-roles?include_case_delete_roles=true') && options.method === 'POST') {
      return response({ roles: [{ role_id: '111111111111111111', level: 'dashboard' }], case_delete_roles: [], revision: 'revision-1', ttl_secs: 240 });
    }
    if (url.endsWith('/access-roles') && options.method === 'PUT') {
      return response({ revision: 'revision-2', roles: body.roles });
    }
    return response(cfg);
  });
  h.app.state.config = cfg;
  h.app.state.tab = 'settings';
  h.app.tabSettings();
  await settle();
  const panel = h.document.querySelector('.test-panel');
  assert.equal(panel.querySelector('.access-role-row option[value="dashboard"]').textContent, 'Dashboard');
  assert.match(panel.textContent, /Discord’s Ban Members permission allows ban actions at either access level/);
  assert.match(panel.textContent, /Removing case records requires server ownership or both Manage Server and Administrator permissions\./);
  assert.doesNotMatch(panel.textContent, /case removal[^.]*need Manage Server/);
  assert.match(panel.textContent, /stops working as soon as the bot sees the change, and within 4 minutes at most/);
  const add = h.elements.find((n) => n.localName === 'button' && n.textContent === 'Add role');
  await fire(add, 'click', {});
  const inputs = h.elements.filter((n) => n.localName === 'input' && /Discord role/.test(n.getAttribute('placeholder') || ''));
  assert.equal(inputs.length, 2);
  assert.equal(inputs[0].value, '111111111111111111');
  inputs[1].value = '<@&222222222222222222>';
  await fire(inputs[1], 'input');
  const levels = h.elements.filter((n) => n.localName === 'select' && n.closest('.access-role-row'));
  levels[1].value = 'settings';
  await fire(levels[1], 'change');
  const save = h.elements.find((n) => n.localName === 'button' && n.textContent === 'Save access roles');
  await fire(save, 'click', {});
  const puts = calls.filter((c) => c.method === 'PUT' && c.url.endsWith('/access-roles'));
  assert.equal(puts.length, 1);
  assert.deepEqual(puts[0].body, {
    roles: [
      { role_id: '111111111111111111', level: 'dashboard' },
      { role_id: '222222222222222222', level: 'settings' },
    ],
    revision: 'revision-1',
  });
  assert.equal(puts[0].url, '/api/guilds/987654321098765432/access-roles');
});

test('settings role access shows commands without edit controls', async () => {
  const cfg = {
    settings: { prefix: '!', bot_name: 'Guard' }, settings_override: {}, global_settings: { prefix: '/' },
    commands: [{ name: 'ping', scope: 'guild', effective: { name: 'ping', category: 'util', description: 'Ping', permission: 'everyone', enabled: true } }],
  };
  const h = harness(async () => response(cfg));
  h.app.state.guilds[0].access = 'settings';
  h.app.state.config = cfg;
  h.app.navigate('commands');
  await settle();
  const text = h.document.querySelector('#content').textContent;
  assert.match(text, /ping/);
  assert.match(text, /Editing commands needs Manage Server: allowed roles change who can use a command/);
  const buttons = Array.from(h.document.querySelectorAll('#content button')).map((b) => b.getAttribute('aria-label') || b.textContent);
  assert.ok(!buttons.includes('Edit'), buttons.join(','));
  assert.ok(!buttons.includes('+ New custom command'), buttons.join(','));
});

test('Settings loads both role cards once and saves independent drafts with the shared revision', async () => {
  const calls = [];
  let revision = 1;
  const cfg = { enrollment_id: 'page-membership', settings: { prefix: '!', bot_name: 'Guard' }, settings_override: {}, global_settings: { prefix: '/' } };
  const h = harness(async (url, options) => {
    const body = options.body ? JSON.parse(options.body) : null;
    calls.push({ url, method: options.method, body, enrollment: options.headers['x-jmodguard-enrollment'] });
    if (url.endsWith('/access-roles?include_case_delete_roles=true') && options.method === 'POST') {
      return response({ roles: [], case_delete_roles: ['777'], revision: `revision-${revision}`, ttl_secs: 30 });
    }
    if (url.endsWith('/access-roles') && options.method === 'POST') return response({ roles: [], revision: `revision-${revision}`, ttl_secs: 30 });
    if (url.endsWith('/case-delete-roles') && options.method === 'POST') return response({ roles: ['777'], revision: `revision-${revision}` });
    if (options.method === 'PUT' && /\/(access-roles|case-delete-roles)$/.test(url)) {
      revision += 1;
      return response({ revision: `revision-${revision}` });
    }
    return response(cfg);
  });
  h.app.state.guilds[1].access = 'settings';
  h.app.state.config = cfg;
  h.app.state.tab = 'settings';
  h.app.tabSettings();
  await settle();
  const roleReads = calls.filter(c => c.method === 'POST' && /\/(?:access-roles|case-delete-roles)(?:\?|$)/.test(c.url));
  assert.equal(roleReads.length, 1, 'mount Settings with one role-settings read');
  assert.equal(roleReads[0].url, '/api/guilds/987654321098765432/access-roles?include_case_delete_roles=true');
  assert.equal(roleReads[0].enrollment, 'page-membership');
  const sources = h.elements.filter((n) => n.localName === 'option').map((n) => n.textContent);
  assert.ok(!sources.includes('Second'), 'a role-only server cannot be a copy source');
  const caseInput = h.elements.find(n => n.localName === 'input' && /comma-separated/.test(n.getAttribute('placeholder') || ''));
  assert.equal(caseInput.value, '777');
  caseInput.value = '778';
  await fire(caseInput, 'input');
  await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Add role'), 'click', {});
  const accessInput = h.elements.find(n => n.localName === 'input' && n.closest('.access-role-row'));
  accessInput.value = '555';
  await fire(accessInput, 'input');
  await fire(h.elements.find((n) => n.localName === 'button' && n.textContent === 'Save access roles'), 'click', {});
  assert.equal(caseInput.value, '778');
  assert.deepEqual(Object.keys(h.app.currentDrafts()), ['settings:roles']);
  await fire(h.elements.find((n) => n.localName === 'button' && n.textContent === 'Save case-removal roles'), 'click', {});
  const puts = calls.filter((c) => c.method === 'PUT');
  assert.deepEqual(puts.map((c) => c.body.revision), ['revision-1', 'revision-2']);
  assert.deepEqual(puts.map((c) => c.body.roles), [[{ role_id: '555', level: 'dashboard' }], ['778']]);
  assert.equal(h.app.isDirty(), false);
});

test('access-role drafts survive another Settings save including empty mappings', async () => {
  for (const removeAll of [false, true]) {
    const cfg = { enrollment_id: 'membership', settings: { prefix: '!', bot_name: 'Guard' }, settings_override: {}, global_settings: { prefix: '/' } };
    const calls = [];
    const h = harness(async (url, options) => {
      const body = options.body ? JSON.parse(options.body) : null;
      calls.push({ url, method: options.method, body });
      if (url.endsWith('/access-roles?include_case_delete_roles=true') && options.method === 'POST') return response({ roles: [{ role_id: '111111111111111111', level: 'dashboard' }], case_delete_roles: [], revision: 'r1' });
      if (url.endsWith('/access-roles') && options.method === 'PUT') return response({ roles: body.roles, revision: 'r2' });
      if (url.endsWith('/settings') && options.method === 'PUT') {
        cfg.settings.prefix = body.prefix;
        return response({ ok: true, config_patch: { kind: 'settings', scope: 'guild', settings: cfg.settings, prefix_present: true, prefix: body.prefix } });
      }
      return response(cfg);
    });
    h.app.state.config = cfg;
    h.app.state.tab = 'settings';
    h.app.renderTab();
    await settle();
    const rows = () => Array.from(h.document.querySelectorAll('.access-role-row'));
    if (removeAll) {
      await fire(rows()[0].querySelector('button'), 'click');
    } else {
      const input = rows()[0].querySelector('input');
      input.value = '222222222222222222'; await fire(input, 'input');
      const level = rows()[0].querySelector('select');
      level.value = 'settings'; await fire(level, 'change');
      await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Add role'), 'click');
      const added = rows()[1].querySelector('input');
      added.value = '333333333333333333'; await fire(added, 'input');
    }
    assert.equal(h.app.isDirty(), true, 'all mapping edits mark the shared draft dirty');
    const prefix = h.elements.find(n => n.localName === 'input' && n.value === '!');
    prefix.value = '?'; await fire(prefix, 'input');
    await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Save'), 'click');
    assert.deepEqual(rows().map(row => [row.querySelector('input').value, row.querySelector('select').value]), removeAll ? [] : [
      ['222222222222222222', 'settings'], ['333333333333333333', 'dashboard'],
    ]);
    assert.equal(h.app.isDirty(), true, 'unrelated save retains mapping dirty state');
    await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Save access roles'), 'click');
    const saved = calls.find(c => c.method === 'PUT' && c.url.endsWith('/access-roles'));
    assert.deepEqual(saved.body.roles, removeAll ? [] : [
      { role_id: '222222222222222222', level: 'settings' }, { role_id: '333333333333333333', level: 'dashboard' },
    ]);
    assert.equal(h.app.isDirty(), false, 'acknowledged mapping save clears its own draft');
  }
});

test('log action cancel controls match dashboard and settings access', async () => {
  for (const access of ['dashboard', 'settings', 'manage']) {
    const jobs = ['pending', 'claimed', 'running', 'uncertain'].map((state, index) => ({ ...queuedAction(state), id: `log-${index}`, action: { kind: 'set_log_channel', event: 'member_join', channel_id: '1' } }));
    const h = harness(async () => response(jobs));
    h.app.state.guilds[0].access = access;
    h.app.state.config = { enrollment_id: 'membership' };
    h.app.tabActions(); await settle();
    const cancel = h.elements.filter(n => n.localName === 'button' && /^(Force cancel|Cancel)$/.test(n.getAttribute('aria-label')));
    assert.equal(cancel.length, access === 'dashboard' ? 0 : 4, access);
  }
});

test('incomplete server discovery offers retry and recovers the server list', async () => {
  let attempts = 0;
  const guild = { id: '987654321098765432', name: 'First', access: 'dashboard' };
  const cfg = { enrollment_id: 'membership', settings: { prefix: '!' }, rules: [], commands: [], log_channels: [], badwords: [] };
  const h = harness(async (url) => {
    if (url.endsWith('/api/me')) {
      attempts++;
      return response({ user: { id: '123456789012345678' }, guilds: attempts === 1 ? [] : [guild], role_discovery_incomplete: attempts < 3 });
    }
    if (url.endsWith('/config')) return response(cfg);
    return response({});
  });
  await h.app.init(); h.app.renderTab(); await settle();
  assert.equal(h.app.state.me.user.id, '123456789012345678');
  assert.match(h.document.querySelector('#content').textContent, /Server discovery incomplete/);
  assert.doesNotMatch(h.document.querySelector('#content').textContent, /No servers to manage yet/);
  const retry = () => Array.from(h.document.querySelectorAll('button')).find(n => n.textContent === 'Retry server discovery');
  await fire(retry(), 'click');
  assert.equal(attempts, 2);
  assert.equal(h.app.state.guildId, guild.id);
  assert.ok(h.document.body.textContent.includes('Some server access checks could not finish'));
  assert.ok(retry());
  await fire(retry(), 'click');
  assert.equal(attempts, 3);
  assert.equal(h.app.state.guildId, guild.id);
  assert.equal(h.document.querySelector('#guild-select .server-picker-name').textContent, guild.name);
  assert.ok(!h.document.body.textContent.includes('Some server access checks could not finish'));
  assert.equal(retry(), undefined);
});

test('access-role fields stay locked until a delayed save acknowledgement settles', async () => {
  const cfg = { settings: { prefix: '!', bot_name: 'Guard' }, settings_override: {}, global_settings: { prefix: '/' } };
  let acknowledge;
  let submitted;
  const h = harness(async (url, options) => {
    if (url.endsWith('/access-roles?include_case_delete_roles=true') && options.method === 'POST') return response({ roles: [{ role_id: '111111111111111111', level: 'dashboard' }], case_delete_roles: [], revision: 'r1' });
    if (url.endsWith('/access-roles') && options.method === 'PUT') {
      submitted = JSON.parse(options.body);
      return new Promise(resolve => { acknowledge = () => resolve(response({ roles: submitted.roles, revision: 'r2' })); });
    }
    return response(cfg);
  });
  h.app.state.config = cfg;
  h.app.state.tab = 'settings';
  h.app.renderTab(); await settle();
  const role = () => h.document.querySelector('.access-role-row input');
  const level = () => h.document.querySelector('.access-role-row select');
  role().value = '222222222222222222'; await fire(role(), 'input');
  level().value = 'settings'; await fire(level(), 'change');
  assert.equal(h.app.isDirty(), true);
  await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Save access roles'), 'click');
  try {
    assert.equal(h.app.isBusy(), true);
    assert.equal(role().disabled, true, 'a newer role ID must not be editable while the old mapping is saving');
    assert.equal(level().disabled, true, 'a newer access level must not be editable while the old mapping is saving');
    assert.deepEqual(submitted.roles, [{ role_id: '222222222222222222', level: 'settings' }]);
  } finally {
    acknowledge(); await settle();
  }
  assert.equal(h.app.isBusy(), false);
  assert.equal(role().disabled, false);
  assert.equal(level().disabled, false);
  assert.equal(role().value, '222222222222222222');
  assert.equal(level().value, 'settings');
  assert.equal(h.app.isDirty(), false, 'only the acknowledged mapping remains');
});

// #588: one shared SVG icon set, one fixed color per meaning, on every row/record action
// and navigation item. The colors themselves are contrast-tested in frontend-contrast-test.mjs.
const iconSet = vm.runInContext(`${iconsSource}\n({ ICON_PATHS, ICON_INTENTS, ACTION_ICONS, NAV_ICONS, DASHBOARD_ICONS })`, vm.createContext({ React }));
const iconAction = (root, label) => findNode(root, n => n.localName === 'button' && n.getAttribute('aria-label') === label);
function assertIconAction(button, action, label) {
  assert.ok(button, `missing ${label} action`);
  const expected = iconSet.ACTION_ICONS[action];
  assert.ok(button.classList.contains('mantine-ActionIcon-root'), `${label} is a compact icon button`);
  assert.equal(button.getAttribute('aria-label'), label, `${label} keeps its accessible name`);
  assert.equal(button.getAttribute('title'), label, `${label} keeps its hover tooltip`);
  assert.equal(button.textContent.trim(), '', `${label} shows an icon, not text`);
  const svg = button.querySelector('svg');
  assert.equal(svg?.getAttribute('aria-hidden'), 'true', `${label} icon is decorative`);
  assert.equal(svg.getAttribute('data-icon'), expected.icon, `${label} icon`);
  assert.ok(svg.classList.contains(`icon-${expected.intent}`), `${label} is drawn in its ${expected.intent} color`);
}
// Every button in a table body is an icon action: no text-only row action remains.
function assertIconRows(root) {
  const buttons = [...root.querySelectorAll('tbody button')];
  for (const button of buttons) assert.ok(button.classList.contains('mantine-ActionIcon-root'), `text-only row action: ${button.textContent}`);
  return buttons.length;
}

test('one shared action icon map gives every action one meaning and one fixed color', () => {
  const expected = {
    ban: ['hammer', 'danger'], unban: ['user-check', 'success'], remove: ['trash', 'danger'],
    edit: ['pencil', 'info'], view: ['eye', 'info'], copy: ['copy', 'neutral'], cancel: ['x-circle', 'neutral'],
    approve: ['check-circle', 'success'],
  };
  for (const [action, [icon, intent]] of Object.entries(expected))
    assert.deepEqual({ ...iconSet.ACTION_ICONS[action] }, { icon, intent }, action);
  // Unban restores a member: never the padlock glyph #582 shipped.
  assert.doesNotMatch(iconSet.ACTION_ICONS.unban.icon, /lock/);
  for (const paths of Object.values(iconSet.ICON_PATHS))
    assert.ok(!paths.includes('M7 11V7a5 5 0 0 1 9.9-1'), 'the padlock shackle is not part of the icon set');
  for (const [name, entry] of [...Object.entries(iconSet.ACTION_ICONS), ...Object.entries(iconSet.NAV_ICONS)]) {
    assert.ok(iconSet.ICON_PATHS[entry.icon]?.length, `${name} draws a known icon`);
    assert.ok(iconSet.ICON_INTENTS.includes(entry.intent), `${name} uses a palette color`);
  }
  // Navigation meanings match the actions they lead to (#592: hammer for Bans, bar chart for Analytics).
  assert.deepEqual({ ...iconSet.NAV_ICONS.bans }, { ...iconSet.ACTION_ICONS.ban });
  assert.deepEqual({ ...iconSet.NAV_ICONS.analytics }, { icon: 'bar-chart', intent: 'analytics' });
  assert.equal(iconSet.NAV_ICONS.members.intent, 'members');
  assert.equal(iconSet.NAV_ICONS.settings.intent, 'neutral');
  // Both pages draw from this one set instead of keeping their own paths.
  for (const page of ['app.js', 'administration.js']) {
    const raw = fs.readFileSync(new URL(`../frontend/${page}`, import.meta.url), 'utf8');
    assert.match(raw, /^import \{[^}]*\bIcon\b[^}]*\} from "\.\/icons\.js";$/m, page);
    assert.doesNotMatch(raw, /ICON_PATHS|viewBox/, `${page} defines no icons of its own`);
  }
});

test('Members row actions are colored icons and history links open their case', async () => {
  const copied = [];
  const h = harness(async url => {
    if (url.endsWith('/member-sync')) return response({ status: 'complete' });
    if (url.includes('/members?')) return response({ members: [{ user_id: '7', display_name: 'Seven' }] });
    if (url.includes('/members/7/history')) return response({ entries: [{ kind: 'ban', case_id: 'case-one' }] });
    return response({ cases: [], history: [] });
  });
  Object.defineProperty(h.window.navigator, 'clipboard', { value: { writeText: text => copied.push(text) }, configurable: true });
  const panel = memberView(h);
  await flushMembers();
  assertIconAction(iconAction(panel, 'Copy user ID 7'), 'copy', 'Copy user ID 7');
  assertIconAction(iconAction(panel, 'View history'), 'view', 'View history');
  assert.equal(assertIconRows(panel), 2);
  await fire(iconAction(panel, 'View history'), 'click', {});
  await flushMembers();
  assertIconAction(iconAction(panel, 'Open case case-one'), 'view', 'Open case case-one');
  assert.match(textOf(panel), /Case case-one/, 'the case ID stays visible beside its icon');
});

test('Bans row actions are colored icons and unban confirms the named user', async () => {
  const prompts = [];
  const h = harness(async () => response({ bans: [
    { id: 2, user_id: '9007199254740993', active: true, created_at: '2020-01-01T12:00:00Z' },
    { id: 1, user_id: '9007199254740997', active: false, created_at: '2020-01-02T12:00:00Z' },
  ], names: {} }), new Map(), new Map(), message => { prompts.push(message); return false; });
  const panel = h.app.tabBans();
  await settle();
  const unban = iconAction(panel, 'Unban user 9007199254740993');
  assertIconAction(unban, 'unban', 'Unban user 9007199254740993');
  assertIconAction(iconAction(panel, 'Copy user ID 9007199254740993'), 'copy', 'Copy user ID 9007199254740993');
  assert.equal(iconAction(panel, 'Unban user 9007199254740997'), null, 'only the active ban offers Unban');
  // Per row: copy the user ID and edit the reason; the active ban also offers Unban.
  assert.equal(assertIconRows(panel), 5);
  await fire(unban, 'click', {});
  assert.deepEqual(prompts, ['Unban user 9007199254740993?']);
});

test('Audit log rows carry no text-only actions', async () => {
  const h = harness(async () => response([{ id: 1, created_at: '2020-01-01T12:00:00Z', event_type: 'member_ban', user_id: '7', actor_id: '8', data: '{}' }]));
  h.app.state.config = { event_types: ['member_ban'] };
  h.app.navigate('events');
  await settle();
  const content = h.nodes.get('#content');
  assert.match(textOf(content), /member_ban/);
  assert.equal(assertIconRows(content), 0);
});

test('Cases record actions are colored icons and removal stays limited to permitted roles', async () => {
  const id = 'a'.repeat(32);
  const fixture = (canDelete) => async (url, options) => {
    if (options.method === 'DELETE') return response({ removed: true, cleanup_pending: false });
    const u = new URL(url, 'https://fixture.test');
    if (u.pathname.endsWith('/history')) return response({ history: [] });
    if (u.pathname.endsWith('/evidence')) return response({ evidence: [{ id: 'evidence-1' }] });
    if (u.pathname.endsWith('/cases')) return response({ cases: [id], can_delete: canDelete, summaries: { [id]: { action: 'ban' } } });
    return response({ can_delete: canDelete, case: { action: 'ban' } });
  };
  const h = harness(fixture(true));
  const root = await casesView(h);
  await settle();
  assertIconAction(iconAction(root, `Open case ${id}`), 'view', `Open case ${id}`);
  assert.match(textOf(root), new RegExp(id.slice(0, 8)), 'the short case ID stays visible');
  assert.equal(assertIconRows(root), 1);
  await fire(iconAction(root, `Open case ${id}`), 'click', {});
  await settle();
  // Removal is a labelled action in the case file's action bar, drawn with the remove icon.
  const remove = findNode(caseDialog(h), n => n.localName === 'button' && n.textContent === 'Remove case record');
  assert.ok(remove, 'removal is offered');
  assert.equal(remove.querySelector('svg').getAttribute('data-icon'), iconSet.ACTION_ICONS.remove.icon);
  assert.ok(remove.querySelector('svg').classList.contains(`icon-${iconSet.ACTION_ICONS.remove.intent}`));
  assert.match(remove.getAttribute('title'), /Discord isn't changed/);
  assertIconAction(iconAction(caseDialog(h), 'Download evidence-1'), 'download', 'Download evidence-1');
  await fire(iconAction(caseDialog(h), 'Close case'), 'click', {});
  assert.equal(caseDialog(h), null, 'Close case closes the dialog');
  fire(findNode(root, n => n.textContent === 'Removed records / retry cleanup'), 'click');
  await settle();
  assertIconAction(iconAction(root, 'Retry cleanup'), 'retry', 'Retry cleanup');
  assert.equal(assertIconRows(root), 1);

  const limited = harness(fixture(false));
  const view = await casesView(limited);
  await settle();
  await fire(iconAction(view, `Open case ${id}`), 'click', {});
  await settle();
  assert.ok(caseDialog(limited));
  assert.equal(findNode(caseDialog(limited), n => n.localName === 'button' && n.textContent === 'Remove case record'), null, 'only permitted roles see case removal');
});

// #624 case file: fixtures shared by the dialog tests.
const CASE_ID = 'c'.repeat(32);
const CASE_SUBJECT = '9007199254740993';
const CASE_MODERATOR = '9007199254740995';
const CASE_AUTHOR = '9007199254740997';
const caseNames = {
  [CASE_SUBJECT]: { display_name: 'Spammy', username: 'spammer' },
  [CASE_MODERATOR]: { display_name: 'Kit Mod', username: 'kit.mod' },
  [CASE_AUTHOR]: { display_name: 'Witness', username: null },
};
const caseRecord = (extra = {}) => ({
  source: { application: { operation_id: 'd'.repeat(32) } }, action: 'ban', outcome: 'succeeded',
  subject_id: CASE_SUBJECT, actor_id: CASE_MODERATOR, occurred_at_ms: 1790000000000, reason: 'Posted a phishing link',
  evidence: { text: [{ channel_id: '400', message_id: '500', author_id: CASE_AUTHOR, occurred_at_ms: 1789999990000, text: 'free nitro here' }] },
  ...extra,
});
const caseHistory = [
  { id: 'h1', sequence: '1', entry: { actor_id: CASE_MODERATOR, recorded_at_ms: 1790000100000, body: { note: { text: 'Checked the link.' } } } },
  { id: 'h2', sequence: '2', entry: { actor_id: CASE_MODERATOR, recorded_at_ms: 1790000200000, body: { correction: { outcome: 'failed', reason: { set: 'Phishing' }, explanation: 'Discord refused.' } } } },
  { id: 'h3', sequence: '3', entry: { actor_id: null, recorded_at_ms: 1790000300000, body: { policy: { rule_id: 'invite_spam', revision: '7', description: 'Invite links in 4 channels' } } } },
];
function caseFixture(overrides = {}) {
  const calls = [];
  const fetchImpl = async (url, options = {}) => {
    calls.push({ url, method: options.method, body: options.body });
    const u = new URL(url, 'https://fixture.test');
    for (const [suffix, handler] of Object.entries(overrides)) if (u.pathname.endsWith(suffix)) return handler(u, options, calls);
    if (u.pathname.endsWith('/server-names')) return response({ roles: [], channels: [{ id: '400', name: 'general', kind: 'text' }] });
    if (u.pathname.endsWith('/history')) return response({ history: caseHistory, names: { [CASE_MODERATOR]: caseNames[CASE_MODERATOR] } });
    if (u.pathname.endsWith('/evidence')) return response({ evidence: [{ id: 'e'.repeat(32), bytes: 2048, channel_id: '400', message_id: '500', attachment_id: '600' }] });
    if (u.pathname.endsWith(`/cases/${CASE_ID}`)) return response({ id: CASE_ID, case: caseRecord(), can_delete: true, names: caseNames });
    if (u.pathname.endsWith('/cases')) return response({ cases: [CASE_ID], can_delete: true, names: caseNames,
      summaries: { [CASE_ID]: { action: 'ban', outcome: 'succeeded', subject_id: CASE_SUBJECT, actor_id: CASE_MODERATOR, occurred_at_ms: 1790000000000 } } });
    return response({});
  };
  return { calls, fetchImpl };
}

test('removing a case record waits for confirmation', async () => {
  const prompts = [];
  const removalPrompt = 'Remove this case record? This does not undo the Discord action.';
  let allowRemoval = false;
  const { calls, fetchImpl } = caseFixture({
    [`/cases/${CASE_ID}`]: (_url, options) => options.method === 'DELETE'
      ? response({ removed: true, cleanup_pending: false })
      : response({ id: CASE_ID, case: caseRecord(), can_delete: true, names: caseNames }),
  });
  const h = harness(fetchImpl, new Map(), new Map(), message => {
    prompts.push(message);
    return allowRemoval;
  });
  const root = await casesView(h);
  await fire(iconAction(root, `Open case ${CASE_ID}`), 'click');
  const dialog = caseDialog(h);
  const remove = findNode(dialog, n => n.localName === 'button' && n.textContent === 'Remove case record');
  const removals = () => calls.filter(call => call.method === 'DELETE').map(call => call.url);
  await fire(remove, 'click');
  assert.deepEqual(removals(), [], 'declining sends no case removal request');
  assert.deepEqual(prompts, [removalPrompt]);
  assert.equal(caseDialog(h), dialog, 'declining leaves the case open');

  allowRemoval = true;
  await fire(remove, 'click');
  assert.deepEqual(prompts, [removalPrompt, removalPrompt]);
  assert.deepEqual(removals(), [`/api/guilds/${h.app.state.guildId}/cases/${CASE_ID}`]);
  assert.equal(caseDialog(h), null, 'removing the case closes the dialog');
  assert.equal(new URLSearchParams(h.location.search).has('case'), false, 'the URL no longer points to the removed case');
});

test('Case view opens the last row of a full page and renders required reads before evidence names', async () => {
  const ids = Array.from({ length: 50 }, (_, i) => (i + 1).toString(16).padStart(32, '0'));
  const pending = [];
  const calls = [];
  const h = harness(async (url, options = {}) => {
    calls.push(url);
    const u = new URL(url, 'https://fixture.test');
    if (u.pathname.endsWith('/cases')) return response({ cases: ids, names: caseNames,
      summaries: Object.fromEntries(ids.map(id => [id, { action: 'ban', outcome: 'succeeded', subject_id: CASE_SUBJECT, actor_id: null, occurred_at_ms: 1790000000000 }])) });
    return new Promise(resolve => pending.push({ path: u.pathname, resolve }));
  });
  const root = await casesView(h);
  await settle();
  assert.equal(root.querySelectorAll('tbody tr').length, 50);
  assert.match(textOf(root.querySelector('tbody tr')), /Spammy@spammer/, 'the list names the subject');
  assert.match(textOf(root.querySelector('tbody tr')), /Not recorded/);
  const last = ids.at(-1);
  await fire(findNode(root, n => n.getAttribute?.('aria-label') === `Open case ${last}`), 'click', {});
  const dialog = caseDialog(h);
  assert.ok(dialog, 'the dialog opens at once');
  assert.equal(h.document.querySelector('.modal-overlay').getAttribute('aria-label'), `Case ${last.slice(0, 8)}`);
  assert.match(dialog.querySelector('[role="status"]').textContent, /Loading case/);
  assert.equal(h.app.isBusy(), false, 'opening a case does not grey out the page');
  // The three required reads start before any answers.
  assert.deepEqual(pending.map(p => p.path.replace(`/api/guilds/${h.app.state.guildId}`, '')).filter(path => /cases|server-names/.test(path)).sort(),
    [`/cases/${last}`, `/cases/${last}/evidence`, `/cases/${last}/history`].sort());
  for (const p of pending) {
    if (p.path.endsWith('/history')) p.resolve(response({ history: caseHistory, names: { [CASE_MODERATOR]: caseNames[CASE_MODERATOR] } }));
    else if (p.path.endsWith('/evidence')) p.resolve(response({ evidence: [] }));
    else if (p.path.endsWith(`/cases/${last}`)) p.resolve(response({ id: last, case: caseRecord(), can_delete: false, names: caseNames }));
    else p.resolve(response({}));
  }
  await settle();
  assert.equal(caseDialog(h).querySelector('[role="status"]'), null);
  assert.match(textOf(caseDialog(h)), /in channel 400/);
  const namesRead = pending.find(p => p.path.endsWith('/server-names'));
  assert.ok(namesRead, 'text-only evidence requests channel names after the required reads');
  namesRead.resolve(response({ roles: [], channels: [{ id: '400', name: 'general', kind: 'text' }] }));
  await settle();
  const text = textOf(caseDialog(h));
  assert.equal(caseDialog(h).querySelector('[role="status"]'), null);
  for (const expected of [`Case ${last.slice(0, 8)}`, 'Ban', 'Succeeded', 'First',
    'SubjectSpammy@spammer', CASE_SUBJECT, 'ModeratorKit Mod@kit.mod', CASE_MODERATOR,
    'Posted a phishing link', 'Ban recorded', 'By Kit Mod', 'Discord action succeeded',
    'Note added by Kit Mod', 'Checked the link.', 'Record corrected by Kit Mod', 'Outcome set to Failed.',
    'Reason changed to: Phishing', 'Discord refused.', 'Rule matched', 'Invite links in 4 channels', 'Rule: Invite links in 4 channels',
    'Witness', 'in #general', 'free nitro here'])
    assert.ok(text.includes(expected), `case file shows ${expected}: ${text}`);
  assert.doesNotMatch(text, /[{}]|"note"|"text"/, 'history never shows stored JSON');
  assert.doesNotMatch(text, new RegExp(`author ${CASE_AUTHOR}|channel 400`), 'known names replace IDs');
});

test('Case view never names an author for a history note or correction with no recorded actor', async () => {
  const unrecorded = caseHistory.slice(0, 2).map(item => ({ ...item, entry: { ...item.entry, actor_id: null } }));
  const { fetchImpl } = caseFixture({ '/history': () => response({ history: unrecorded, names: {} }) });
  const h = harness(fetchImpl);
  const root = await casesView(h);
  await fire(findNode(root, n => n.getAttribute?.('aria-label') === `Open case ${CASE_ID}`), 'click', {});
  await settle();
  const titles = Array.from(caseDialog(h).querySelectorAll('.case-timeline strong'), n => n.textContent);
  assert.deepEqual(titles, ['Ban recorded', 'Discord action succeeded', 'Note added', 'Record corrected']);
});

// #850: a stored case history as the API pages it, by sequence after the cursor, holding at most 64 entries.
const HISTORY_ACTOR = '9007199254740999';
function storedCaseHistory(count) {
  return (u) => {
    const after = Number(u.searchParams.get('after') ?? 0);
    const limit = Math.min(Math.max(Number(u.searchParams.get('limit') ?? 32), 1), 100);
    const page = Array.from({ length: count }, (_, i) => i + 1).filter(seq => seq > after).slice(0, limit).map(seq => ({
      id: `h${seq}`, sequence: String(seq),
      entry: { actor_id: seq % 2 ? CASE_MODERATOR : HISTORY_ACTOR, recorded_at_ms: 1790000000000 + seq, body: { note: { text: `entry ${seq}.` } } },
    }));
    const actors = new Set(page.map(item => item.entry.actor_id));
    const names = {};
    if (actors.has(CASE_MODERATOR)) names[CASE_MODERATOR] = caseNames[CASE_MODERATOR];
    if (actors.has(HISTORY_ACTOR)) names[HISTORY_ACTOR] = { display_name: 'Second Mod', username: 'second.mod' };
    return response({ history: page, names });
  };
}

for (const count of [0, 63, 64]) test(`Case view shows all ${count} history entries and their actors in order with one history read`, async () => {
  const { calls, fetchImpl } = caseFixture({ '/history': storedCaseHistory(count) });
  const h = harness(fetchImpl);
  const root = await casesView(h);
  await fire(iconAction(root, `Open case ${CASE_ID}`), 'click');
  await settle();
  const dialog = caseDialog(h);
  const sequences = Array.from({ length: count }, (_, i) => i + 1);
  assert.deepEqual(Array.from(dialog.querySelectorAll('.case-timeline strong'), n => n.textContent), ['Ban recorded', 'Discord action succeeded',
    ...sequences.map(seq => `Note added by ${seq % 2 ? 'Kit Mod' : 'Second Mod'}`)]);
  assert.deepEqual(Array.from(dialog.querySelectorAll('.case-note'), n => n.textContent), sequences.map(seq => `entry ${seq}.`));
  const reads = calls.filter(c => new URL(c.url, 'https://fixture.test').pathname.endsWith('/history')).map(c => new URL(c.url, 'https://fixture.test').search);
  assert.deepEqual(reads, ['?limit=64&after=0'], 'the whole case history is one read');
});

test('Closing a case cancels its pending history read without reading further', async () => {
  const pending = [];
  const stored = storedCaseHistory(64);
  const { calls, fetchImpl } = caseFixture({ '/history': (u, { signal }) => new Promise(resolve => pending.push({ signal, resolve: () => resolve(stored(u)) })) });
  const h = harness(fetchImpl);
  const root = await casesView(h);
  await fire(iconAction(root, `Open case ${CASE_ID}`), 'click');
  assert.equal(pending.length, 1);
  assert.equal(pending[0].signal.aborted, false, 'the history read is pending');
  await fire(iconAction(caseDialog(h), 'Close case'), 'click');
  assert.equal(pending[0].signal.aborted, true, 'closing cancels the history read');
  pending[0].resolve();
  await settle();
  assert.equal(caseDialog(h), null);
  assert.equal(calls.filter(c => new URL(c.url, 'https://fixture.test').pathname.endsWith('/history')).length, 1);
});

test('Cases list and case file agree on automod versus an unrecorded moderator', async () => {
  const OBSERVED_ID = 'f'.repeat(32);
  const summary = { action: 'ban', outcome: 'succeeded', subject_id: CASE_SUBJECT, actor_id: null, occurred_at_ms: 1790000000000 };
  const { fetchImpl } = caseFixture({
    '/cases': () => response({ cases: [CASE_ID, OBSERVED_ID], can_delete: false, names: caseNames, summaries: {
      [CASE_ID]: { ...summary, source_kind: 'application' },
      [OBSERVED_ID]: { ...summary, source_kind: 'gateway_observation' },
    } }),
    [`/cases/${CASE_ID}`]: () => response({ id: CASE_ID, case: caseRecord({ actor_id: null }), can_delete: false, names: caseNames }),
    [`/cases/${OBSERVED_ID}`]: () => response({ id: OBSERVED_ID, case: caseRecord({ actor_id: null, source: { gateway_observation: { observation_id: 'c'.repeat(32) } } }), can_delete: false, names: caseNames }),
  });
  const h = harness(fetchImpl);
  const root = await casesView(h);
  await settle();
  const moderators = Array.from(root.querySelectorAll('tbody tr'), row => textOf(row.querySelectorAll('td')[4]));
  assert.deepEqual(moderators, ['jModGuard automod', 'Not recorded']);
  for (const [id, expected] of [[CASE_ID, 'jModGuard automod'], [OBSERVED_ID, 'Not recorded']]) {
    await fire(findNode(root, n => n.getAttribute?.('aria-label') === `Open case ${id}`), 'click', {});
    await settle();
    const card = caseDialog(h).querySelectorAll('.case-person-card')[1];
    assert.match(textOf(card), new RegExp(`^Moderator${expected}`), `case ${id.slice(0, 8)} file matches its list row`);
  }
});

test('Case view retries a failed required read and remains usable if optional names fail', async () => {
  let fail = true;
  const { calls, fetchImpl } = caseFixture({
    [`/cases/${CASE_ID}`]: () => fail
      ? { ok: false, status: 503, headers: { get: () => null }, text: async () => JSON.stringify({ error: 'guild store is unavailable' }) }
      : response({ id: CASE_ID, case: caseRecord(), can_delete: false, names: caseNames }),
    '/server-names': () => Promise.reject(new Error('Names unavailable')),
  });
  const h = harness(fetchImpl);
  const root = await casesView(h);
  await settle();
  await fire(findNode(root, n => n.getAttribute?.('aria-label') === `Open case ${CASE_ID}`), 'click', {});
  await settle();
  const alert = caseDialog(h).querySelector('[role="alert"]');
  assert.match(alert.textContent, /Could not load this case: guild store is unavailable/);
  assert.equal(calls.filter(c => c.url.endsWith('/server-names')).length, 0);
  fail = false;
  await fire(findNode(caseDialog(h), n => n.localName === 'button' && n.textContent === 'Try again'), 'click', {});
  await settle();
  assert.equal(caseDialog(h).querySelector('[role="alert"]'), null);
  assert.match(textOf(caseDialog(h)), /Posted a phishing link/);
  assert.match(textOf(caseDialog(h)), /in channel 400/);
  assert.equal(calls.filter(c => c.url.endsWith(`/cases/${CASE_ID}`)).length, 2);
  assert.equal(calls.filter(c => c.url.endsWith('/server-names')).length, 1);
});

test('Case view remains usable when optional evidence channel names time out', async () => {
  let namesSignal;
  const { fetchImpl } = caseFixture({
    '/server-names': (_u, { signal }) => {
      namesSignal = signal;
      return new Promise((_resolve, reject) => {
        signal.addEventListener('abort', () => reject(signal.reason), { once: true });
      });
    },
  });
  const h = harness(fetchImpl);
  const root = await casesView(h);
  await fire(iconAction(root, `Open case ${CASE_ID}`), 'click');
  assert.ok(namesSignal && !namesSignal.aborted, 'channel names are pending');
  const deadline = [...h.timers.values()].find(timer => timer.delay === 30000);
  await deadline.fn();
  assert.equal(namesSignal.aborted, true);
  const dialog = caseDialog(h);
  assert.match(textOf(dialog), /Posted a phishing link/, 'the case remains visible after names time out');
  assert.match(textOf(dialog), /in channel 400/);
  assert.equal(dialog.querySelector('[role="alert"]'), null);
});

test('Case view skips channel names when no evidence has a channel ID', async () => {
  const { calls, fetchImpl } = caseFixture({
    [`/cases/${CASE_ID}`]: () => response({ case: caseRecord({ evidence: { text: [] } }) }),
    '/evidence': () => response({ evidence: [] }),
  });
  const h = harness(fetchImpl);
  const root = await casesView(h);
  await fire(iconAction(root, `Open case ${CASE_ID}`), 'click');
  assert.match(textOf(caseDialog(h)), /No private evidence was saved/);
  assert.equal(calls.filter(c => c.url.endsWith('/server-names')).length, 0);
});

test('Case view loads channel names for standalone attachments and discards stale results', async () => {
  const pending = [];
  const { fetchImpl } = caseFixture({
    [`/cases/${CASE_ID}`]: () => response({ case: caseRecord({ evidence: { text: [] } }) }),
    '/server-names': (_u, { signal }) => new Promise(resolve => pending.push({ signal, resolve })),
  });
  const h = harness(fetchImpl);
  const root = await casesView(h);
  const open = () => fire(iconAction(root, `Open case ${CASE_ID}`), 'click');
  const close = () => fire(iconAction(caseDialog(h), 'Close case'), 'click');
  const names = () => response({ channels: [{ id: '400', name: 'general' }] });

  await open();
  assert.match(textOf(caseDialog(h)), /Saved attachmentsin channel 400/);
  pending[0].resolve(names());
  await settle();
  assert.match(textOf(caseDialog(h)), /Saved attachmentsin #general/);

  await close();
  await open();
  h.app.state.config = { enrollment_id: 'new-membership' };
  pending[1].resolve(names());
  await settle();
  assert.match(textOf(caseDialog(h)), /in channel 400/);
  assert.doesNotMatch(textOf(caseDialog(h)), /in #general/);

  await close();
  await open();
  await close();
  assert.ok(pending[2].signal.aborted, 'closing cancels the optional read');
  pending[2].resolve(names());
  await settle();
  assert.equal(caseDialog(h), null);
});

test('Case view adds a note and shows it in the timeline without reopening', async () => {
  let history = [];
  const { calls, fetchImpl } = caseFixture({
    '/history': (_u, options) => {
      if (options.method === 'POST') {
        const body = JSON.parse(options.body);
        history = [{ id: body.entry_id, sequence: '1', entry: { actor_id: CASE_MODERATOR, recorded_at_ms: 1790000100000, body: { note: { text: body.text } } } }];
        return response({ result: 'created' });
      }
      return response({ history, names: { [CASE_MODERATOR]: caseNames[CASE_MODERATOR] } });
    },
  });
  const h = harness(fetchImpl);
  const root = await casesView(h);
  await settle();
  await fire(findNode(root, n => n.getAttribute?.('aria-label') === `Open case ${CASE_ID}`), 'click', {});
  await settle();
  assert.doesNotMatch(textOf(caseDialog(h)), /Note added/);
  const note = findNode(caseDialog(h), n => n.localName === 'textarea');
  note.value = 'Appeal denied.';
  await fire(note, 'input');
  assert.equal(h.app.isDirty(), true, 'an unsent note is an unsaved edit');
  await fire(findNode(caseDialog(h), n => n.localName === 'button' && n.textContent === 'Add note'), 'click', {});
  await settle();
  const posts = calls.filter(c => c.method === 'POST' && c.url.endsWith('/history'));
  assert.equal(posts.length, 1);
  assert.equal(JSON.parse(posts[0].body).text, 'Appeal denied.');
  assert.match(textOf(caseDialog(h)), /Note added by Kit Mod/);
  assert.match(textOf(caseDialog(h)), /Appeal denied\./);
  assert.equal(h.app.isDirty(), false);
});

test('Case view with read-only access skips the settings-level channel names', async () => {
  const { calls, fetchImpl } = caseFixture();
  const h = harness(fetchImpl);
  h.app.state.guilds[0].access = 'dashboard';
  const root = await casesView(h);
  await fire(findNode(root, n => n.getAttribute?.('aria-label') === `Open case ${CASE_ID}`), 'click', {});
  await settle();
  assert.match(textOf(caseDialog(h)), /in channel 400/);
  assert.equal(calls.filter(c => c.url.endsWith('/server-names')).length, 0);
  assert.equal(findNode(caseDialog(h), n => n.localName === 'textarea'), null, 'read-only access cannot add notes');
});

test('Case view keeps a saved note as saved when the timeline refresh fails', async () => {
  let posted = false;
  const { fetchImpl } = caseFixture({
    '/history': (_u, options) => {
      if (options.method === 'POST') { posted = true; return response({ result: 'created' }); }
      if (posted) return { ok: false, status: 503, headers: { get: () => null }, text: async () => JSON.stringify({ error: 'guild store is unavailable' }) };
      return response({ history: [], names: {} });
    },
  });
  const h = harness(fetchImpl);
  const root = await casesView(h);
  await fire(findNode(root, n => n.getAttribute?.('aria-label') === `Open case ${CASE_ID}`), 'click', {});
  await settle();
  findNode(caseDialog(h), n => n.localName === 'textarea').value = 'Saved anyway.';
  await fire(findNode(caseDialog(h), n => n.localName === 'button' && n.textContent === 'Add note'), 'click', {});
  await settle();
  assert.match(h.toast().textContent, /Note added\. Reopen the case/);
  assert.equal(findNode(caseDialog(h), n => n.localName === 'textarea').value, '');
});

test('Shared list controls restore, debounce, sort, clear and write the list URL', async () => {
  const fixture = harness();
  const { app } = fixture;
  const guild = app.state.guildId;
  fixture.location.search = `?list=example&guild=${guild}&outcome=active&sort=reason&dir=desc&from=2026-01-01`;
  fixture.location.hash = '#preview=test';
  const config = {
    list: 'example', filterLabel: 'Filter example', defaultSort: 'date', defaultDir: 'desc',
    columns: [{ key: 'date', label: 'When' }, { key: 'reason', label: 'Reason' }],
    filters: [{ key: 'outcome', label: 'Status', options: { active: { label: 'Active' } } }],
  };
  let controls;
  let changes = 0;
  const root = fixture.mount(function ExampleList() {
    controls = app.useListControls(config, guild, () => changes++);
    return React.createElement(React.Fragment, null,
      React.createElement(app.ListControls, { controls }),
      React.createElement(mantine.Table, null,
        React.createElement(mantine.Table.Thead, null, React.createElement(mantine.Table.Tr, null,
          ...config.columns.map(column => React.createElement(app.ListSortHeading, { key: column.key, controls, column })))),
        React.createElement(mantine.Table.Tbody, null, React.createElement(app.ListEmptyRow, {
          controls, empty: 'No entries.', filtered: 'No matching entries.', colSpan: 2,
        }))),
    );
  });
  await settle();
  assert.equal(controls.query().get('outcome'), 'active');
  assert.equal(controls.query().get('from'), '2026-01-01');
  assert.equal(root.querySelector('select option').textContent, 'Any status');
  assert.match(root.querySelector('label:has(input[type="date"])').textContent, /From \(UTC\)/);
  const descending = root.querySelector('th[aria-sort="descending"] button');
  assert.equal(descending.textContent, 'Reason');
  const down = descending.querySelector('svg path').getAttribute('d');
  assert.equal(root.querySelector('tbody').textContent, 'No matching entries.');
  const search = root.querySelector('input[type="search"]');
  search.value = 'one';
  await fire(search, 'input');
  search.value = 'one %';
  await fire(search, 'input');
  assert.equal(changes, 0);
  const pending = [...fixture.timers.values()].filter(timer => timer.delay === 300);
  assert.equal(pending.length, 1);
  await pending[0].fn();
  assert.equal(changes, 1);
  assert.equal(controls.query().get('q'), 'one %');
  await fire(root.querySelector('th[aria-sort="descending"] button'), 'click');
  const ascending = root.querySelector('th[aria-sort="ascending"] button');
  assert.equal(ascending.textContent, 'Reason');
  assert.notEqual(ascending.querySelector('svg path').getAttribute('d'), down);
  const url = new URL(fixture.historyUrls.at(-1), 'https://fixture.test');
  assert.equal(url.searchParams.get('q'), 'one %');
  assert.equal(url.searchParams.get('dir'), 'asc');
  assert.equal(url.hash, '#preview=test');
  await fire(findNode(root, n => n.localName === 'button' && n.textContent === 'Clear filters'), 'click');
  assert.equal(search.value, '');
  assert.equal(controls.query().toString(), 'sort=reason&dir=asc');
  assert.equal(root.querySelector('tbody').textContent, 'No entries.');
});

function auditLogView(h, eventTypes = ['member_ban', 'member_kick']) {
  h.app.state.config = { enrollment_id: 'membership', event_types: eventTypes };
  h.app.navigate('events');
  return h.document.querySelector('#content');
}

const auditDebounce = (h) => [...h.timers.values()].find(timer => timer.delay === 300).fn();

test('Audit Log restores list links and resets the cursor when filters, size, search or sort change', async () => {
  const storage = new Map();
  const requests = [];
  const fixture = pageSizeFixture('events', 137);
  const fetchPage = async (url) => {
    const { searchParams, pathname } = new URL(url, 'file:///');
    if (!pathname.endsWith('/events')) return response({});
    requests.push(searchParams);
    return response(fixture(searchParams));
  };
  const h = harness(fetchPage, storage);
  const root = auditLogView(h);
  await settle();
  const size = () => memberLabelled(root, 'Rows per page');
  const button = (label) => findNode(root, node => node.localName === 'button' && node.textContent === label);
  const sort = (label) => findNode(root, node => node.classList.contains('list-sort') && node.firstChild.textContent === label);
  const type = memberLabelled(root, 'Event');
  const user = memberLabelled(root, 'User');
  const actor = memberLabelled(root, 'Actor');
  const search = memberLabelled(root, 'Search');
  const latest = () => requests.at(-1);
  assert.equal(root.querySelector('[aria-label="Filter the audit log"]') !== null, true, 'shared list controls');
  assert.deepEqual([...size().options].map(option => option.textContent), ['50', '100', '250', '500', '1000', 'All']);
  assert.deepEqual([...type.options].map(option => option.value), [
    '', 'member_ban', 'member_kick', 'ban_reason_edit', 'command_enabled',
    'server_admin_requested', 'server_admin_approved', 'server_admin_denied',
    'server_enrollment_requested', 'server_enrollment_approved', 'server_enrollment_denied', 'server_enrollment_removed',
  ]);
  assert.equal(user.placeholder, 'Name or ID');
  assert.equal(actor.placeholder, 'Name or ID');
  assert.equal(root.querySelectorAll('input[type="date"]').length, 2);
  assert.equal(latest().get('limit'), '50');
  assert.equal(root.querySelector('th[aria-sort="descending"] button'), sort('Time'));
  assert.equal(sort('Details'), null);
  await fire(button('Next page'), 'click');
  assert.equal(latest().get('after'), 'cursor:50');

  size().value = '100';
  await fire(size(), 'change');
  assert.equal(latest().get('after'), null);
  assert.equal(latest().get('limit'), '100');
  await fire(button('Next page'), 'click');
  assert.equal(latest().get('after'), 'cursor:100');
  await fire(sort('Actor'), 'click');
  assert.equal(latest().get('after'), null);
  assert.equal(latest().get('sort'), 'actor');
  assert.equal(latest().get('dir'), 'asc');
  await fire(sort('Actor'), 'click');
  assert.equal(latest().get('dir'), 'desc');

  await fire(button('Next page'), 'click');
  const beforeDraft = requests.length;
  user.value = 'spammer';
  await fire(user, 'input');
  assert.equal(requests.length, beforeDraft, 'typing waits for the debounce');
  await auditDebounce(h);
  assert.equal(latest().get('after'), null);
  assert.equal(latest().get('subject'), 'spammer');
  type.value = 'member_ban';
  await fire(type, 'change');
  assert.equal(latest().get('event'), 'member_ban');
  assert.equal(latest().get('subject'), 'spammer');
  await fire(button('Next page'), 'click');
  actor.value = '43';
  await fire(actor, 'input');
  await auditDebounce(h);
  search.value = '  phishing  ';
  await fire(search, 'input');
  await auditDebounce(h);
  const from = root.querySelector('input[type="date"]');
  from.value = '2026-01-02';
  await fire(from, 'change');
  assert.equal(latest().get('after'), null);
  for (const [key, value] of [['actor', '43'], ['q', 'phishing'], ['from', '2026-01-02'], ['subject', 'spammer'], ['event', 'member_ban']]) {
    assert.equal(latest().get(key), value, key);
  }
  assert.equal(latest().has('user'), false);

  const link = new URLSearchParams(h.location.search);
  assert.equal(link.get('list'), 'events');
  assert.equal(link.get('page_size'), '100');
  assert.equal(link.get('sort'), 'actor');
  assert.equal(link.get('dir'), 'desc');
  for (const key of ['event', 'subject', 'actor', 'q', 'from']) assert.equal(link.get(key), latest().get(key), key);
  assert.equal(link.has('after'), false);

  const restored = harness(fetchPage, storage);
  auditLogView(restored);
  await settle();
  assert.equal(latest().get('limit'), '100', 'Audit Log browser preference');
  assert.equal(memberLabelled(await bansView(restored), 'Rows per page').value, '50');

  const bookmarked = harness(fetchPage, storage);
  link.set('page_size', '250');
  bookmarked.location.search = '?' + link;
  bookmarked.app.restoreWorkspace();
  assert.equal(bookmarked.app.state.tab, 'events');
  const reopened = auditLogView(bookmarked);
  await settle();
  assert.equal(memberLabelled(reopened, 'Rows per page').value, '250');
  assert.equal(memberLabelled(reopened, 'User').value, 'spammer');
  assert.equal(memberLabelled(reopened, 'Actor').value, '43');
  assert.equal(memberLabelled(reopened, 'Search').value, 'phishing');
  assert.equal(memberLabelled(reopened, 'Event').value, 'member_ban');
  assert.equal(latest().get('sort'), 'actor');
  assert.equal(latest().get('dir'), 'desc');
  assert.equal(latest().get('limit'), '250');
  await fire(findNode(reopened, node => node.localName === 'button' && node.textContent === 'Clear filters'), 'click');
  for (const key of ['event', 'subject', 'actor', 'q', 'from', 'after']) assert.equal(latest().get(key), null, key);
});

test('older Audit Log links keep their user filter as the User filter', async () => {
  const requests = [];
  const fetchPage = async (url) => {
    const { searchParams, pathname } = new URL(url, 'file:///');
    if (!pathname.endsWith('/events')) return response({});
    requests.push(searchParams);
    return response({ events: [], names: {}, next_cursor: null });
  };
  const old = (guild) => new URLSearchParams({ list: 'events', guild, sort: 'date', dir: 'desc', event: 'member_ban', user: '42' });
  const opened = async (h) => {
    h.app.restoreWorkspace();
    assert.equal(h.app.state.tab, 'events');
    const root = auditLogView(h);
    await settle();
    assert.equal(memberLabelled(root, 'User').value, '42');
    const request = requests.at(-1);
    assert.equal(request.get('subject'), '42');
    assert.equal(request.has('user'), false);
    assert.equal(request.get('event'), 'member_ban');
    // The next generated link names the filter by its current key only.
    const type = memberLabelled(root, 'Event');
    type.value = 'member_kick';
    await fire(type, 'change');
    const link = new URLSearchParams(h.location.search);
    assert.equal(link.get('subject'), '42');
    assert.equal(link.has('user'), false);
    assert.equal(requests.at(-1).get('subject'), '42');
  };

  const bookmarked = harness(fetchPage);
  bookmarked.location.search = '?' + old(bookmarked.app.state.guildId);
  await opened(bookmarked);

  // Sign-in returns to the workspace root and restores the saved link.
  const session = new Map();
  const returning = harness(fetchPage, new Map(), session);
  session.set('jmodguard.list-before-login', '?' + old(returning.app.state.guildId));
  await opened(returning);
});

// Every event type the server can list, plus the two audit-only types its writers add.
const SERVER_EVENT_TYPES = [...fs.readFileSync(new URL('../src/types.rs', import.meta.url), 'utf8').match(/pub const EVENT_TYPES: \[&str; \d+\] = \[([^\]]*)\]/)[1].matchAll(/"([a-z_]+)"/g)].map(match => match[1]);
// Internal payload fields (#649) that the readable Details must never show.
const AUDIT_INTERNAL = {
  source: 'discord', audit_after_ms: 1767312000000, ban_id: 731337, audit_entry_id: '1300000000000000001',
  action_id: 'f'.repeat(32), gateway_delivery_id: 'e'.repeat(32), gateway_observations: [{ at_ms: 1, audit_after_ms: 2 }],
  pending_gateway_echo: { ban_id: 7, enrollment_id: 'membership', expires_at: null }, case_history: null,
  channel_id: '1300000000000000002', message_id: '1300000000000000003', moderation: true,
};
const AUDIT_SAMPLES = {
  member_join: [{}, /^Joined the server$/],
  member_leave: [{}, /^Left the server$/],
  member_ban: [{ reason: 'Reason unavailable' }, /^Banned: Reason unavailable · via Discord$/],
  member_unban: [{ reason: 'appeal', outcome: 'already_unbanned' }, /^Unbanned: appeal · via Discord · Already unbanned$/],
  member_kick: [{ reason: 'raid' }, /^Kicked: raid$/],
  message_edit: [{}, /^Message edited$/],
  message_delete: [{}, /^Message deleted$/],
  message_bulk_delete: [{}, /^Messages deleted in bulk$/],
  automod: [{ rule: 'invite', action: 'timeout', reason: 'Invite link', evidence: { content: 'x', attachments: 0 } }, /^Automod timeout action: Invite link · Rule: invite$/],
  mod_action: [{ action: 'warn', reason: 'Be nice' }, /^Warned: Be nice · via command$/],
  timeout_add: [{ until: '2026-11-14T04:05:00Z' }, /^Timed out until \S.*\d:05/],
  timeout_remove: [{}, /^Timeout removed$/],
  plan_executed: [{ command: 'nuke', steps: 3 }, /^Ran command nuke · 3 steps$/],
  system: [{ message: 'Bot restarted' }, /^System event · Bot restarted$/],
  ban_reason_edit: [{ previous_reason: null, reason: 'Spam' }, /^Ban reason changed from “No reason given” to “Spam”$/],
  command_enabled: [{ command: 'ban', scope: 'guild', previous_enabled: true, enabled: false }, /^Command ban turned off · for this server$/],
  server_admin_requested: [{}, /^Requested server admin access$/],
  server_admin_approved: [{}, /^Server admin request approved$/],
  server_admin_denied: [{}, /^Server admin request denied$/],
  server_enrollment_requested: [{}, /^Requested server enrollment$/],
  server_enrollment_approved: [{}, /^Server enrollment request approved$/],
  server_enrollment_denied: [{}, /^Server enrollment request denied$/],
  server_enrollment_removed: [{}, /^Removed server enrollment$/],
};

async function auditDetailsView(rows, { owner = false, names = {} } = {}) {
  const requests = [];
  const h = harness(async (url) => {
    const { searchParams, pathname } = new URL(url, 'file:///');
    if (!pathname.endsWith('/events')) return response({});
    requests.push(searchParams);
    return response({ events: rows, names, next_cursor: null });
  });
  h.app.state.me.is_bot_owner = owner;
  const rawFormatCount = h.measureJsonPrettyPrints();
  const root = auditLogView(h, SERVER_EVENT_TYPES);
  await settle();
  const details = [...root.querySelectorAll('tbody tr')].map(row => row.querySelector('.audit-details'));
  return { h, root, details, requests, rawFormatCount };
}

const auditRow = (id, eventType, data, extra = {}) => ({
  id, guild_id: '987654321098765432', event_type: eventType, user_id: '42', actor_id: null,
  data: JSON.stringify(data), created_at: '2026-01-02T00:00:00Z', ...extra,
});

test('Audit Log Details summarize every event type without internal fields', async () => {
  assert.ok(SERVER_EVENT_TYPES.length >= 14, 'read the server event types');
  const types = [...new Set([...SERVER_EVENT_TYPES, ...Object.keys(AUDIT_SAMPLES)])];
  for (const type of types) assert.ok(Object.hasOwn(AUDIT_SAMPLES, type), `sample for ${type}`);
  const rows = types.map((type, i) => auditRow(i + 1, type, { ...AUDIT_INTERNAL, ...AUDIT_SAMPLES[type][0] }));
  const { details } = await auditDetailsView(rows);
  assert.equal(details.length, types.length);
  types.forEach((type, i) => {
    const summary = details[i].firstChild.textContent;
    assert.match(summary, AUDIT_SAMPLES[type][1], type);
    assert.doesNotMatch(details[i].textContent, /No readable summary/, type);
    assert.equal(details[i].querySelector('details, pre'), null, `${type} has no Raw toggle for a non-owner`);
    for (const [key, value] of Object.entries(AUDIT_INTERNAL)) {
      assert.equal(details[i].textContent.includes(key), false, `${type} hides ${key}`);
      if (['string', 'number', 'boolean'].includes(typeof value)) {
        assert.equal(details[i].textContent.includes(String(value)), false, `${type} hides ${key} value`);
      }
    }
  });
  // The timeout end shows its own local month, day, hour and minute.
  const until = new Date(AUDIT_SAMPLES.timeout_add[0].until);
  const shown = details[types.indexOf('timeout_add')].firstChild.textContent.match(/\d+/g).map(Number);
  for (const [part, value] of [['month', until.getMonth() + 1], ['day', until.getDate()], ['minute', until.getMinutes()]]) {
    assert.ok(shown.includes(value), `timeout ${part} ${value} in ${shown}`);
  }
  assert.ok(shown.includes(until.getHours()) || shown.includes(until.getHours() % 12 || 12), `timeout hour in ${shown}`);
});

test('Audit Log Details name automod and timeout command actions without claiming their result', async () => {
  // Producer payloads: automod.rs writes this row after a failed or skipped kick,
  // and `!timeout <user> 0` writes action "timeout" after removing the timeout.
  const rows = [
    auditRow(1, 'automod', { rule: 'spam', action: 'kick', reason: 'spam', evidence: {} }),
    auditRow(2, 'automod', { rule: 'spam', action: 'warn', reason: 'spam', evidence: {} }),
    auditRow(3, 'mod_action', { action: 'timeout', reason: 'appeal approved' }),
  ];
  const { details } = await auditDetailsView(rows);
  const summaries = details.map(detail => detail.firstChild.textContent);
  assert.deepEqual(summaries, [
    'Automod kick action: spam · Rule: spam',
    'Automod warn action: spam · Rule: spam',
    'Timeout changed: appeal approved · via command',
  ]);
  for (const summary of summaries) assert.doesNotMatch(summary, /kicked|warned|timed out/i, summary);
});

test('Audit Log keeps raw JSON behind a collapsed owner-only Raw toggle and falls back to it for unknown types', async () => {
  const rows = [
    auditRow(1, 'member_ban', { reason: 'Spam', source: 'webui', audit_after_ms: 5 }),
    auditRow(2, 'future_event', { audit_after_ms: 5, detail: 'new' }),
    auditRow(3, 'member_kick', null, { data: 'not json' }),
    ...Array.from({ length: 47 }, (_, i) => auditRow(i + 4, 'future_event', { detail: 'x'.repeat(2000) })),
  ];
  const owner = await auditDetailsView(rows, { owner: true });
  const [known, unknown, broken] = owner.details;
  assert.match(known.firstChild.textContent, /^Banned: Spam · via the Web UI$/);
  assert.equal(unknown.firstChild.textContent, 'No readable summary for this event.');
  assert.equal(broken.firstChild.textContent, 'No readable summary for this event.');
  const disclosures = [...owner.root.querySelectorAll('details.audit-raw')];
  assert.equal(disclosures.length, 50, 'owners get a Raw toggle on every row');
  for (const raw of disclosures) {
    assert.equal(raw.open, false, 'Raw starts collapsed');
    assert.equal(raw.querySelector('summary').textContent, 'Raw');
  }
  const contents = () => [...owner.root.querySelectorAll('.audit-raw pre')].map(pre => pre.textContent);
  assert.equal(contents().length, 0, 'collapsed rows mount no formatted payload');
  assert.equal(owner.rawFormatCount(), 0, 'collapsed rows do no pretty printing');
  const toggle = async (raw, open) => {
    raw.open = open;
    await fire(raw, 'toggle');
  };
  await toggle(disclosures[0], true);
  assert.ok(owner.rawFormatCount() > 0, 'opening a disclosure pretty-prints its payload');
  assert.deepEqual(contents(), ['{\n "reason": "Spam",\n "source": "webui",\n "audit_after_ms": 5\n}']);
  await toggle(disclosures[0], false);
  assert.deepEqual(contents(), []);
  await toggle(disclosures[1], true);
  assert.deepEqual(contents(), ['{\n "audit_after_ms": 5,\n "detail": "new"\n}']);

  // A refresh reorders the selected record and replaces its payload.
  rows.splice(0, 2, auditRow(2, 'future_event', { detail: 'updated' }), rows[0]);
  await fire(cacheRefreshButton(owner.root), 'click');
  assert.equal(owner.requests.length, 2);
  assert.equal(owner.root.querySelector('tbody tr details.audit-raw'), disclosures[1]);
  assert.equal(disclosures[1].open, true);
  assert.equal(disclosures[0].open, false);
  assert.deepEqual(contents(), ['{\n "detail": "updated"\n}']);
  await toggle(disclosures[1], false);
  await toggle(disclosures[2], true);
  assert.deepEqual(contents(), ['not json']);

  const member = await auditDetailsView(rows);
  assert.equal(member.root.querySelector('details.audit-raw'), null, 'only owners see raw JSON');
  assert.equal(member.details[0].textContent, 'No readable summary for this event.');
  assert.doesNotMatch(member.root.querySelector('tbody').textContent, /audit_after_ms|updated/);
});

test('Audit Log names known users and actors beside copyable IDs and filters by them', async () => {
  const rows = [auditRow(1, 'member_ban', { reason: 'Spam', ban_id: 7 }, { user_id: '9007199254740993', actor_id: '77' })];
  const names = { '9007199254740993': { display_name: 'Spammy', username: 'spammer' } };
  const { root, requests } = await auditDetailsView(rows, { names });
  const [, , user, actor] = root.querySelectorAll('tbody tr td');
  assert.equal(user.querySelector('.case-avatar').textContent, 'S');
  assert.match(user.textContent, /Spammy/);
  assert.match(user.textContent, /@spammer/);
  assert.equal(user.querySelector('.id-chip code').textContent, '9007199254740993');
  assert.ok(user.querySelector('button[aria-label="Copy user ID 9007199254740993"]'));
  assert.match(actor.textContent, /Unknown user/);
  assert.equal(actor.querySelector('.id-chip code').textContent, '77');
  await fire(user.querySelector('a[aria-label^="Filter by user Spammy"]'), 'click');
  assert.equal(requests.at(-1).get('subject'), '9007199254740993');
  await fire(root.querySelector('tbody tr td:nth-child(4) a[aria-label^="Filter by actor"]'), 'click');
  assert.equal(requests.at(-1).get('actor'), '77');
  assert.equal(requests.at(-1).get('subject'), null);

  const bans = [];
  const opened = harness(async (url) => {
    const { searchParams, pathname } = new URL(url, 'file:///');
    if (pathname.endsWith('/bans')) bans.push(searchParams);
    return response(pathname.endsWith('/events') ? { events: rows, names, next_cursor: null } : { bans: [], moderators: [], names: {} });
  });
  const view = auditLogView(opened);
  await settle();
  await fire(findNode(view, node => node.localName === 'button' && node.textContent === 'View ban'), 'click');
  await settle();
  assert.equal(opened.app.state.tab, 'bans');
  assert.equal(bans.at(-1).get('subject'), '9007199254740993');
  const location = new URLSearchParams(opened.location.search);
  assert.equal(location.get('list'), 'bans');
  assert.equal(location.get('subject'), '9007199254740993');
  assert.equal(location.has('event'), false);
});

function pageSizeFixture(list, count = 1037) {
  return (query) => {
    const offset = Number(query.get('after')?.split(':')[1] || 0);
    const end = Math.min(count, offset + Number(query.get('limit')));
    const rows = Array.from({ length: end - offset }, (_, i) => {
      const id = offset + i + 1;
      if (list === 'events') return { id, user_id: String(id), event_type: 'member_ban', created_at: '2026-01-01T00:00:00Z' };
      return list === 'cases' ? id.toString(16).padStart(32, '0') : {
        id, user_id: String(id), display_name: `Member ${id}`, user_name: `User ${id}`, is_current: true,
      };
    });
    return { [list]: rows, total: count, next_cursor: end < count ? `cursor:${end}` : null };
  };
}

const listTable = (root) => root.querySelector('table:has(th[aria-sort])');
const moderationListViews = [['cases', casesView], ['bans', bansView], ['members', memberView]];
for (const [list, view] of moderationListViews) {
  test(`${list} page size persists across search, sort, filters, paging and navigation`, async () => {
    const storage = new Map();
    const requests = [];
    const fixture = pageSizeFixture(list, 137);
    const fetchPage = async (url) => {
      const { searchParams, pathname } = new URL(url, 'file:///');
      if (!pathname.endsWith(`/${list}`)) return response({});
      requests.push(searchParams);
      return response(fixture(searchParams));
    };
    const h = harness(fetchPage, storage);
    const root = await view(h);
    await settle();
    const size = () => memberLabelled(root, 'Rows per page');
    const button = (label) => [...root.querySelectorAll('button')].find(node => node.textContent === label);
    const selectedUrlSize = () => new URLSearchParams(h.location.search).get('page_size');
    assert.deepEqual([...size().options].map(option => option.textContent), ['50', '100', '250', '500', '1000', 'All']);
    assert.equal(requests.at(-1).get('limit'), '50');
    size().value = '100';
    await fire(size(), 'change');
    assert.equal(requests.at(-1).get('limit'), '100');
    assert.equal(listTable(root).tBodies[0].rows.length, 100);
    assert.equal(selectedUrlSize(), '100');
    await fire(button('Next page'), 'click');
    assert.equal(requests.at(-1).get('after'), 'cursor:100');
    assert.equal(listTable(root).tBodies[0].rows.length, 37);
    assert.equal(size().value, '100');

    await fire(listTable(root).querySelector('thead button'), 'click');
    assert.equal(requests.at(-1).get('after'), null);
    const date = root.querySelector('input[type="date"]');
    date.value = '2026-01-02';
    await fire(date, 'change');
    assert.equal(requests.at(-1).get('from'), date.value);
    const search = root.querySelector('input[type="search"]');
    search.value = 'fixture';
    await fire(search, 'input');
    await [...h.timers.values()].find(timer => timer.delay === 300).fn();
    assert.equal(requests.at(-1).get('q'), 'fixture');
    await fire(button('Clear filters'), 'click');
    assert.equal(requests.at(-1).get('q'), null);
    assert.equal(requests.at(-1).get('limit'), '100');
    assert.equal(selectedUrlSize(), '100');
    assert.equal(size().value, '100');

    const restored = harness(fetchPage, storage);
    await view(restored);
    await settle();
    assert.equal(requests.at(-1).get('limit'), '100', 'local preference');
    assert.equal(new URLSearchParams(restored.location.search).get('page_size'), '100');
    const bookmarked = harness(fetchPage, storage);
    bookmarked.location.search = `?list=${list}&guild=${bookmarked.app.state.guildId}&page_size=250`;
    if (list !== 'cases') bookmarked.location.search += `&case=${CASE_ID}`;
    await view(bookmarked);
    await settle();
    assert.equal(requests.at(-1).get('limit'), '250', 'URL overrides saved preference');
    assert.equal(new URLSearchParams(bookmarked.location.search).has('case'), false, 'non-Cases lists discard a stray case parameter');
    const otherList = list === 'bans' ? casesView : bansView;
    const other = await otherList(restored);
    assert.equal(memberLabelled(other, 'Rows per page').value, '50');
  });

}

for (const [list, view] of [...moderationListViews, ['events', auditLogView]]) {
  test(`${list} windows large selections and loads All in bounded cursor pages`, async () => {
    const requests = [];
    const fixture = pageSizeFixture(list);
    const h = harness(async (url) => {
      const { pathname, searchParams } = new URL(url, 'file:///');
      if (!pathname.endsWith(`/${list}`)) return response({});
      requests.push([Number(searchParams.get('limit')), searchParams.get('after')]);
      return response(fixture(searchParams));
    });
    h.location.search = `?list=${list}&guild=${h.app.state.guildId}&page_size=500`;
    const root = await view(h);
    await settle();
    const table = () => listTable(root);
    const button = (label) => [...root.querySelectorAll('button')].find(node => node.textContent === label);
    const size = memberLabelled(root, 'Rows per page');
    assert.deepEqual(requests.splice(0), [[250, null], [250, 'cursor:250']]);
    assert.equal(table().getAttribute('aria-rowcount'), '501');
    assert.equal(table().tBodies[0].rows.length, 100);
    await fire(button('Next page'), 'click');
    assert.deepEqual(requests.splice(0), [[250, 'cursor:500'], [250, 'cursor:750']]);
    assert.equal(table().getAttribute('aria-rowcount'), '501');
    size.value = '1000';
    await fire(size, 'change');
    assert.deepEqual(requests.splice(0), [[250, null], [250, 'cursor:250'], [250, 'cursor:500'], [250, 'cursor:750']]);
    assert.equal(table().getAttribute('aria-rowcount'), '1001');
    size.value = 'all';
    await fire(size, 'change');
    assert.deepEqual(requests.splice(0),
      [[250, null], [250, 'cursor:250'], [250, 'cursor:500'], [250, 'cursor:750'], [250, 'cursor:1000']]);
    assert.match(root.textContent, /1,037/);
    assert.equal(table().getAttribute('aria-rowcount'), '1038');
    assert.equal(button('Next page').disabled, true);
    const positions = [...table().tBodies[0].rows].map(row => Number(row.getAttribute('aria-rowindex')));
    for (let offset = 100; offset < 1037; offset += 100) {
      await fire(button('Next rows'), 'click');
      positions.push(...[...table().tBodies[0].rows].map(row => Number(row.getAttribute('aria-rowindex'))));
    }
    assert.deepEqual(positions, Array.from({ length: 1037 }, (_, i) => i + 2));
    assert.equal(button('Next rows').getAttribute('aria-disabled'), 'true');
    assert.equal(table().tBodies[0].rows.length, 37);
    await fire(button('Previous rows'), 'click');
    assert.equal(table().tBodies[0].rows[0].getAttribute('aria-rowindex'), '902');
  });

  test(`${list} cancels a partially loaded page and ignores the late response`, async () => {
    const fixture = pageSizeFixture(list, 251);
    let unblock, pendingSignal;
    const h = harness(async (url, options) => {
      const { pathname, searchParams } = new URL(url, 'file:///');
      if (!pathname.endsWith(`/${list}`)) return response({});
      const page = response(fixture(searchParams));
      if (searchParams.has('after') && !unblock) {
        pendingSignal = options.signal;
        return new Promise(resolve => { unblock = () => resolve(page); });
      }
      return page;
    });
    h.location.search = `?list=${list}&guild=${h.app.state.guildId}&page_size=all`;
    const root = await view(h);
    await settle();
    const button = (label) => [...root.querySelectorAll('button')].find(node => node.textContent === label);
    assert.match(root.textContent, /250 rows loaded/);
    await fire(button('Cancel loading'), 'click');
    assert.equal(pendingSignal.aborted, true);
    assert.match(root.textContent, /Loading canceled/);
    unblock();
    await settle();
    assert.match(root.textContent, /Loading canceled/);
    assert.equal(button('Next page').disabled, true);
    await fire(button('Refresh'), 'click');
    assert.equal(listTable(root).tBodies[0].rows.length, 251);
  });
}

test('Cases rows open on click while their own buttons keep their action', async () => {
  const { calls, fetchImpl } = caseFixture();
  const h = harness(fetchImpl);
  const root = await casesView(h);
  await settle();
  const row = root.querySelector('tbody tr');
  assert.ok(row.classList.contains('case-row'));
  await fire(row.querySelectorAll('td')[3], 'click', {});
  await settle();
  assert.ok(caseDialog(h), 'clicking the row opens the case');
  assert.equal(calls.filter(c => c.url.endsWith(`/cases/${CASE_ID}`)).length, 1);
});

test('Cases filters send exact filters, restart at the first page and hide for removed records', async () => {
  const { calls, fetchImpl } = caseFixture({
    '/members': () => response({ members: [{ user_id: CASE_MODERATOR, display_name: 'Kit Mod' }], next_cursor: null }),
  });
  const h = harness(fetchImpl);
  const root = await casesView(h);
  await settle();
  const lists = () => calls.filter(c => new URL(c.url, 'https://fixture.test').pathname.endsWith('/cases')).map(c => new URL(c.url, 'https://fixture.test').searchParams);
  const filters = root.querySelector('.list-filters');
  assert.ok(filters.hasAttribute('data-no-draft'));
  const [action, outcome] = filters.querySelectorAll('select');
  action.value = 'ban';
  await fire(action, 'change');
  assert.equal(lists().at(-1).get('action'), 'ban');
  assert.equal(lists().at(-1).has('after'), false);
  outcome.value = 'failed';
  await fire(outcome, 'change');
  assert.equal(lists().at(-1).get('outcome'), 'failed');
  // Subject by pasted ID, moderator by member search.
  const [subject, moderator] = filters.querySelectorAll('input[type="text"]');
  subject.value = CASE_SUBJECT;
  await fire(subject, 'input');
  await fire(subject, 'keydown', { key: 'Enter' });
  assert.equal(lists().at(-1).get('subject'), CASE_SUBJECT);
  moderator.value = 'Kit';
  await fire(moderator, 'input');
  await settleMemberSearch(h);
  const search = calls.filter(c => new URL(c.url, 'https://fixture.test').pathname.endsWith('/members')).at(-1);
  assert.equal(new URL(search.url, 'https://fixture.test').searchParams.get('status'), 'all', 'banned and departed members can be picked');
  await fire(findNode(filters, n => n.localName === 'button' && /Kit Mod/.test(n.textContent)), 'click', {});
  assert.equal(lists().at(-1).get('actor'), CASE_MODERATOR);
  assert.equal(h.app.isDirty(), false, 'filters are not unsaved edits');
  await fire(findNode(root, n => n.localName === 'button' && n.textContent === 'Clear filters'), 'click', {});
  for (const key of ['action', 'outcome', 'subject', 'actor']) assert.equal(lists().at(-1).has(key), false, key);
  await fire(findNode(root, n => n.textContent === 'Removed records / retry cleanup'), 'click', {});
  assert.equal(root.querySelector('.list-filters'), null);
  assert.equal(lists().at(-1).get('removed'), 'true');
});

test('Cases maps sortable headers and a bookmarked filtered view to the API', async () => {
  const { calls, fetchImpl } = caseFixture();
  const h = harness(fetchImpl);
  const root = await casesView(h);
  const lists = () => calls.map(call => new URL(call.url, 'https://fixture.test'))
    .filter(url => url.pathname.endsWith('/cases')).map(url => url.searchParams);
  assert.equal(lists().at(-1).get('sort'), 'date');
  assert.equal(lists().at(-1).get('dir'), 'desc');
  assert.match(root.querySelector('th[aria-sort="descending"]').textContent, /Newest first/);
  for (const [label, sort] of [['Case', 'case'], ['Action', 'action'], ['Outcome', 'outcome'], ['Subject', 'subject'], ['Moderator', 'actor'], ['When', 'date']]) {
    const button = [...root.querySelectorAll('thead button')].find(node => node.textContent === label);
    await fire(button, 'click');
    assert.equal(lists().at(-1).get('sort'), sort);
    assert.equal(lists().at(-1).get('dir'), sort === 'date' ? 'desc' : 'asc');
    assert.equal(lists().at(-1).has('after'), false);
    await fire(button, 'click');
    assert.equal(lists().at(-1).get('dir'), sort === 'date' ? 'asc' : 'desc');
  }

  const bookmarked = harness(fetchImpl);
  const guild = bookmarked.app.state.guilds[1].id;
  bookmarked.location.search = `?list=cases&guild=${guild}&sort=subject&dir=desc&q=review%25&from=2026-01-02&to=2026-01-03&outcome=failed`;
  const { me, guilds } = bookmarked.app.state;
  bookmarked.app.handleAuthLoss({ status: 401 });
  await settle();
  const login = bookmarked.document.getElementById('login-link');
  login.addEventListener('click', event => event.preventDefault());
  await fire(login, 'click', { button: 0 });
  bookmarked.location.search = '';
  Object.assign(bookmarked.app.state, { me, guilds });
  bookmarked.app.restoreWorkspace();
  assert.equal(bookmarked.app.state.guildId, guild);
  assert.equal(bookmarked.app.state.tab, 'cases');
  const restored = await casesView(bookmarked);
  assert.equal(restored.querySelector('th[aria-sort="descending"]').textContent, 'Subject');
  assert.equal(restored.querySelector('input[type="search"]').value, 'review%');
  for (const [key, value] of Object.entries({
    sort: 'subject', dir: 'desc', q: 'review%', from: '2026-01-02', to: '2026-01-03', outcome: 'failed',
  })) assert.equal(lists().at(-1).get(key), value, key);
});

test('Cases opens the case linked from an automod cleanup after sign-in', async () => {
  const { calls, fetchImpl } = caseFixture();
  const h = harness(fetchImpl, new Map([['jmodguard.list-page-size.cases', '100']]));
  const { me, guilds, guildId } = h.app.state;
  h.location.search = `?list=cases&guild=${guildId}&case=${CASE_ID}`;
  h.app.handleAuthLoss({ status: 401 });
  await settle();
  const login = h.document.getElementById('login-link');
  login.addEventListener('click', event => event.preventDefault());
  await fire(login, 'click', { button: 0 });
  h.location.search = '';
  Object.assign(h.app.state, { me, guilds });
  h.app.restoreWorkspace();
  const root = await casesView(h);
  await settle();
  assert.ok(caseDialog(h), 'the case dialog opens');
  assert.equal(calls.filter(c => c.url.endsWith(`/guilds/${guildId}/cases/${CASE_ID}`)).length, 1);
  const query = () => new URLSearchParams(h.location.search);
  assert.equal(query().get('page_size'), '100', 'the mount canonicalized the URL');
  assert.equal(query().get('case'), CASE_ID);
  const caseLink = h.location.search;
  await fire(iconAction(caseDialog(h), 'Close case'), 'click');
  assert.equal(query().has('case'), false, 'dismissal removes the case from the list URL');
  await fire(root.querySelector('thead button'), 'click');
  const date = root.querySelector('input[type="date"]');
  date.value = '2026-01-02';
  await fire(date, 'change');
  await fire(findNode(root, n => n.localName === 'button' && n.textContent === 'Clear filters'), 'click');
  assert.equal(query().get('sort'), 'case');
  assert.equal(query().has('from'), false);
  assert.equal(query().has('case'), false, 'filter and sort writes keep the list link');
  assert.ok(calls.filter(c => c.url.includes('/cases?')).every(c => !new URLSearchParams(c.url.split('?')[1]).has('case')));
  const reopened = harness(fetchImpl);
  reopened.location.search = caseLink;
  reopened.app.restoreWorkspace();
  await casesView(reopened);
  assert.ok(caseDialog(reopened), 'the copied case URL still reopens the case');
});

test('Cases resets its filters, sort and pending search on a server switch', async () => {
  const { h, calls, trigger, options } = await switcherHarness(switcherGuilds);
  const [first, second] = switcherGuilds;
  h.location.search = `?list=cases&guild=${first.id}&sort=action&dir=asc&q=first&outcome=failed&case=${CASE_ID}`;
  const root = await casesView(h);
  const search = root.querySelector('input[type="search"]');
  assert.equal(search.value, 'first');
  search.value = 'pending first';
  await fire(search, 'input');
  assert.ok([...h.timers.values()].some(timer => timer.delay === 300));

  await fire(trigger(), 'click');
  await fire(options()[1], 'click');
  const request = calls.findLast(call => call.startsWith(`POST /api/guilds/${second.id}/cases?`));
  assert.ok(request, 'the new guild loads Cases');
  const query = new URLSearchParams(request.split('?')[1]);
  assert.equal(query.get('sort'), 'date');
  assert.equal(query.get('dir'), 'desc');
  assert.equal(query.has('q'), false);
  assert.equal(query.has('outcome'), false);
  assert.equal(h.document.querySelector('#content input[type="search"]').value, '');
  assert.equal(new URLSearchParams(h.location.search).get('list'), 'cases');
  assert.equal(new URLSearchParams(h.location.search).get('guild'), second.id);
  assert.equal(new URLSearchParams(h.location.search).has('case'), false);
  assert.equal([...h.timers.values()].some(timer => timer.delay === 300), false);
});

test('Cases restores pending search after reauthentication before debounce', async () => {
  const { calls, fetchImpl } = caseFixture();
  const h = harness(fetchImpl);
  const { me, guilds, guildId } = h.app.state;
  h.location.search = `?list=cases&guild=${guildId}&q=previous&outcome=failed`;
  const root = await casesView(h);
  const search = root.querySelector('input[type="search"]');
  assert.equal(search.value, 'previous');
  search.value = '  pending review %  ';
  await fire(search, 'input');
  const listRequests = () => calls.filter(call => call.url.split('?')[0].endsWith('/cases'));
  assert.equal(listRequests().length, 1, 'typing has not issued a request yet');

  h.app.handleAuthLoss({ status: 401 });
  await settle();
  const login = h.document.getElementById('login-link');
  login.addEventListener('click', event => event.preventDefault());
  await fire(login, 'click', { button: 0 });
  assert.equal(listRequests().length, 1, 'saving the search does not request a page');
  h.location.search = '';
  Object.assign(h.app.state, { me, guilds });
  h.app.restoreWorkspace();
  const restored = await casesView(h);
  assert.equal(restored.querySelector('input[type="search"]').value, 'pending review %');
  const query = new URLSearchParams(listRequests().at(-1).url.split('?')[1]);
  assert.equal(query.get('q'), 'pending review %');
  assert.equal(query.get('outcome'), 'failed');
});

test('Case file links filter to the member\'s other cases and open their Members page', async () => {
  const { calls, fetchImpl } = caseFixture({ '/members': () => response({ members: [], next_cursor: null }), '/member-sync': () => response({ status: 'complete' }) });
  const h = harness(fetchImpl);
  h.app.state.config = { enrollment_id: 'membership' };
  const root = await casesView(h);
  await settle();
  const openCase = async () => {
    await fire(findNode(h.document, n => n.getAttribute?.('aria-label') === `Open case ${CASE_ID}`), 'click', {});
    await settle();
  };
  await openCase();
  await fire(findNode(caseDialog(h), n => n.localName === 'button' && n.textContent === 'Their other cases'), 'click', {});
  await settle();
  assert.equal(caseDialog(h), null);
  const lastList = () => new URL(calls.filter(c => new URL(c.url, 'https://fixture.test').pathname.endsWith('/cases')).at(-1).url, 'https://fixture.test').searchParams;
  assert.equal(lastList().get('subject'), CASE_SUBJECT);
  assert.equal(new URLSearchParams(h.location.search).has('case'), false, 'the filtered list has its own URL');
  assert.match(textOf(root.querySelector('.list-filters')), /Spammy/, 'the filter chip names the member');
  await openCase();
  await fire(findNode(caseDialog(h), n => n.localName === 'button' && n.textContent === 'Their other actions'), 'click', {});
  await settle();
  assert.equal(lastList().get('actor'), CASE_MODERATOR);
  assert.equal(lastList().has('subject'), false, 'the link shows all of their actions, not the earlier subject filter');
  await openCase();
  await fire(findNode(caseDialog(h), n => n.localName === 'button' && n.textContent === 'Member page'), 'click', {});
  await settle();
  assert.equal(h.app.state.tab, 'members');
  assert.equal(caseDialog(h), null);
  const members = calls.filter(c => new URL(c.url, 'https://fixture.test').pathname.endsWith('/members')).at(-1);
  const query = new URL(members.url, 'https://fixture.test').searchParams;
  assert.equal(query.get('q'), CASE_SUBJECT);
  assert.equal(query.get('status'), 'all', 'banned or departed subjects are found too');
});

test('Bot actions cancel controls are gray x-circle icons', async () => {
  const h = harness(async () => response([queuedAction(), { ...queuedAction('running'), id: 'log-run', action: { kind: 'set_log_channel', event: 'member_join', channel_id: '1' } }]));
  h.app.state.config = { enrollment_id: 'membership' };
  const panel = h.app.tabActions();
  await settle();
  assertIconAction(iconAction(panel, 'Cancel'), 'cancel', 'Cancel');
  assertIconAction(iconAction(panel, 'Force cancel'), 'cancel', 'Force cancel');
  assert.equal(assertIconRows(panel), 2);
});

test('Known spam and Badwords remove icons keep owner-only global rows', () => {
  const config = () => ({
    rules: [],
    known_spam: [
      { id: 1, guild_id: '987654321098765432', kind: 'url', value: 'tinyurl.com/*' },
      { id: 2, guild_id: '0', kind: 'sample', value: 'global sample' },
    ],
    badwords: [
      { id: 3, guild_id: '987654321098765432', word: 'scam', valid: true },
      { id: 4, guild_id: '0', word: 'global', valid: true },
    ],
  });
  for (const owner of [false, true]) {
    const h = harness();
    h.app.state.me.is_bot_owner = owner;
    h.app.state.config = config();
    const spam = h.app.tabKnownSpam();
    assert.equal(assertIconRows(spam), owner ? 2 : 1);
    for (const button of spam.querySelectorAll('tbody button')) assertIconAction(button, 'remove', 'Remove');
    assert.equal(/Owner only/.test(textOf(spam)), !owner);
    h.app.state.config = config();
    h.app.navigate('badwords');
    const words = h.nodes.get('#content');
    assert.equal(assertIconRows(words), owner ? 2 : 1);
    for (const button of words.querySelectorAll('tbody button')) assertIconAction(button, 'remove', 'Remove');
    assert.equal(/Owner only/.test(textOf(words)), !owner);
  }
});

test('Known-bad image removal is a red trash icon that keeps its confirmation and busy state', async () => {
  const hash = 'ab'.repeat(32), prompts = [];
  let finish;
  const h = harness(async (url, options) => options.method === 'DELETE'
    ? new Promise(resolve => { finish = () => resolve(response({ ok: true })); })
    : response({ enrollment_id: 'fixture-membership', known_bad_images: [] }),
  new Map(), new Map(), message => { prompts.push(message); return true; });
  h.app.state.config = { enrollment_id: 'fixture-membership', known_bad_images: [{ hash, added_at: '2026-01-01', added_via: 'webui', actor: 'unknown' }] };
  h.app.navigate('known-bad-images');
  const panel = h.nodes.get('#content');
  const remove = iconAction(panel, 'Remove');
  assertIconAction(remove, 'remove', 'Remove');
  assert.equal(assertIconRows(panel), 1);
  assert.equal(remove.disabled, false);
  await fire(remove, 'click', {});
  assert.deepEqual(prompts, [`Remove SHA-256 ${hash}?`]);
  assert.equal(h.app.isBusy(), true);
  assert.equal(remove.disabled, true, 'the shared ActionButton busy path disables the icon action');
  finish();
  await settle();
  assert.equal(h.app.isBusy(), false);
});

test('Commands lists the status aliases in a read-only system admin group', () => {
  const h = harness();
  h.app.state.config = {
    settings: { prefix: "?" },
    commands: [
      { name: 'ping', effective: commandFixture('ping', { kind: 'help' }) },
      builtinRecord(commandFixture('stats', { kind: 'stats' }, { aliases: ['status'] }), { system_admin_only: true }),
    ],
  };
  h.app.navigate('commands');
  const commands = h.nodes.get('#content');
  const group = commands.querySelector('section[aria-labelledby="system-admin-commands"]');
  assert.match(textOf(group), /System admin only/);
  assert.match(textOf(group), /\?stats, \?status/);
  assert.equal(group.querySelector('button, input, a'), null);
  const table = commands.querySelector('.commands-table');
  assert.match(textOf(table), /ping/);
  assert.doesNotMatch(textOf(table), /stats|status/);
  assertIconAction(iconAction(table, 'Edit'), 'edit', 'Edit');
});

test('Commands and Automod rules edit with blue pencils and remove steps with red trash icons', async () => {
  const h = harness();
  h.app.state.config = { commands: [{ name: 'ping', scope: 'guild', effective: { name: 'ping', category: 'utility', description: 'Ping', permission: 'everyone', enabled: true } }] };
  h.app.navigate('commands');
  const commands = h.nodes.get('#content');
  assertIconAction(iconAction(commands, 'Inspect ping'), 'view', 'Inspect ping');
  assertIconAction(iconAction(commands, 'Edit'), 'edit', 'Edit');
  assert.equal(assertIconRows(commands), 2);
  const editor = await h.app.editCommand(null);
  const add = findNode(editor, n => n.localName === 'button' && n.textContent === '+ add step');
  await fire(add, 'click', {});
  assertIconAction(iconAction(editor, 'Remove step 2'), 'remove', 'Remove step 2');

  const limited = harness();
  limited.app.state.guilds[0].access = 'settings';
  limited.app.state.config = h.app.state.config;
  limited.app.navigate('commands');
  assert.equal(iconAction(limited.nodes.get('#content'), 'Edit'), null, 'command edits stay with Manage Server');

  const rules = harness();
  const rule = { name: 'Flood', rule_id: 'flood', description: 'Flood', effective: { enabled: true, params: {}, actions: [{ at: 1, action: 'warn' }] } };
  rules.app.state.config = { rules: [rule] };
  rules.app.navigate('rules');
  assertIconAction(iconAction(rules.nodes.get('#content'), 'Edit'), 'edit', 'Edit');
  const ruleEditor = await rules.app.editRule(rule);
  assertIconAction(iconAction(ruleEditor, 'Remove action 1'), 'remove', 'Remove action 1');
});

test('Templates keep only form-footer text buttons and Settings role rows remove with icons', async () => {
  const h = harness(async (url, options) => {
    if (url.endsWith('/access-roles?include_case_delete_roles=true') && options.method === 'POST') return response({ roles: [{ role_id: '111111111111111111', level: 'dashboard' }], case_delete_roles: [], revision: 'r1' });
    return response({});
  });
  h.app.state.config = { templates: [{ event: 'member_join', global: 'Hi {user}', guild_override: null, effective: 'Hi {user}' }] };
  const templates = h.app.tabTemplates();
  // Click-to-insert variable chips (#619) edit the text; they are not row actions.
  const buttons = [...templates.querySelectorAll('button:not(.template-var-chip)')];
  assert.ok(buttons.length > 0);
  for (const button of buttons) assert.ok(button.closest('.editor-footer'), `template action outside the form footer: ${button.textContent}`);
  for (const chip of templates.querySelectorAll('.template-var-chip')) assert.ok(chip.closest('.template-variables'));

  h.app.state.config = { settings: { prefix: '!', bot_name: 'Guard' }, settings_override: {}, global_settings: { prefix: '/' } };
  h.app.state.tab = 'settings';
  h.app.tabSettings();
  await settle();
  const row = h.document.querySelector('.access-role-row');
  assertIconAction(iconAction(row, 'Remove role'), 'remove', 'Remove role');
  for (const button of h.document.querySelectorAll('.access-role-row button')) assert.ok(button.classList.contains('mantine-ActionIcon-root'));
});

test('Bot servers removal is a red leave icon', async () => {
  const h = ownerHarness(async () => response({ servers: [directoryServer] }));
  const panel = h.app.TabOwnerServers();
  await settle();
  assertIconAction(iconAction(panel, 'Remove'), 'leave', 'Remove');
  assert.equal(assertIconRows(panel), 1);
});

test('every sidebar item shows its colored SVG icon beside its unchanged label', () => {
  const labels = {
    dashboard: 'Dashboard', analytics: 'Analytics', cases: 'Cases', bans: 'Bans', members: 'Members',
    actions: 'Bot actions', events: 'Audit Log', deletions: 'Deletions', rules: 'Automod Rules', badwords: 'Badwords',
    'known-spam': 'Known spam', 'known-bad-images': 'Known-bad images', settings: 'Settings',
    logchannels: 'Log Channels', commands: 'Commands', templates: 'Templates',
    servers: 'Bot servers', 'system-log-channels': 'System log channels', 'server-admins': 'Server admins',
    resources: 'Bot Resources', usage: 'Database Usage', 'platform-analytics': 'Platform analytics',
    'owner-deletions': 'Deletions (all servers)',
    'system-admins': 'System admins',
  };
  const h = ownerHarness(async () => response({ servers: [] }));
  h.app.state.guilds[0].can_handle_deletions = true;
  const hubSeeds = ['dashboard', 'analytics', 'rules', 'bans', 'servers'];
  const seen = new Map();
  for (const seed of hubSeeds) {
    h.app.navigate(seed);
    for (const item of h.document.querySelectorAll('#hub-nav [data-tab], #tabs [data-tab]')) {
      const tab = item.getAttribute('data-tab');
      if (seen.has(tab)) continue;
      seen.set(tab, item);
      if (item.closest('#tabs')) {
        assert.equal(item.textContent, labels[tab], `${tab} keeps its label and no glyph`);
      }
      const icons = item.querySelectorAll('svg');
      assert.equal(icons.length, 1, `${tab} has one icon`);
      const [icon] = icons;
      assert.equal(icon.getAttribute('aria-hidden'), 'true');
      assert.ok(icon.classList.contains('nav-icon'));
      assert.equal(icon.getAttribute('data-icon'), iconSet.NAV_ICONS[tab].icon, tab);
      assert.ok(icon.classList.contains(`icon-${iconSet.NAV_ICONS[tab].intent}`), `${tab} keeps its meaning color`);
    }
    assert.doesNotMatch((h.document.querySelector('#tabs') ?? h.document.querySelector('#hub-nav')).textContent, /[^\x20-\x7E]/, 'no emoji or glyph characters in the menu');
  }
  assert.deepEqual([...seen.keys()].sort(), Object.keys(labels).sort());
  h.app.navigate('bans');
  const active = h.document.querySelector('#tabs [aria-current="page"]');
  assert.equal(active.getAttribute('data-tab'), 'bans');
  assert.equal(active.querySelector('svg.nav-icon').getAttribute('data-icon'), 'hammer', 'the active item still shows its icon');
  assert.ok(active.querySelector('svg.nav-icon').classList.contains('icon-danger'));
});

// Sentinel Fleet Workbench: hubs group pages by purpose and current role; every page keeps its tab route.
test('sidebar groups pages by purpose and current role', async () => {
  const collectHubs = (h) => {
    const result = [];
    const hubIds = [...h.document.querySelectorAll('#hub-nav [data-hub]')].map(btn => btn.dataset.hub);
    for (const id of hubIds) {
      const btn = h.document.querySelector(`#hub-nav [data-hub="${id}"]`);
      if (btn.dataset.tab) {
        result.push([id, btn.dataset.tab]);
      } else {
        const seed = { analytics: 'analytics', config: 'rules', records: 'events', fleet: 'servers' }[id];
        h.app.navigate(seed);
        result.push([id, ...[...h.document.querySelectorAll('#tabs [data-tab]')].map(item => item.getAttribute('data-tab'))]);
      }
    }
    return result;
  };
  const owner = ownerHarness(async () => new Promise(() => {}));
  owner.app.state.guilds[0].can_handle_deletions = true;
  owner.app.navigate('dashboard');
  assert.deepEqual(collectHubs(owner), [
    ['command', 'dashboard'],
    ['analytics', 'analytics', 'platform-analytics', 'resources', 'usage'],
    ['config', 'rules', 'badwords', 'known-spam', 'known-bad-images', 'commands', 'templates', 'logchannels', 'settings'],
    ['records', 'events', 'bans', 'members', 'actions', 'cases', 'deletions'],
    ['fleet', 'servers', 'system-log-channels', 'server-admins', 'owner-deletions', 'system-admins'],
  ]);
  for (const [hubId, ...tabs] of collectHubs(owner)) {
    await fire(owner.document.querySelector(`#hub-nav [data-hub="${hubId}"]`), 'click');
    for (const tab of tabs) {
      const el = owner.document.querySelector(`#tabs [data-tab="${tab}"]`) ?? owner.document.querySelector(`#hub-nav [data-tab="${tab}"]`);
      await fire(el, 'click');
      assert.equal(owner.app.state.tab, tab, `${tab} stays reachable`);
    }
  }
  const readOnly = harness(async () => response({}));
  readOnly.app.state.guilds[0].access = 'dashboard';
  readOnly.app.state.config = null;
  readOnly.app.navigate('dashboard');
  assert.deepEqual(collectHubs(readOnly), [
    ['command', 'dashboard'],
    ['analytics', 'analytics'],
    ['records', 'events', 'bans', 'members', 'actions', 'cases'],
  ], 'read-only access shows no Configuration or Fleet hub');
});

test('the Web UI draws SVG icons, never emoji or glyph icons', () => {
  // Emoji, pictographs, and the whole arrow, technical, geometric, symbol and dingbat blocks the
  // old glyph icons came from. No arrow is exempt: the Dashboard's text arrows became SVGs (#608).
  const glyph = /[\p{Extended_Pictographic}\p{Emoji_Presentation}←-⇿∀-⋿⌀-⏿■-◿☀-➿⬀-⯿\u{1F100}-\u{1F1FF}]/u;
  for (const arrow of ['\u2190', '\u2192', '\u2197', '\u21BB', 'h("span", { "aria-hidden": "true" }, "\u2192")', '"Review protection \u2192"'])
    assert.ok(glyph.test(arrow), `the scan flags ${JSON.stringify(arrow)}`);
  const read = file => fs.readFileSync(new URL(`../frontend/${file}`, import.meta.url), 'utf8');
  // Sample data shown as-is (a pasteable spam example and a bypass-test placeholder) is not UI chrome,
  // nor are the emoji a command's React step can save (#623).
  const samples = [/^const STOCKS_SPAM_EXAMPLE = .*$/m, /"sample text to test, e\.g\. [^"]*"/, /^const REACT_EMOJI = .*$/m];
  let app = read('app.js');
  for (const sample of samples) {
    assert.match(app, sample, 'sample exclusion still matches its source');
    app = app.replace(sample, '');
  }
  for (const [file, text] of [['app.js', app], ...['administration.js', 'icons.js', 'charts.js', 'appearance.js', 'state.js', 'index.html', 'administration/index.html'].map(file => [file, read(file)])]) {
    const lines = text.split('\n').map((line, index) => [index + 1, line]).filter(([, line]) => glyph.test(line));
    assert.deepEqual(lines, [], `${file} uses emoji or glyph icons`);
  }
});

// #653: display reads render this tab's cached copy at once, then revalidate.
const statValue = (h, label) => [...h.nodes.get('#content').querySelectorAll('.dashboard-stats > .stat')]
  .find((tile) => tile.querySelector('.stat-title').textContent.startsWith(label)).querySelector('.stat-value').textContent;
const lastUpdated = (h) => h.nodes.get('#content').querySelector('.last-updated')?.textContent ?? null;
const dashboardCacheConfig = () => ({ ...configuredDashboard(), enrollment_id: 'membership' });
const readCacheKeys = (session) => [...session.keys()].filter((key) => key.startsWith('jmodguard.read:'));

test('Dashboard counts render from the tab cache on return and reload, then revalidate in the background', async () => {
  const session = new Map();
  let reads = 0, release = null, fail = false;
  const fetchImpl = async (url) => {
    assert.match(url, /\/stats$/);
    reads += 1;
    if (reads > 1) await new Promise((resolve) => { release = resolve; });
    if (fail) throw new Error('offline');
    return response({ events: reads, warns: 0, bans: 0, cases: 0 });
  };
  const h = harness(fetchImpl, new Map(), session);
  h.app.state.config = dashboardCacheConfig();
  h.app.state.tab = 'dashboard';
  h.app.renderTab();
  await settle();
  assert.equal(statValue(h, 'Moderation records'), '1');
  assert.match(lastUpdated(h), /^Last updated /);
  assert.equal(readCacheKeys(session).length, 1, 'this tab keeps the response');

  // Returning shows the cached counts at once while the same read revalidates.
  h.app.navigate('rules');
  await settle();
  h.app.navigate('dashboard');
  assert.equal(statValue(h, 'Moderation records'), '1', 'the first view commit restores the snapshot');
  await settle();
  assert.equal(reads, 2);
  assert.equal(statValue(h, 'Moderation records'), '1', 'no Loading… flash');
  assert.equal(lastUpdated(h), 'Refreshing…');
  release();
  await settle();
  assert.equal(statValue(h, 'Moderation records'), '2');
  assert.match(lastUpdated(h), /^Last updated /);

  // A failed revalidation keeps the last good copy on screen.
  fail = true;
  await fire(h.nodes.get('#refresh-dashboard'), 'click');
  assert.equal(reads, 3);
  release();
  await settle();
  assert.equal(statValue(h, 'Moderation records'), '2');
  assert.match(lastUpdated(h), /^Last updated /);

  // A reload in this tab starts from the stored copy, not from Loading….
  fail = false;
  const reloaded = harness(fetchImpl, new Map(), session);
  reloaded.app.state.config = dashboardCacheConfig();
  reloaded.app.state.tab = 'dashboard';
  reloaded.app.renderTab();
  await settle();
  assert.equal(reads, 4);
  assert.equal(statValue(reloaded, 'Moderation records'), '2');
  assert.equal(lastUpdated(reloaded), 'Refreshing…');
  release();
  await settle();
  assert.equal(statValue(reloaded, 'Moderation records'), '4');

  // Another account in the same tab never sees it, and auth loss clears it.
  const other = harness(fetchImpl, new Map(), session);
  other.app.state.me = { user: { id: '223456789012345678' } };
  other.app.state.config = dashboardCacheConfig();
  other.app.state.tab = 'dashboard';
  other.app.renderTab();
  await settle();
  assert.equal(statValue(other, 'Moderation records'), 'Loading…');
  release();
  await settle();
  assert.equal(readCacheKeys(session).length, 2);
  other.app.handleAuthLoss(new Error('not authenticated'));
  assert.deepEqual(readCacheKeys(session), []);
});

const readRefreshTimers = h => [...h.timers].filter(([, timer]) => timer.delay === 180000);
async function runReadRefresh(h, advanceMs) {
  const [entry] = readRefreshTimers(h);
  assert.ok(entry, 'expected an armed display refresh');
  if (!entry[1].repeating) h.timers.delete(entry[0]);
  h.advanceTime(advanceMs);
  await entry[1].fn();
}

test('cached reads schedule from completion and defer warm hidden revalidation', async () => {
  let reads = 0, release;
  const fetchStats = async (url) => {
    if (String(url).includes('/analytics')) return response({ series: [], heatmap: [] });
    reads += 1;
    if (reads === 1) await new Promise(resolve => { release = resolve; });
    return response({ events: reads, warns: 0, bans: 0 });
  };
  const h = harness(fetchStats);
  h.app.state.config = dashboardCacheConfig();
  h.app.renderTab();
  await settle();
  h.advanceTime(100);
  release();
  await settle();
  await runReadRefresh(h, 180000);
  assert.equal(reads, 2, 'ordinary response latency does not skip the refresh deadline');

  const restored = harness(fetchStats, new Map(), h.session);
  restored.app.state.config = dashboardCacheConfig();
  restored.document.visibilityState = 'hidden';
  restored.app.renderTab();
  await settle();
  assert.equal(statValue(restored, 'Moderation records'), '2');
  assert.equal(reads, 2, 'a warm hidden view renders without starting a refresh');
  restored.document.visibilityState = 'visible';
  restored.document.dispatchEvent(new restored.window.Event('visibilitychange'));
  await settle();
  assert.equal(reads, 3);
  restored.app.navigate('rules');
  await settle();
  assert.equal(readRefreshTimers(restored).length, 0, 'leaving the view clears its refresh');
});

test('a preview keeps live refresh while bypassing the owner display snapshots', async () => {
  const session = new Map();
  const owner = harness(async (url) => response(String(url).includes('/analytics') ? { series: [], heatmap: [] } : { events: 3, warns: 0, bans: 0 }), new Map(), session);
  owner.app.state.config = dashboardCacheConfig();
  owner.app.renderTab();
  await settle();
  const saved = [...session];
  let reads = 0, release;
  const preview = harness(async (url) => {
    if (String(url).includes('/analytics')) return response({ series: [], heatmap: [] });
    if (++reads === 1) await new Promise(resolve => { release = resolve; });
    return response({ events: 7, warns: 0, bans: 0 });
  }, new Map(), session);
  preview.app.state.me.preview = {};
  preview.app.state.config = dashboardCacheConfig();
  preview.app.renderTab();
  await settle();
  assert.equal(statValue(preview, 'Moderation records'), 'Loading…');
  release();
  await settle();
  assert.equal(statValue(preview, 'Moderation records'), '7');
  await runReadRefresh(preview, 180000);
  assert.equal(reads, 2);
  assert.deepEqual([...session], saved);
});

function cacheRefreshButton(panel) {
  return [...panel.querySelectorAll('button')].find((button) => button.textContent === 'Refresh');
}

test('display snapshots stay within the session storage budget across different list filters', async () => {
  const session = new Map();
  let extraSize = 0;
  const h = harness(async (url) => {
    assert.match(url, /\/bans\?/);
    return response({ ...banRows(), details: 'x'.repeat(extraSize) });
  }, new Map(), session);
  const panel = await bansView(h);
  const changeDate = async (day) => {
    const date = panel.querySelector('input[type="date"]');
    date.value = new Date(Date.UTC(2026, 0, day)).toISOString().slice(0, 10);
    await fire(date, 'change');
  }
  for (let day = 1; day <= 33; day++) await changeDate(day);
  assert.equal(readCacheKeys(session).length, 32);
  extraSize = 600_000;
  await changeDate(34);
  await changeDate(35);
  assert.equal(readCacheKeys(session).length, 1, 'two individually cacheable responses exceed the combined budget');
  const recentKey = readCacheKeys(session).at(-1);
  extraSize = 1_100_000;
  await fire(cacheRefreshButton(panel), 'click');
  assert.match(panel.querySelector('tbody').textContent, /Test-User-1/);
  assert.equal(session.has(recentKey), false, 'an oversized response does not persist or leave its superseded copy');
});

// #868: inactive copies kept in memory follow the same aggregate budget as storage.
async function memoryBudgetView() {
  const session = new Map();
  const fixture = { marker: 'Initial', extraSize: 0, hold: false, release: null };
  const h = harness(async (url) => {
    assert.match(url, /\/bans\?/);
    const { marker, extraSize } = fixture;
    if (fixture.hold) await new Promise((resolve) => { fixture.release = resolve; });
    const data = banRows();
    data.bans[0].user_display_name = marker;
    return response({ ...data, details: 'x'.repeat(extraSize) });
  }, new Map(), session);
  const panel = await bansView(h);
  return {
    h,
    fixture,
    table: () => panel.querySelector('tbody').textContent,
    stored: (marker) => [...session.values()].some((value) => value.includes(marker)),
    async changeDate(day, marker, extraSize, hold = false) {
      Object.assign(fixture, { marker, extraSize, hold });
      const date = panel.querySelector('input[type="date"]');
      date.value = new Date(Date.UTC(2026, 0, day)).toISOString().slice(0, 10);
      await fire(date, 'change');
    },
    async finish() {
      fixture.hold = false;
      fixture.release();
      await settle();
    },
  };
}

test('an oversized filtered result is shown complete but not served from memory after navigation', async () => {
  const view = await memoryBudgetView();
  await view.changeDate(1, 'Oversized', 1_100_000);
  assert.match(view.table(), /Oversized/, 'the visible view keeps its complete data');
  await view.changeDate(2, 'Other', 0);
  assert.equal(view.stored('Oversized'), false);
  await view.changeDate(1, 'Replacement', 0, true);
  assert.doesNotMatch(view.table(), /Oversized/, 'an oversized prior value is not served from memory');
  assert.match(view.table(), /Loading/);
  await view.finish();
  assert.match(view.table(), /Replacement/);
});

test('two admissible in-memory display copies over the combined budget evict the older one', async () => {
  const view = await memoryBudgetView();
  await view.changeDate(3, 'First', 600_000);
  await view.changeDate(4, 'Second', 600_000);
  assert.equal(view.stored('First'), false);
  await view.changeDate(3, 'Refetched', 0, true);
  assert.doesNotMatch(view.table(), /First/, 'the older inactive copy is not served from memory');
  assert.match(view.table(), /Loading/);
  await view.finish();
  assert.match(view.table(), /Refetched/);

  // The newer copy is still a warm hit that revalidates.
  await view.changeDate(4, 'Revalidated', 0, true);
  assert.match(view.table(), /Second/, 'the most recent admissible copy renders at once');
  assert.equal(lastUpdated(view.h), 'Refreshing…');
  await view.finish();
  assert.match(view.table(), /Revalidated/);
});

test('a display read too large to serialize is shown fresh and drops its superseded copy', async () => {
  const view = await memoryBudgetView();
  await view.changeDate(5, 'Cached', 0);
  await view.changeDate(6, 'Other', 0);
  assert.equal(view.stored('Cached'), true);
  view.h.failJsonStringify((value) => value?.at !== undefined
    && value?.data?.bans?.[0]?.user_display_name === 'Unserializable');
  await view.changeDate(5, 'Unserializable', 0);
  assert.match(view.table(), /Unserializable/);
  assert.doesNotMatch(view.h.document.body.textContent, /Refresh failed/, 'a cache rejection is not a refresh error');
  assert.equal(view.stored('Cached'), false, 'the superseded stored copy is dropped');

  await view.changeDate(6, 'Elsewhere', 0);
  await view.changeDate(5, 'Again', 0, true);
  assert.doesNotMatch(view.table(), /Cached|Unserializable/, 'no superseded copy is served from memory');
  assert.match(view.table(), /Loading/);
  await view.finish();
  assert.match(view.table(), /Again/);
});

test('a configuration save reclaims display copies when real session storage is full', async () => {
  let saves = 0;
  const h = harness(async (url, opts) => {
    if (url.includes('/bans?')) return response(banRows());
    assert.match(url, /\/settings$/);
    assert.match(opts.headers['x-jmodguard-save'], /^[a-f0-9]{64}$/);
    assert.equal(opts.headers['x-jmodguard-save-lookup'], '0');
    saves++;
    return response({ ok: true });
  }, new Map(), null);
  await bansView(h);
  const storage = h.window.sessionStorage;
  assert.ok(storage.key(0).startsWith('jmodguard.read:'));
  const used = storage.key(0).length + storage.getItem(storage.key(0)).length;
  const receipt = 'unresolved-request-identity';
  storage.setItem(receipt, 'x'.repeat(5_000_000 - used - receipt.length));
  assert.throws(() => storage.setItem('extra', '1'), { name: 'QuotaExceededError' });
  await h.app.api(`/api/guilds/${h.app.state.guildId}/settings`, 'POST', { prefix: '!' });
  assert.equal(saves, 1);
  assert.equal(storage.length, 1);
  assert.equal(storage.key(0), receipt, 'only disposable display copies are evicted');
});

for (const [list, view] of [['bans', bansView], ['events', auditLogView]]) {
  test(`${list} cached rows and cursors belong to the requested page size`, async () => {
    const requests = [];
    const fixture = pageSizeFixture(list, 137);
    let hold = false, release;
    const h = harness(async (url) => {
      const query = new URL(url, 'https://fixture.test').searchParams;
      requests.push(query);
      if (hold && !query.has('after')) await new Promise((resolve) => { release = resolve; });
      return response(fixture(query));
    });
    const panel = await view(h);
    await settle();
    const changeSize = async (value) => {
      const size = memberLabelled(panel, 'Rows per page');
      size.value = value;
      await fire(size, 'change');
    };
    const rows = () => listTable(panel).tBodies[0].rows.length;
    assert.equal(rows(), 50);
    await changeSize('100');
    assert.equal(rows(), 100);
    await changeSize('all');
    assert.equal(rows(), 137);
    assert.equal(readCacheKeys(h.session).length, 3);
    hold = true;
    await changeSize('50');
    assert.equal(rows(), 50);
    assert.equal(lastUpdated(h), 'Refreshing…');
    await fire([...panel.querySelectorAll('button')].find((button) => button.textContent === 'Next page'), 'click');
    assert.equal(requests.at(-1).get('after'), 'cursor:50');
    release();
    await settle();
    const userId = list === 'bans' ? 1 : 2;
    const row = listTable(panel).tBodies[0].rows[0];
    if (list === 'events') {
      assert.equal(row.querySelector('code')?.textContent, '51',
        'a late response from the first page does not replace the current page');
    } else {
      assert.equal(row.cells[userId].textContent, '51',
        'a late response from the first page does not replace the current page');
    }
  });
}

for (const [title, view, data, row] of [
  ['Bans', bansView, banRows(), /Test-User-1/],
  ['Audit log', auditLogView, pageSizeFixture('events', 1)(new URLSearchParams({ limit: '50' })), /member_ban/],
  ['Bot servers', (h) => h.app.TabOwnerServers(), { servers: [directoryServer] }, /Alpha/],
]) {
  test(`${title} preserves cached rows on transient refresh errors and drops them on access denial`, async () => {
    let fail = false, release;
    const h = harness(async () => {
      if (fail === 'offline') {
        await new Promise((resolve) => { release = resolve; });
        throw new Error('offline');
      }
      if (fail === 'denied') {
        const inactive = title === 'Bans';
        return { ok: false, status: inactive ? 409 : 403, headers: { get: () => null },
          text: async () => JSON.stringify({ error: 'Access denied', code: inactive ? 'guild_enrollment_inactive' : undefined }) };
      }
      return response(data);
    });
    h.app.state.me.is_bot_owner = true;
    const panel = await view(h);
    await settle();
    const table = () => panel.querySelector('tbody').textContent;
    const status = () => panel.querySelector('.last-updated')?.textContent;
    assert.match(table(), row);
    fail = 'offline';
    await fire(cacheRefreshButton(panel), 'click');
    assert.match(table(), row);
    assert.equal(status(), 'Refreshing…');
    release();
    await settle();
    assert.match(table(), row);
    assert.match(panel.querySelector('[role="alert"]').textContent, /Refresh failed: offline/);
    assert.match(status(), /^Last updated /);
    fail = 'denied';
    await fire(cacheRefreshButton(panel), 'click');
    assert.doesNotMatch(table(), row);
    assert.match(table(), /Access denied/);
    assert.equal(status(), undefined);
    assert.deepEqual(readCacheKeys(h.session), []);
  });
}

test('sign-out prevents an in-flight display read from restoring the cleared cache', async () => {
  let release;
  const h = harness(async (url) => {
    if (url === '/logout') return { json: async () => ({ return_to: '/' }) };
    assert.match(url, /\/bans\?/);
    return new Promise((resolve) => { release = () => resolve(response(banRows())); });
  });
  await bansView(h);
  assert.ok(release);
  await h.app.logout();
  release();
  await settle();
  assert.deepEqual(readCacheKeys(h.session), []);
});

const readFailure = (status, error, code) => ({
  ok: false, status, headers: { get: () => null }, text: async () => JSON.stringify({ error, code }),
});

test('a new enrollment cannot restore the previous Bans rows or their actions', async () => {
  const session = new Map();
  const previous = harness(async () => response(banRows()), new Map(), session);
  previous.app.state.config = { enrollment_id: 'previous' };
  await bansView(previous);
  assert.equal(readCacheKeys(session).length, 1);

  const current = harness(async (url, opts) => {
    assert.match(url, /\/bans\?/);
    assert.equal(opts.headers['x-jmodguard-enrollment'], 'replacement');
    throw new Error('offline');
  }, new Map(), session);
  current.app.state.config = { enrollment_id: 'replacement' };
  const panel = await bansView(current);
  assert.match(panel.querySelector('tbody').textContent, /offline/);
  assert.doesNotMatch(panel.querySelector('tbody').textContent, /Test-User-1/);
  assert.equal(panel.querySelector('button[aria-label^="Unban"]'), null);
});

test('a real guild denial purges sibling copies and restored moderator identities', async () => {
  const session = new Map();
  const data = { ...banRows(), moderators: [{ id: '1234', name: 'Cached moderator' }] };
  const previous = harness(async (url) => url.endsWith('/stats')
    ? response({ events: 3, warns: 0, bans: 0 })
    : response(data), new Map(), session);
  previous.app.state.config = dashboardCacheConfig();
  previous.app.renderTab();
  await settle();
  await bansView(previous);
  assert.equal(readCacheKeys(session).length, 2);

  let deny;
  const current = harness(async () => new Promise((resolve) => { deny = resolve; }), new Map(), session);
  const panel = await bansView(current);
  const moderator = memberLabelled(panel, 'Moderator');
  assert.match(moderator.textContent, /Cached moderator/);
  deny(readFailure(400, 'you cannot manage this server (needs MANAGE_GUILD permission)', 'guild_access_denied'));
  await settle();
  assert.match(panel.querySelector('tbody').textContent, /cannot manage this server/);
  assert.doesNotMatch(moderator.textContent, /Cached moderator|1234/);
  assert.deepEqual(readCacheKeys(session), []);
});

test('an authorization-only Discord rate limit removes the guild copy', async () => {
  let limited = false;
  const h = harness(async () => limited
    ? readFailure(429, 'Discord rate limited', 'discord_rate_limited')
    : response(banRows()));
  const panel = await bansView(h);
  assert.match(panel.querySelector('tbody').textContent, /Test-User-1/);
  limited = true;
  await fire(cacheRefreshButton(panel), 'click');
  assert.match(panel.querySelector('tbody').textContent, /Discord rate limited/);
  assert.doesNotMatch(panel.querySelector('tbody').textContent, /Test-User-1/);
  assert.deepEqual(readCacheKeys(h.session), []);
});

test('a malformed successful direct read cannot publish a fresh snapshot', async () => {
  let malformed = false;
  const h = harness(async () => malformed ? response({ events: 'invalid' }) : response({ events: 3, warns: 0, bans: 0 }));
  h.app.state.config = dashboardCacheConfig();
  h.app.renderTab();
  await settle();
  const saved = [...h.session];
  const stamp = lastUpdated(h);
  malformed = true;
  await fire(h.nodes.get('#refresh-dashboard'), 'click');
  assert.equal(statValue(h, 'Moderation records'), '3');
  assert.equal(lastUpdated(h), stamp);
  assert.deepEqual([...h.session], saved);
  assert.match(h.nodes.get('#content').querySelector('[role="alert"]').textContent, /invalid display response/);

  const [key] = readCacheKeys(h.session);
  h.session.set(key, JSON.stringify({ at: fixtureClockEpoch(), data: { events: 'invalid' } }));
  const restored = harness(async () => {
    throw new Error('offline');
  }, new Map(), h.session);
  restored.app.state.config = dashboardCacheConfig();
  restored.app.renderTab();
  assert.equal(statValue(restored, 'Moderation records'), 'Loading…', 'an invalid persisted shape is a cache miss');
  await settle();
  assert.equal(statValue(restored, 'Moderation records'), 'Unavailable');
});

for (const [list, view] of [['bans', bansView], ['events', auditLogView]]) {
  test(`${list} retains the last usable snapshot on the API deadline and malformed chunks`, async () => {
    let failure;
    const fixture = pageSizeFixture(list, 1);
    const h = harness(async url => failure ?? response(fixture(new URL(url, 'https://fixture.test').searchParams)));
    const panel = await view(h);
    await settle();
    const table = () => listTable(panel).tBodies[0].textContent;
    const original = table();
    const saved = [...h.session];
    assert.equal(readCacheKeys(h.session).length, 1);
    for (const [badResponse, message] of [
      [readFailure(400, 'List request timed out. Please try again.', 'list_deadline'), /timed out/],
      [{ ok: true, text: async () => '<!doctype html><title>Web UI</title>' }, /invalid display response/],
      [response({ [list]: {} }), /invalid display response/],
    ]) {
      failure = badResponse;
      await fire(cacheRefreshButton(panel), 'click');
      assert.equal(table(), original);
      assert.deepEqual([...h.session], saved);
      assert.match(panel.querySelector('[role="alert"]').textContent, message);
    }
  });

  test(`${list} clamps retained row windows and offers Cancel before the first refresh chunk`, async () => {
    let count = 600, hold = false, finish, canceledSignal;
    const h = harness(async (url, opts) => {
      const query = new URL(url, 'https://fixture.test').searchParams;
      if (hold && !query.has('after')) {
        canceledSignal = opts.signal;
        await new Promise(resolve => { finish = resolve; });
      }
      return response(pageSizeFixture(list, count)(query));
    });
    const panel = await view(h);
    await settle();
    const size = memberLabelled(panel, 'Rows per page');
    size.value = 'all';
    await fire(size, 'change');
    const button = label => [...panel.querySelectorAll('button')].find(node => node.textContent === label);
    for (let step = 0; step < 5; step++) await fire(button('Next rows'), 'click');
    assert.match(panel.textContent, /Showing rows 501–600/);
    hold = true;
    count = 500;
    await fire(button('Refresh'), 'click');
    assert.ok(button('Cancel loading'), 'the first pending chunk can be canceled');
    finish();
    await settle();
    assert.match(panel.textContent, /Showing rows 401–500/);
    assert.equal(listTable(panel).tBodies[0].rows.length, 100);

    await fire(button('Refresh'), 'click');
    await fire(button('Cancel loading'), 'click');
    assert.equal(canceledSignal.aborted, true);
    finish();
    await settle();
    assert.match(panel.textContent, /Loading canceled/);
  });
}

test('automatic Bans pagination preserves active progress and pauses between hidden chunks', async () => {
  let background = false;
  const pending = [];
  const h = harness(async (url, opts) => {
    const query = new URL(url, 'https://fixture.test').searchParams;
    const all = query.get('limit') === '250';
    const payload = pageSizeFixture('bans', background ? 2551 : 260)(query);
    if (background && all) await new Promise(resolve => pending.push({ resolve, signal: opts.signal, after: query.get('after') }));
    return response(payload);
  });
  const panel = await bansView(h);
  const size = memberLabelled(panel, 'Rows per page');
  size.value = 'all';
  await fire(size, 'change');
  background = true;
  await runReadRefresh(h, 180000);
  assert.equal(pending.length, 1);
  for (let page = 0; page < 9; page += 1) {
    h.advanceTime(20000);
    pending[page].resolve();
    await settle();
    assert.equal(pending.length, page + 2);
  }
  const last = pending[9];
  assert.equal(last.after, 'cursor:2250');
  // There must be no second due refresh while the original is making progress.
  assert.equal(readRefreshTimers(h).length, 0);
  h.document.visibilityState = 'hidden';
  h.document.dispatchEvent(new h.window.Event('visibilitychange'));
  h.document.visibilityState = 'visible';
  h.document.dispatchEvent(new h.window.Event('visibilitychange'));
  await settle();
  assert.equal(last.signal.aborted, false);
  assert.equal(pending.length, 10);

  h.document.visibilityState = 'hidden';
  h.document.dispatchEvent(new h.window.Event('visibilitychange'));
  // The in-flight chunk may finish, but the next one waits for visibility.
  last.resolve();
  await settle();
  assert.equal(pending.length, 10);
  h.document.visibilityState = 'visible';
  h.document.dispatchEvent(new h.window.Event('visibilitychange'));
  await settle();
  assert.equal(pending.length, 11);
  assert.equal(pending[10].after, 'cursor:2500');
  pending[10].resolve();
  await settle();
  assert.equal(listTable(panel).getAttribute('aria-rowcount'), '2552');
});

test('a background Bans refresh keeps an open reason draft reachable', async () => {
  let unbanned = false;
  const h = harness(async (url) => {
    const query = new URL(url, 'https://fixture.test').searchParams;
    const data = banRows();
    if (unbanned) data.bans[0].active = false;
    if (query.get('status') === 'active') data.bans = data.bans.filter(row => row.active);
    return response(data);
  });
  const panel = await bansView(h);
  const status = memberLabelled(panel, 'Status');
  status.value = 'active';
  await fire(status, 'change');
  await fire(panel.querySelector('button[aria-label="Edit reason"]'), 'click');
  const editor = () => panel.querySelector('textarea[aria-label="jModGuard reason"]');
  editor().value = 'Unsaved reason';
  await fire(editor(), 'input');
  unbanned = true;
  await runReadRefresh(h, 180000);
  assert.equal(editor().value, 'Unsaved reason');
  assert.equal(h.app.isDirty(), true);
});

test('a Bans draft keeps only one scoped background read and still handles access failure', async () => {
  let count = 501;
  let failure;
  const requests = [];
  const h = harness(async (url, opts) => {
    const { pathname, searchParams } = new URL(url, 'https://fixture.test');
    requests.push([pathname, opts.method, opts.headers['x-jmodguard-enrollment'], searchParams]);
    return failure ?? response(pageSizeFixture('bans', count)(searchParams));
  }, new Map([['jmodguard.list-page-size.bans', 'all']]));
  const panel = await bansView(h);
  const editor = () => panel.querySelector('textarea[aria-label="jModGuard reason"]');
  const displayed = () => listTable(panel).getAttribute('aria-rowcount');
  const stamp = () => panel.querySelector('.last-updated')?.textContent;
  assert.equal(requests.splice(0).length, 3);
  assert.equal(displayed(), '502');
  const saved = [...h.session];
  const originalStamp = stamp();
  assert.match(originalStamp, /^Last updated /);
  await fire(panel.querySelector('button[aria-label="Edit reason"]'), 'click');
  editor().value = 'Unsaved reason';
  await fire(editor(), 'input');

  count = 2551;
  h.document.visibilityState = 'hidden';
  await runReadRefresh(h, 180000);
  await settle();
  assert.equal(requests.length, 0, 'a hidden tab does not start the recheck');
  h.document.visibilityState = 'visible';
  h.document.dispatchEvent(new h.window.Event('visibilitychange'));
  await settle();
  const reads = requests.splice(0);
  assert.equal(reads.length, 1, 'the draft needs only the first bounded request');
  const [[pathname, method, enrollment, query]] = reads;
  assert.equal(pathname, `/api/guilds/${h.app.state.guildId}/bans`);
  assert.equal(method, 'POST');
  assert.equal(enrollment, 'membership');
  assert.equal(query.get('limit'), '250');
  assert.equal(query.get('after'), null);
  assert.equal(displayed(), '502');
  assert.equal(stamp(), originalStamp);
  assert.deepEqual([...h.session], saved);
  assert.equal(editor().value, 'Unsaved reason');

  failure = readFailure(503, 'temporarily unavailable');
  await runReadRefresh(h, 180000);
  await settle();
  assert.equal(requests.splice(0).length, 1);
  assert.equal(displayed(), '502');
  assert.equal(stamp(), originalStamp);
  assert.deepEqual([...h.session], saved);
  assert.equal(editor().value, 'Unsaved reason');
  assert.match(panel.querySelector('[role="alert"]').textContent, /Refresh failed: temporarily unavailable/);

  failure = undefined;
  count = 601;
  await fire(cacheRefreshButton(panel), 'click');
  assert.deepEqual(requests.splice(0).map(([, , , params]) => params.get('after')), [null, 'cursor:250', 'cursor:500']);
  assert.equal(displayed(), '602', 'manual refresh still publishes a complete page');
  assert.notEqual(stamp(), originalStamp);
  assert.equal(editor().value, 'Unsaved reason');

  failure = readFailure(400, 'you cannot manage this server', 'guild_access_denied');
  await runReadRefresh(h, 180000);
  await settle();
  assert.equal(requests.length, 1);
  assert.equal(editor(), null);
  assert.equal(stamp(), undefined);
  assert.equal(panel.querySelector('button[aria-label="Edit reason"]'), null);
  assert.match(panel.querySelector('tbody').textContent, /cannot manage this server/);
  assert.deepEqual(readCacheKeys(h.session), []);
});

test('Bans checks the reason editor before each continuation and drops a superseded scope', async () => {
  const requests = [];
  let count = 501;
  let pauseNext = false;
  let release;
  const h = harness(async (url, opts) => {
    const query = new URL(url, 'https://fixture.test').searchParams;
    requests.push({ after: query.get('after'), status: query.get('status'), signal: opts.signal });
    const payload = pageSizeFixture('bans', count)(query);
    if (pauseNext) {
      pauseNext = false;
      await new Promise(resolve => { release = resolve; });
    }
    return response(payload);
  }, new Map([['jmodguard.list-page-size.bans', 'all']]));
  const panel = await bansView(h);
  const open = () => fire(panel.querySelector('button[aria-label="Edit reason"]'), 'click');
  const rowCount = () => listTable(panel).getAttribute('aria-rowcount');
  const saved = [...h.session];
  const stamp = panel.querySelector('.last-updated').textContent;
  assert.equal(rowCount(), '502');
  requests.length = 0;

  count = 601;
  pauseNext = true;
  await runReadRefresh(h, 180000);
  await settle();
  assert.equal(requests.length, 1, 'the first chunk is already in flight');
  h.document.visibilityState = 'hidden';
  h.document.dispatchEvent(new h.window.Event('visibilitychange'));
  release();
  await settle();
  assert.equal(requests.length, 1, 'the continuation is waiting for visibility');
  await open();
  h.document.visibilityState = 'visible';
  h.document.dispatchEvent(new h.window.Event('visibilitychange'));
  await settle();
  assert.equal(requests.length, 1, 'opening an editor while waiting stops the continuation');
  assert.equal(rowCount(), '502');
  assert.equal(panel.querySelector('.last-updated').textContent, stamp);
  assert.deepEqual([...h.session], saved);
  assert.ok(panel.querySelector('textarea[aria-label="jModGuard reason"]'));

  requests.length = 0;
  pauseNext = true;
  await runReadRefresh(h, 180000);
  await settle();
  assert.equal(requests.length, 1);
  const cancel = [...panel.querySelectorAll('.ban-reason-editor button')].find(button => button.textContent === 'Cancel');
  await fire(cancel, 'click');
  release();
  await settle();
  assert.deepEqual(requests.map(request => request.after), [null, 'cursor:250', 'cursor:500']);
  assert.equal(rowCount(), '602', 'closing the editor before the first response allows a full refresh');
  assert.notEqual(panel.querySelector('.last-updated').textContent, stamp);

  requests.length = 0;
  count = 801;
  pauseNext = true;
  await runReadRefresh(h, 180000);
  await settle();
  const old = requests[0];
  assert.equal(old.status, null);
  await open();
  count = 501;
  const status = memberLabelled(panel, 'Status');
  status.value = 'active';
  await fire(status, 'change');
  assert.equal(old.signal.aborted, true);
  release();
  await settle();
  assert.deepEqual(requests.map(request => [request.status, request.after]), [
    [null, null], ['active', null], ['active', 'cursor:250'], ['active', 'cursor:500'],
  ]);
  assert.equal(rowCount(), '502');
});

test('a dirty template guards tab close and survives declined sign-out', async () => {
  const prompts = [];
  const requests = [];
  let allowSignOut = false;
  const h = harness(async (url, { method }) => {
    requests.push(`${method} ${url}`);
    return { json: async () => ({ return_to: '/signed-out' }) };
  }, new Map(), new Map(), message => {
    prompts.push(message);
    return allowSignOut;
  });
  h.app.state.config = { enrollment_id: 'membership', templates: [{ event: 'member_join', effective: 'Welcome' }] };
  h.app.navigate('templates');
  await settle();

  const cleanUnload = new h.window.Event('beforeunload', { cancelable: true });
  h.window.dispatchEvent(cleanUnload);
  assert.equal(cleanUnload.defaultPrevented, false);
  const template = () => h.document.querySelector('.template-card textarea');
  template().value = 'Unsaved welcome';
  await fire(template(), 'input');
  const dirtyUnload = new h.window.Event('beforeunload', { cancelable: true });
  h.window.dispatchEvent(dirtyUnload);
  assert.equal(dirtyUnload.defaultPrevented, true, 'an unsaved template must guard tab close');

  const guildId = h.app.state.guildId;
  const signOut = () => h.document.querySelector('#logout-btn');
  await fire(signOut(), 'click');
  assert.deepEqual(requests, [], 'declining the confirmation must send no sign-out request');
  assert.deepEqual(prompts, ['Discard unsaved changes?']);
  assert.equal(h.app.state.guildId, guildId);
  assert.equal(h.app.isDirty(), true);
  assert.equal(template().value, 'Unsaved welcome');

  allowSignOut = true;
  await fire(signOut(), 'click');
  assert.deepEqual(requests, ['POST /logout']);
  assert.equal(h.location.href, '/signed-out');
  const redirectUnload = new h.window.Event('beforeunload', { cancelable: true });
  h.window.dispatchEvent(redirectUnload);
  assert.equal(redirectUnload.defaultPrevented, false, 'confirmed sign-out must allow navigation without another prompt');
});

test('a due owner refresh cannot repopulate the cache while sign-out is pending', async () => {
  let releaseLogout, reads = 0;
  const h = harness(async url => {
    if (url === '/logout') {
      await new Promise(resolve => { releaseLogout = resolve; });
      return { json: async () => ({ return_to: '/' }) };
    }
    assert.match(url, /\/owner-servers$/);
    reads += 1;
    return response({ servers: [directoryServer] });
  });
  h.app.state.me.is_bot_owner = true;
  h.app.navigate('servers');
  await settle();
  assert.equal(readCacheKeys(h.session).length, 1);
  await fire(h.document.querySelector('#logout-btn'), 'click');
  assert.ok(releaseLogout);
  h.advanceTime(180000);
  h.document.visibilityState = 'hidden';
  h.document.dispatchEvent(new h.window.Event('visibilitychange'));
  h.document.visibilityState = 'visible';
  h.document.dispatchEvent(new h.window.Event('visibilitychange'));
  await settle();
  assert.equal(reads, 1);
  releaseLogout();
  await settle();
  assert.deepEqual(readCacheKeys(h.session), []);
});

// #608: every Dashboard Overview tile and Getting started link shows one decorative icon from the
// shared map, in the color of the page or action it summarizes, with its label unchanged.
// [label, DASHBOARD_ICONS key, icon, color, sidebar item with the same meaning]
const DASHBOARD_TILES = [
  ['Rules enabled', 'rules-enabled', 'shield', 'success', 'rules'],
  ['Rules in dry-run', 'rules-dry-run', 'eye', 'info', null],
  ['Commands enabled', 'commands-enabled', 'terminal', 'info', 'commands'],
  ['Log channels', 'log-channels', 'hash', 'neutral', 'logchannels'],
  ['Moderation records', 'moderation-records', 'list', 'neutral', 'events'],
  ['Warns', 'warns', 'alert-triangle', 'warning', null],
  ['Bans', 'bans', 'hammer', 'danger', 'bans'],
  ['Cases', 'cases', 'briefcase', 'warning', 'cases'],
  ['Prefix', 'prefix', 'sliders', 'neutral', 'settings'],
  ['Bot nickname', 'bot-name', 'bot', 'info', 'actions'],
  ['Badword patterns', 'badword-patterns', 'message-x', 'warning', 'badwords'],
];
const SETUP_LINKS = [
  ['01', 'Tune automod', 'Review rules and test them in dry-run.', 'rules', 'shield', 'success'],
  ['02', 'Configure commands', 'Choose commands and moderator permissions.', 'commands', 'terminal', 'info'],
  ['03', 'Route your logs', 'Connect event reports to Discord channels.', 'logchannels', 'hash', 'neutral'],
];
function assertDecorativeIcon(icon, name, intent, where) {
  assert.ok(icon, `${where} has an icon`);
  assert.equal(icon.localName, 'svg', `${where} draws an SVG`);
  assert.equal(icon.getAttribute('aria-hidden'), 'true', `${where} icon is decorative`);
  assert.equal(icon.getAttribute('focusable'), 'false', `${where} icon is not focusable`);
  assert.equal(icon.getAttribute('data-icon'), name, `${where} icon`);
  assert.ok(iconSet.ICON_PATHS[name]?.length, `${where} draws a shared icon`);
  assert.ok(icon.classList.contains('icon') && icon.classList.contains(`icon-${intent}`), `${where} is drawn in its ${intent} color`);
}
// Returns the setup links shown; asserts every tile and link icon on a rendered dashboard.
function assertDashboardIcons(dashboard, name) {
  const tiles = [...dashboard.querySelectorAll('.dashboard-stats > .stat')];
  assert.equal(tiles.length, DASHBOARD_TILES.length, `${name}: every tile renders`);
  for (const [index, tile] of tiles.entries()) {
    const [label, , icon, intent] = DASHBOARD_TILES[index];
    const title = tile.querySelector('.stat-title');
    assert.ok(title.textContent.startsWith(label), `${name}: tile ${index + 1} keeps its label ${label}`);
    const svgs = tile.querySelectorAll('svg');
    assert.equal(svgs.length, 1, `${name}: ${label} has one icon`);
    assert.equal(title.firstElementChild, svgs[0], `${name}: ${label} icon leads its label`);
    assertDecorativeIcon(svgs[0], icon, intent, `${name}: ${label}`);
    // Tiles have no setup link: the only control in any tile is the counts explainer.
    assert.deepEqual([...tile.querySelectorAll('a, button')].map(control => control.getAttribute('aria-label')),
      label === 'Moderation records' ? ['About these counts'] : [], `${name}: ${label} controls`);
    if (label !== 'Moderation records') assert.equal(title.textContent, label, `${name}: ${label} adds no glyph`);
  }
  const links = [...dashboard.querySelectorAll('.setup-link')];
  for (const [index, link] of links.entries()) {
    const [number, title, description, , icon, intent] = SETUP_LINKS[index];
    assert.equal(link.textContent, `${number}${title}${description}`, `${name}: setup link ${number} keeps its label, no arrow`);
    const svgs = link.querySelectorAll('svg');
    assert.equal(svgs.length, 1, `${name}: setup link ${number} has one icon`);
    const content = link.querySelector('.mantine-Button-label') ?? link;
    assert.equal(content.lastElementChild, svgs[0], `${name}: setup link ${number} icon sits where the arrow was`);
    assertDecorativeIcon(svgs[0], icon, intent, `${name}: setup link ${number}`);
  }
  assert.doesNotMatch(textOf(dashboard), /→/, `${name}: no text arrow on the Dashboard`);
  return links.length;
}

test('every Dashboard tile and setup link shows a colored SVG icon from the shared map', async () => {
  // The map itself: each tile reuses the icon and color of the sidebar page or action it counts.
  assert.deepEqual(Object.keys(iconSet.DASHBOARD_ICONS).length, DASHBOARD_TILES.length);
  for (const [label, key, icon, intent, tab] of DASHBOARD_TILES) {
    assert.deepEqual({ ...iconSet.DASHBOARD_ICONS[key] }, { icon, intent }, label);
    if (tab) assert.deepEqual({ ...iconSet.DASHBOARD_ICONS[key] }, { ...iconSet.NAV_ICONS[tab] }, `${label} matches its ${tab} sidebar item`);
  }
  assert.deepEqual({ ...iconSet.DASHBOARD_ICONS.warns }, { ...iconSet.ACTION_ICONS.warn });
  for (const [number, , , tab, icon, intent] of SETUP_LINKS) assert.deepEqual({ ...iconSet.NAV_ICONS[tab] }, { icon, intent }, number);

  // Incomplete setup: Getting started with three links. Each link still opens its page.
  const h = harness(async () => response({ events: 7, warns: 2, bans: 1, cases: 4 }));
  h.app.state.config = { ...configuredDashboard(), rules: [] };
  h.app.state.tab = 'dashboard';
  h.app.renderTab();
  await settle();
  const content = h.nodes.get('#content');
  assert.equal(assertDashboardIcons(content, 'incomplete setup'), SETUP_LINKS.length);
  const header = content.querySelector('.page-header');
  assert.deepEqual([...header.querySelectorAll('button')].map(button => button.textContent), ['Review protection', 'View audit log']);
  assert.equal(header.querySelectorAll('svg').length, 0, 'page header actions stay text, like other page toolbars');
  for (const [index, [, , , tab]] of SETUP_LINKS.entries()) {
    const fresh = harness(async () => response({ events: 0, warns: 0, bans: 0, cases: 0 }));
    fresh.app.state.config = { ...configuredDashboard(), rules: [] };
    fresh.app.state.tab = 'dashboard';
    fresh.app.renderTab();
    await settle();
    await fire(fresh.nodes.get('#content').querySelectorAll('.setup-link')[index], 'click', {});
    assert.equal(fresh.app.state.tab, tab, `setup link ${index + 1} still opens ${tab}`);
  }

  // Complete setup: no Getting started card, so only tiles (no setup links) carry icons.
  const done = harness(async () => response({ events: 7, warns: 2, bans: 1, cases: 4 }));
  done.app.state.config = configuredDashboard();
  const dashboard = done.app.tabDashboard();
  await settle();
  assert.equal(assertDashboardIcons(dashboard, 'complete setup'), 0);
  assert.equal(dashboard.querySelectorAll('.dashboard-stats svg').length, DASHBOARD_TILES.length, 'one icon per tile');

  // Loading and unavailable counts keep the same tile icons.
  for (const fetchImpl of [() => new Promise(() => {}), async () => { throw new Error('offline'); }]) {
    const pending = harness(fetchImpl);
    pending.app.state.config = configuredDashboard();
    const view = pending.app.tabDashboard();
    await settle();
    assertDashboardIcons(view, 'stats loading or unavailable');
  }
});

test('Dashboard tiles stay visible while setup links follow workspace access', async () => {
  const views = {
    owner: ownerHarness(async () => response({ events: 1, warns: 0, bans: 0, cases: 0 })),
    'non-owner': harness(async () => response({ events: 1, warns: 0, bans: 0, cases: 0 })),
    'read-only role': harness(async () => response({ events: 1, warns: 0, bans: 0, cases: 0 })),
  };
  views['read-only role'].app.state.guilds[0].access = 'dashboard';
  const icons = {};
  for (const [name, h] of Object.entries(views)) {
    h.app.state.config = { ...configuredDashboard(), commands: [] };
    h.app.state.tab = 'dashboard';
    h.app.renderTab();
    await settle();
    const content = h.nodes.get('#content');
    const readOnly = name === 'read-only role';
    assert.equal(assertDashboardIcons(content, name), readOnly ? 0 : SETUP_LINKS.length, name);
    icons[name] = [...content.querySelectorAll('.dashboard-stats svg')].map(svg => `${svg.getAttribute('data-icon')}:${svg.getAttribute('class')}`);
    const note = content.querySelector('.setup-note');
    if (name === 'owner') assert.match(textOf(note), /As bot owner, you can also edit Global defaults/, name);
    else if (readOnly) assert.equal(note, null);
    else assert.doesNotMatch(textOf(note), /Global defaults/, name);
  }
  assert.deepEqual(icons['non-owner'], icons.owner, 'no owner-only icon');
  assert.deepEqual(icons['read-only role'], icons.owner);
});

test("the sidebar's own buttons show their colored SVG icons beside unchanged labels", async () => {
  const assertSidebarIcon = (control, key, label) => {
    assert.ok(control, `missing ${label}`);
    assert.equal(control.textContent, label, `${label} keeps its label and no glyph`);
    const icons = control.querySelectorAll('svg');
    assert.equal(icons.length, 1, `${label} has one icon`);
    const [icon] = icons;
    assert.equal(icon.getAttribute('aria-hidden'), 'true', `${label} icon is decorative`);
    assert.ok(icon.classList.contains('nav-icon'), `${label} uses the sidebar icon tile`);
    assert.equal(icon.getAttribute('data-icon'), iconSet.NAV_ICONS[key].icon, label);
    assert.ok(icon.classList.contains(`icon-${iconSet.NAV_ICONS[key].intent}`), `${label} keeps its meaning color`);
  };
  const owner = ownerHarness(async () => response({ servers: [] }));
  owner.app.navigate('dashboard');
  const tools = owner.document.querySelector('#owner-tools');
  assertSidebarIcon(findNode(tools, n => n.localName === 'a' && n.getAttribute('href') === '/administration/index.html'), 'administration', 'Administration');
  assertSidebarIcon(findNode(tools, n => n.localName === 'button' && n.textContent === 'View as…'), 'view-as', 'View as…');
  assertSidebarIcon(owner.document.querySelector('.sidebar-footer #logout-btn'), 'sign-out', 'Sign out');

  const preview = harness();
  preview.app.state.me.preview = true;
  preview.app.navigate('dashboard');
  assertSidebarIcon(findNode(preview.document.querySelector('#owner-tools'), n => n.localName === 'button'), 'exit-preview', 'Exit preview');
});

// #613: Database Usage and Platform analytics are Owner sections of the main
// workspace. Each database reads at a glance; diagnostics stay in Details.
const USAGE_NOW = Math.floor(fixtureClockEpoch() / 1000);
const USAGE_POLICY = { provider_hard_limit_bytes: 1e9, pressure_bytes: 7e8, capture_pause_bytes: 8e8, growth_stop_bytes: 9e8, snapshot_budget_bytes: 4e8, effective_snapshot_allowance_bytes: null };
function usageDatabase({ id = 'core', kind = 'core', pages = 118, free = 20, status = 'normal', ...overrides } = {}) {
  const allocated = pages * 4096;
  const sampled = USAGE_NOW - 120;
  return {
    id, kind, role: kind, policy: kind === 'core' ? null : { kind: 'shared' }, availability: 'available', status,
    measurement: { source: 'sqlite_primary_pragma', sampled_at: sampled, last_success_at: sampled, capability: 'available', error_code: null },
    provider_usage: { bytes: null, source: 'unavailable' }, limit_bytes: 1e9, policy_limits: USAGE_POLICY,
    application_admission: { api_process_growth_paused: false, api_startup_deferred: false, bot_cross_process_guard: 'unknown' },
    snapshot_budget_bytes: 4e8, snapshot_usage_estimate_bytes: kind === 'core' ? null : 400000,
    headroom_bytes: 1e9 - allocated, percent_of_limit: allocated * 100 / 1e9,
    usage: { allocated_bytes: allocated, page_count: pages, page_size: 4096, freelist_count: free, sampled_at: sampled, breakdown_quality: 'unavailable', reusable_bytes: free * 4096 },
    capture_status: kind === 'core' ? 'unavailable' : 'active', cleanup_status: 'recent',
    capture: { status: 'active', reason: null, heartbeat_age_ms: 4000, configured_retention_hours: 24, epoch: 3, counters_reset_at_ms: null, retained_count: 12, lost_count: 0, expired_count: 5, evicted_count: 0, oldest_available_snapshot_at_ms: null },
    external_evidence_storage: { bytes: null, source: 'unavailable' },
    ...overrides,
  };
}
const unknownDatabase = () => ({
  ...usageDatabase({ id: 'b'.repeat(32), kind: 'guild', status: 'unavailable' }),
  policy: { kind: 'dedicated', guild_id: '900000000000000001' }, availability: 'unavailable', usage: null,
  measurement: { source: 'sqlite_primary_pragma', sampled_at: null, last_success_at: null, capability: 'unavailable', error_code: 'timeout' },
  headroom_bytes: null, percent_of_limit: null, snapshot_usage_estimate_bytes: null,
});
const usageOverview = (databases) => ({ generated_at: USAGE_NOW - 30, catalog_status: 'available', databases });
const usageCards = (h) => [...h.nodes.get('#content').querySelectorAll('.du-card')];
const usageFigures = (card) => [...card.querySelectorAll('.du-figures > *')].map(node => node.textContent);
const usageFacts = (card) => Object.fromEntries([...card.querySelectorAll('.du-facts > div')].map(row => [row.querySelector('dt').textContent, row.querySelector('dd').textContent]));
const metricLabels = (card) => [...card.querySelectorAll('.du-metric-label')].map(node => node.textContent);

test('owner sections list Database Usage, Platform analytics and Bot Resources; others get no read and no section', async () => {
  const navLabels = (h) => [...h.document.querySelectorAll('#tabs li')].map(n => n.textContent.trim());
  const owner = ownerHarness(async () => new Promise(() => {}));
  owner.app.navigate('analytics');
  assert.deepEqual(navLabels(owner), ['Analytics', 'Platform analytics', 'Bot Resources', 'Database Usage']);
  owner.app.navigate('servers');
  assert.deepEqual(navLabels(owner), ['Bot servers', 'System log channels', 'Server admins', 'Deletions (all servers)', 'System admins']);
  const calls = [];
  const nonOwner = harness(async (url) => { calls.push(url); return new Promise(() => {}); });
  nonOwner.app.navigate('dashboard');
  assert.equal(nonOwner.document.querySelector('#hub-nav [data-hub="fleet"]'), null);
  assert.ok(!navLabels(nonOwner).some(label => /Database Usage|Platform analytics|Bot Resources/.test(label)));
  for (const tab of ['usage', 'platform-analytics', 'resources']) {
    nonOwner.app.navigate(tab);
    await settle();
    assert.equal(nonOwner.app.state.tab, 'dashboard', tab);
  }
  assert.ok(!calls.some(url => /database-usage|platform|resources/.test(url)), 'a non-owner never requests owner data');
});

test('Database Usage shows size, limit share, next threshold, health and freshness without expanding anything', async () => {
  const calls = [];
  const shared = usageDatabase({ id: 'a'.repeat(32), kind: 'guild', pages: 2351, free: 24 });
  const h = ownerHarness(async (url, options) => {
    calls.push([url, options.method]);
    if (url === '/api/database-usage') return response(usageOverview([usageDatabase(), shared, unknownDatabase()]));
    throw new Error(`unexpected fetch ${url}`);
  });
  h.app.navigate('usage');
  await settle();
  assert.deepEqual(calls, [['/api/database-usage', 'POST']], 'one owner read, no guild-scoped reads');
  const header = h.nodes.get('#content .page-header');
  assert.equal(header.querySelector('h2').textContent, 'Database Usage');
  assert.match(header.querySelector('.page-header-detail').textContent, /^Response just now · catalog available$/);
  const usageTip = await openTooltip(header.querySelector('.tooltip-trigger'));
  assert.deepEqual([...usageTip.querySelectorAll('.tooltip-line')].map((line) => line.textContent).slice(0, 2),
    ['Each database has its own 1,000 MB limit.', 'Cleanup speeds up at 700 MB, snapshot capture pauses at 800 MB and growth stops at 900 MB.']);
  assert.match(usageTip.textContent, /Unknown sizes never count as free space/);
  await fire(header.querySelector('.tooltip-trigger'), 'keydown', { key: 'Escape' });
  const [core, guild, unknown] = usageCards(h);

  assert.equal(core.querySelector('.du-title').textContent, 'Core database');
  assert.equal(core.querySelector('.du-health').textContent, 'OK');
  assert.ok(core.querySelector('.du-health').classList.contains('badge-success'));
  assert.equal(core.querySelector('.du-chip').textContent, 'Measured 2 min ago', 'one freshness chip');
  assert.deepEqual(usageFigures(core), ['0.48 MB allocated', '0.05% of 1,000 MB', '699.52 MB to pressure (700 MB)']);
  const gauge = core.querySelector('.du-gauge');
  assert.equal(gauge.getAttribute('role'), 'img');
  assert.equal(gauge.getAttribute('aria-label'), 'Core database: 0.48 MB allocated, 0.05% of the 1,000 MB limit. Thresholds: pressure 700 MB, capture pause 800 MB, growth stop 900 MB, hard limit 1,000 MB.');
  assert.deepEqual([...gauge.querySelectorAll('.du-gauge-mark')].map(mark => parseFloat(mark.style.left)), [70, 80, 90, 100]);
  assert.deepEqual([...gauge.querySelectorAll('.du-gauge-scale span')].map(node => node.textContent), ['0 MB', '700', '800', '900', '1,000']);
  const fill = gauge.querySelector('.du-gauge-fill');
  assert.equal(parseFloat(fill.style.width), 0.05);
  assert.ok(fill.classList.contains('du-tone-ok'));
  assert.deepEqual(metricLabels(core), ['Pages', 'Trend'], 'the core database has no snapshot budget');
  const pages = core.querySelector('.du-share');
  assert.equal(pages.getAttribute('role'), 'img');
  assert.equal(pages.getAttribute('aria-label'), 'Pages: 98 in use and 20 reusable of 118.');
  assert.deepEqual([...pages.querySelectorAll('.du-share-part')].map(part => parseFloat(part.style.width)), [83.05, 16.95]);
  assert.match(textOf(core.querySelector('.du-metrics')), /98 used20 reusable of 118 × 4,096 B/);
  assert.match(textOf(core.querySelector('.du-metrics')), /No usage history recorded yet/, 'room is left for a trend');

  assert.equal(guild.querySelector('.du-title').textContent, 'Shared guild database');
  assert.deepEqual(usageFigures(guild), ['9.63 MB allocated', '0.96% of 1,000 MB', '690.37 MB to pressure (700 MB)']);
  assert.deepEqual(metricLabels(guild), ['Pages', 'Snapshots', 'Trend']);
  const snapshots = guild.querySelectorAll('.du-share')[1];
  assert.equal(snapshots.getAttribute('aria-label'), 'Snapshot footprint estimate 0.40 MB of the 400 MB budget.');
  assert.equal(parseFloat(snapshots.querySelector('.du-share-part').style.width), 0.1);
  assert.match(textOf(guild.querySelector('.du-metrics')), /0\.40 MB of 400 MB budget \(0\.10%; conservative logical estimate\)/);

  // Diagnostics are collapsed into Details; unknown values share one muted line.
  for (const card of [core, guild, unknown]) {
    const details = card.querySelectorAll('details');
    assert.equal(details.length, 1);
    assert.equal(details[0].open, false);
    assert.equal(details[0].querySelector('summary').textContent, 'Details');
    assert.equal(card.querySelectorAll('.du-unknown').length, 1);
    assert.ok(details[0].contains(card.querySelector('.du-facts')) && details[0].contains(card.querySelector('.du-unknown')));
  }
  const facts = usageFacts(core);
  assert.equal(facts['Database ID'], 'core');
  assert.equal(facts['Operating state'], 'Measured allocation below pressure threshold; cross-process guard unknown');
  assert.equal(facts['Application thresholds'], 'pressure 700 MB · capture pause 800 MB · growth stop 900 MB · hard limit 1,000 MB');
  assert.equal(facts['Headroom to hard limit'], '999.52 MB');
  assert.equal(facts.Pages, '118 × 4,096 bytes');
  assert.equal(facts['Reusable free pages'], '20');
  assert.equal(facts['Measurement source'], 'sqlite_primary_pragma');
  assert.equal(facts['API growth guard'], 'no local pause observed');
  assert.equal(facts['API startup'], 'normal');
  assert.equal(facts.Cleanup, 'recent');
  assert.equal(textOf(core.querySelector('.du-unknown')),
    'Not measured or unknown: Provider reported bytes, Bot growth guard, Capture, External evidence file bytes, Breakdown.');
  for (const label of ['Provider reported bytes', 'Bot growth guard', 'Capture', 'External evidence file bytes'])
    assert.equal(facts[label], undefined, `${label} is not a row of its own`);
  const guildFacts = usageFacts(guild);
  assert.equal(guildFacts['Retained / lost / expired / evicted'], '12 / 0 / 5 / 0');
  assert.equal(guildFacts['Bot heartbeat age'], '4 seconds');
  assert.equal(guildFacts['Capture epoch / counters reset'], '3 / unknown');

  // An unknown measurement is never drawn or described as free capacity.
  assert.equal(unknown.querySelector('.du-title').textContent, 'Guild database · 900000000000000001');
  assert.equal(unknown.querySelector('.du-health').textContent, 'Unknown');
  assert.equal(unknown.querySelector('.du-chip').textContent, 'Not measured');
  assert.deepEqual(usageFigures(unknown), ['Allocation unknown', 'Not counted as free capacity']);
  assert.equal(unknown.querySelector('.du-gauge-fill'), null);
  assert.ok(unknown.querySelector('.du-gauge-track').classList.contains('du-gauge-unknown'));
  assert.match(unknown.querySelector('.du-gauge').getAttribute('aria-label'), /allocation unknown, not counted as free capacity/);
  assert.equal(unknown.querySelectorAll('.du-share-part').length, 0);
  assert.deepEqual([...unknown.querySelectorAll('.du-share')].map(bar => bar.classList.contains('du-share-unknown')), [true, true]);
  assert.doesNotMatch(textOf(unknown), /to pressure|MB allocated/);
  assert.equal(usageFacts(unknown)['Headroom to hard limit'], undefined);
  assert.equal(usageFacts(unknown)['Probe status'], 'timeout');
  assert.match(textOf(unknown.querySelector('.du-unknown')), /Headroom to hard limit, Pages, Reusable free pages/);
});

test('Database Usage health badges and next threshold follow each operating state', async () => {
  const states = [
    ['pressure', 750, 'Pressure', 'badge-warning', 'du-tone-warn', '50.00 MB to capture pause (800 MB)'],
    ['capture_paused', 850, 'Capture paused', 'badge-warning', 'du-tone-warn', '50.00 MB to growth stop (900 MB)'],
    ['growth_stopped', 950, 'Growth stopped', 'badge-error', 'du-tone-bad', '50.00 MB to hard limit (1,000 MB)'],
    ['growth_stopped', 1000, 'Growth stopped', 'badge-error', 'du-tone-bad', 'At or over the hard limit'],
    ['application_paused', 100, 'Writes paused', 'badge-error', 'du-tone-bad', '600.00 MB to pressure (700 MB)'],
    ['stale', 100, 'Stale', 'badge-neutral', 'du-tone-muted', '600.00 MB to pressure (700 MB)'],
  ];
  const databases = states.map(([status, mb], index) => {
    const database = usageDatabase({ id: String(index).repeat(32), kind: 'guild', status });
    database.usage = { ...database.usage, allocated_bytes: mb * 1e6 };
    database.percent_of_limit = mb / 10;
    return database;
  });
  const h = ownerHarness(async () => response(usageOverview(databases)));
  h.app.navigate('usage');
  await settle();
  for (const [index, card] of usageCards(h).entries()) {
    const [status, , label, badge, tone, next] = states[index];
    assert.equal(card.querySelector('.du-health').textContent, label, status);
    assert.ok(card.querySelector('.du-health').classList.contains(badge), status);
    assert.ok(card.querySelector('.du-gauge-fill').classList.contains(tone), status);
    assert.equal(usageFigures(card)[2], next, status);
  }
});

test('Database Usage keeps the last figures, marked stale, when a refresh fails, and coalesces refreshes', async () => {
  const calls = [];
  let release;
  let fail = false;
  const h = ownerHarness(async (url) => {
    calls.push(url);
    if (fail) throw new Error('usage unavailable');
    await new Promise(resolve => { release = resolve; });
    return response(usageOverview([usageDatabase()]));
  });
  h.app.navigate('usage');
  await settle();
  await fire(h.nodes.get('#refresh-usage'), 'click');
  assert.equal(calls.length, 1, 'an overlapping refresh shares the read in flight');
  release();
  await settle();
  assert.deepEqual(usageFigures(usageCards(h)[0])[0], '0.48 MB allocated');
  assert.equal(usageCards(h)[0].dataset.usageStale, undefined);
  fail = true;
  await fire(h.nodes.get('#refresh-usage'), 'click');
  const [card] = usageCards(h);
  assert.equal(card.dataset.usageStale, '1');
  assert.match(textOf(card), /Stale: the latest usage refresh failed/);
  assert.equal(usageFigures(card)[0], '0.48 MB allocated', 'the last successful figures remain');
  assert.match(h.nodes.get('#usage-status').textContent, /Usage refresh failed: usage unavailable\. The figures below are from the last successful response\./);
});

test('Database Usage Details lists disjoint physical categories and unknown guard status', async () => {
  const database = usageDatabase({ id: 'a'.repeat(32), kind: 'guild' });
  database.usage = { allocated_bytes: 10000000, breakdown_quality: 'measured', category_sampled_at: USAGE_NOW - 30, snapshot_count: 7,
    categories: { snapshot_data_bytes: 1000000, moderation_evidence_data_bytes: 2000000, configuration_data_bytes: 1000000,
      operational_data_bytes: 2000000, index_bytes: 1000000, reusable_bytes: 1000000, system_unattributed_bytes: 2000000 } };
  const h = ownerHarness(async () => response(usageOverview([database])));
  h.app.navigate('usage');
  await settle();
  const [card] = usageCards(h);
  const facts = usageFacts(card);
  assert.equal(facts['Category basis'], 'Measured allocated pages; categories are disjoint');
  assert.equal(facts['Snapshot table'], '1.00 MB (10.00% of allocated; 0.10% of 1,000 MB limit)');
  for (const label of ['Moderation and evidence tables', 'Configuration tables', 'Operational tables', 'Indexes', 'Reusable pages', 'System / unattributed'])
    assert.match(facts[label], /MB \(\d+\.\d{2}% of allocated; /, label);
  assert.equal(facts['Category sample'], 'just now');
  assert.equal(facts['Retained snapshots'], '7');
  assert.match(textOf(card.querySelector('.du-unknown')), /Bot growth guard/);
  assert.match(textOf(card.querySelector('.du-unknown')), /External evidence file bytes/);
});

test('a late breakdown response never replaces a newer aggregate usage sample', async () => {
  let resolveDetail;
  let allocated = 1000000;
  const database = () => usageDatabase({ usage: { allocated_bytes: allocated } });
  const h = ownerHarness(async (url) => {
    if (url === '/api/database-usage/core') return new Promise(resolve => { resolveDetail = resolve; });
    return response(usageOverview([database()]));
  });
  h.app.navigate('usage');
  await settle();
  await fire(findNode(usageCards(h)[0], n => n.localName === 'button' && n.textContent === 'Show current breakdown'), 'click');
  allocated = 2000000;
  await fire(h.nodes.get('#refresh-usage'), 'click');
  assert.equal(usageFigures(usageCards(h)[0])[0], '2.00 MB allocated');
  allocated = 1000000;
  resolveDetail(response(database()));
  await settle();
  assert.equal(usageFigures(usageCards(h)[0])[0], '2.00 MB allocated');
});

test('a breakdown read from a previous visit cannot replace the current visit\'s sample', async () => {
  const reads = [];
  let allocated = 1000000;
  const h = ownerHarness(async (url) => {
    if (url === '/api/database-usage/core') return new Promise(resolve => { reads.push(resolve); });
    if (url === '/api/database-usage') return response(usageOverview([usageDatabase({ usage: { allocated_bytes: allocated } })]));
    return response({ servers: [] });
  });
  const breakdown = () => findNode(usageCards(h)[0], n => n.localName === 'button' && n.textContent === 'Show current breakdown');
  h.app.navigate('usage');
  await settle();
  await fire(breakdown(), 'click');
  h.app.navigate('servers');
  await settle();
  allocated = 2000000;
  h.app.navigate('usage');
  await settle();
  await fire(breakdown(), 'click');
  reads[0](response(usageDatabase({ usage: { allocated_bytes: 1000000 } })));
  await settle();
  assert.equal(usageFigures(usageCards(h)[0])[0], '2.00 MB allocated', 'the old visit cannot overwrite the current overview');
  assert.equal(reads.length, 2, 'the new visit starts an independent detail read');
  reads[1](response(usageDatabase({ usage: { allocated_bytes: 3000000 } })));
  await settle();
  assert.equal(usageFigures(usageCards(h)[0])[0], '3.00 MB allocated');
});

test('a breakdown read clears its own card\'s stale flag, and a later failed aggregate keeps that breakdown stale', async () => {
  let fail = false;
  let detail = 2000000;
  const h = ownerHarness(async (url) => {
    if (url === '/api/database-usage/core') return response(usageDatabase({ usage: { allocated_bytes: detail } }));
    if (fail) throw new Error('offline');
    return response(usageOverview([usageDatabase({ usage: { allocated_bytes: 1000000 } })]));
  });
  h.app.navigate('usage');
  await settle();
  const breakdown = () => findNode(usageCards(h)[0], n => n.localName === 'button' && n.textContent === 'Show current breakdown');
  await fire(breakdown(), 'click');
  assert.equal(usageFigures(usageCards(h)[0])[0], '2.00 MB allocated');
  fail = true;
  await fire(h.nodes.get('#refresh-usage'), 'click');
  assert.equal(usageFigures(usageCards(h)[0])[0], '2.00 MB allocated');
  assert.equal(usageCards(h)[0].dataset.usageStale, '1');
  detail = 3000000;
  await fire(breakdown(), 'click');
  assert.equal(usageFigures(usageCards(h)[0])[0], '3.00 MB allocated');
  assert.equal(usageCards(h)[0].dataset.usageStale, undefined);
});

// #618: Platform analytics is the fleet-wide owner dashboard: every metric at
// once with changes, rankings, shares and a sortable, filterable server table.
const PLATFORM_IDS = ['900000000000000001', '900000000000000002', '900000000000000003', '900000000000000004'];
const platformPrevious = (fields = {}) => ({ warns: 0, bans: 0, automod: 0, mod_actions: 0, timeouts: 0, joins: 0, leaves: 0, ...fields });
function platformGuild(index, fields = {}, previous = {}) {
  return { guild_id: PLATFORM_IDS[index], active: true, name: null, icon_hash: null,
    warns: 0, bans: 0, automod: 0, mod_actions: 0, timeouts: 0, joins: 0, leaves: 0, ...fields, previous: platformPrevious(previous) };
}
function platformSnapshot(days = 30, overrides = {}) {
  return {
    window_days: days, servers: 3,
    series: analyticsDays(days, (i) => (i === days - 1 ? { warns: 5, bans: 4, automod: 7, mod_actions: 2, joins: 5, leaves: 3 } : {})),
    previous: platformPrevious({ warns: 1, bans: 1, automod: 7, mod_actions: 2, joins: 2, leaves: 0 }),
    guilds: [
      platformGuild(0, { name: 'Alpha', icon_hash: 'a1', warns: 4, bans: 3, automod: 6, mod_actions: 2, joins: 5, leaves: 1 }, { warns: 1, bans: 1, automod: 2, mod_actions: 1, joins: 2 }),
      platformGuild(1, { name: 'Beta', warns: 1, bans: 1, automod: 1, leaves: 2 }, { automod: 3, mod_actions: 1 }),
      platformGuild(2),
      platformGuild(3, { name: 'Delta', active: false }, { automod: 2 }),
    ],
    members: { status: 'partial', servers: 3, current: 40, banned: 1, known: 45, guilds_counted: 2, guilds_unavailable: 1, guilds_incomplete: 1,
      by_guild: { [PLATFORM_IDS[0]]: { current: 30, coverage: 'importing' }, [PLATFORM_IDS[1]]: { current: 10, coverage: 'complete' } } },
    ...overrides,
  };
}
const platformMembersPath = '/api/platform/analytics/members';
const platformHistoryPath = (days) => `/api/platform/analytics?days=${days}&include_members=false`;
function platformReply(url, snapshot) {
  const { members, ...history } = snapshot;
  return response(url === platformMembersPath ? members : history);
}

const platformPage = (h) => h.nodes.get('#content');
const platformPanel = (h, title) => [...platformPage(h).querySelectorAll('.an-panel')].find((panel) => panel.querySelector('.an-panel-title').textContent === title);
const platformRank = (h, title) => [...platformPanel(h, title).querySelectorAll('.an-rank-row')]
  .map((row) => `${row.querySelector('.an-rank-label').textContent} ${row.querySelector('.an-rank-count').textContent}`);
const platformServers = (h) => [...platformPanel(h, 'Servers').querySelectorAll('tbody tr')].map((row) => row.querySelector('.pa-server-name')?.textContent ?? row.textContent);

test('Platform analytics shows every metric together with changes, names, icons and directory status', async () => {
  const calls = [];
  const h = ownerHarness(async (url, options) => { calls.push([url, options.method]); return platformReply(url, platformSnapshot()); });
  h.app.navigate('platform-analytics');
  await settle();
  assert.deepEqual(calls, [[platformHistoryPath(30), 'POST'], [platformMembersPath, 'POST']]);
  const page = platformPage(h);
  assert.equal(page.querySelector('.page-header h2').textContent, 'Platform analytics');
  assert.equal(page.querySelector('.page-header-detail').textContent, 'All servers · last 30 days (UTC)');
  assert.equal(page.querySelector('[aria-label="Last 30 days"]').getAttribute('aria-pressed'), 'true');
  // No single-metric toggle, no old stat cards, no explanatory paragraph.
  assert.equal(page.querySelector('[role="group"][aria-label="Trend metric"]'), null);
  assert.equal(page.querySelector('.stat'), null);
  assert.doesNotMatch(textOf(page), /Fleet-wide moderation and membership trends|Per-server rows show guild IDs/);
  const platformTip = await openTooltip(page.querySelector('.page-header .tooltip-trigger'));
  assert.match(platformTip.textContent, /previous period of the same length/);
  await fire(page.querySelector('.page-header .tooltip-trigger'), 'keydown', { key: 'Escape' });
  // One-line member note for partial totals.
  const status = h.nodes.get('#platform-members-status');
  assert.match(status.textContent, /^Member totals are partial\. Member totals cover 2 of 3 servers; the rest were unavailable\. 1 counted server has incomplete member-directory coverage\.$/);

  assert.equal(kpiValue(page, 'Servers'), '3');
  assert.equal(kpiValue(page, 'Members'), '40');
  assert.equal(kpi(page, 'Members').querySelector('.an-badge').textContent, 'partial');
  assert.equal(kpiValue(page, 'Warnings'), '5');
  assert.equal(kpi(page, 'Warnings').querySelector('.an-delta').textContent, '+4');
  assert.equal(kpi(page, 'Spam hits').querySelector('.an-delta').textContent, '±0');
  assert.equal(kpi(page, 'Leaves').querySelector('.an-delta').textContent, '+3');
  assert.equal(kpiValue(page, 'Net growth'), '2');
  assert.equal(kpi(page, 'Net growth').querySelector('.an-delta').textContent, '±0');
  assert.ok(kpi(page, 'Bans').querySelector('svg.an-spark'), 'metric tiles carry a daily sparkline');

  // Every enforcement metric is drawn at once; an empty series says so.
  const charts = [...page.querySelectorAll('.an-panel svg[role="img"]')];
  assert.equal(charts.length, 2);
  assertEnforcementScale(charts[0]);
  assert.match(charts[0].getAttribute('aria-label'), /^Daily enforcement from .+: Warnings 5, Bans 4, Spam hits 7, Mod actions 2, Timeouts 0\./);
  assert.match(charts[1].getAttribute('aria-label'), /joins 5, leaves 3, net up 2/);
  const timeouts = charts[0].querySelector('.an-row.an-timeouts');
  assert.equal(timeouts.querySelector('.an-row-empty').textContent, 'None in this range');
  assert.equal(timeouts.querySelector('.an-axis-value'), null, 'no scale is drawn for an empty series');
  assert.equal(charts[0].querySelector('.an-row.an-warns .an-axis-value').textContent, '5');

  // Server rows: name and icon first, the ID as secondary text.
  const rows = [...platformPanel(h, 'Servers').querySelectorAll('tbody tr')];
  assert.deepEqual(platformServers(h), ['Alpha', 'Beta', 'Unknown server', 'Delta'], 'most actions first');
  assert.equal(rows[0].querySelector('.pa-server-id').textContent, PLATFORM_IDS[0]);
  assert.equal(rows[0].querySelector('img.server-icon').getAttribute('src'), `https://cdn.discordapp.com/icons/${PLATFORM_IDS[0]}/a1.png`);
  assert.equal(rows[0].querySelector('th').getAttribute('title'), `Alpha (${PLATFORM_IDS[0]})`);
  assert.equal(rows[1].querySelector('.server-icon-letter').textContent, 'B');
  const cells = (row) => [...row.querySelectorAll('td')].map((cell) => cell.textContent);
  assert.deepEqual(cells(rows[0]), ['30importing', '8+5', '4', '3', '6', '2', '0', '5', '1']);
  assert.deepEqual(cells(rows[1]), ['10', '1−3', '1', '1', '1', '0', '0', '0', '2']);
  assert.equal(rows[2].querySelector('.an-badge').textContent, 'unavailable', 'an active server missing from the directory totals');
  assert.match(rows[3].textContent, /Departed/);
  assert.equal(rows[3].querySelectorAll('td')[0].textContent, '—');
  // Per-metric share bars against the fleet total, exact values in the title.
  const bans = rows[0].querySelectorAll('td')[3];
  assert.equal(bans.getAttribute('title'), '3 · 75% of fleet');
  assert.equal(parseFloat(bans.querySelector('.pa-share-fill').style.width), 75);
  assert.equal(rows[2].querySelectorAll('td')[3].querySelector('.pa-share-fill'), null);
});

test('Platform Servers list shows unstarted imports and links to authorized Members pages', async () => {
  const snapshot = platformSnapshot();
  snapshot.members.by_guild[PLATFORM_IDS[0]].coverage = 'not_started';
  snapshot.members.by_guild[PLATFORM_IDS[1]] = { current: 10, coverage: 'uncertain',
    reconciliation_reason: 'gateway continuity interrupted', gap_at: Date.UTC(2026, 10, 23, 12) };
  const h = ownerHarness(async url => platformReply(url, snapshot));
  h.app.state.guilds = [{ id: PLATFORM_IDS[0], name: 'Alpha', access: 'manage' }];
  h.app.navigate('platform-analytics');
  await settle();
  const [first, second] = platformPanel(h, 'Servers').querySelectorAll('tbody tr');
  assert.equal(first.querySelector('.an-badge').textContent, 'not imported');
  assert.equal(first.querySelector('a').textContent, 'Import');
  assert.equal(first.querySelector('a').getAttribute('href'), `?list=members&guild=${PLATFORM_IDS[0]}`);
  assert.equal(second.querySelector('.an-badge').textContent, 'unverified');
  assert.match(second.querySelector('.an-badge').getAttribute('title'), /reconnected at .+Discord connection was interrupted/);
  assert.equal(second.querySelector('a'), null);
});

test('Platform analytics ranks active servers, movers and each server\'s share of the fleet', async () => {
  const h = ownerHarness(async url => platformReply(url, platformSnapshot()));
  h.app.navigate('platform-analytics');
  await settle();
  assert.deepEqual(platformRank(h, 'Most active servers'), ['Alpha 8', 'Beta 1']);
  assert.deepEqual(platformRank(h, 'Least active servers'), [`Server ${PLATFORM_IDS[2]} 0`, 'Beta 1', 'Alpha 8'], 'departed servers are not ranked as least active');
  assert.deepEqual(platformRank(h, 'Biggest movers'), ['Alpha +5', 'Beta −3', 'Delta −2']);
  assert.deepEqual(platformRank(h, 'Share of bans'), ['Alpha 75%', 'Beta 25%']);
  assert.deepEqual(platformRank(h, 'Share of spam hits'), ['Alpha 86%', 'Beta 14%']);
  assert.deepEqual(platformRank(h, 'Share of mod actions'), ['Alpha 100%']);
  assert.equal(platformPanel(h, 'Share of bans').querySelector('.an-rank-row').getAttribute('title'), `Alpha (${PLATFORM_IDS[0]}): 3`);

  const quiet = ownerHarness(async url => platformReply(url, platformSnapshot(30, { series: analyticsDays(30), previous: platformPrevious(), guilds: [platformGuild(2)] })));
  quiet.app.navigate('platform-analytics');
  await settle();
  assert.deepEqual([...platformPage(quiet).querySelectorAll('.an-panel .an-empty')].map((n) => n.textContent),
    ['No actions in this range.', 'No change from the previous 30 days.', 'No bans in this range.', 'No spam hits in this range.', 'No mod actions in this range.']);
  const [enforcement, membership] = platformPage(quiet).querySelectorAll('.an-panel svg[role="img"]');
  assert.equal(enforcement.querySelectorAll('.an-row-empty').length, 5);
  assert.equal(enforcement.querySelectorAll('.an-axis-value').length, 0);
  assert.equal(membership.querySelector('.an-row-empty').textContent, 'No joins or leaves in this range');
  assert.doesNotMatch(platformPage(quiet).innerHTML, /NaN|Infinity|undefined/);
});

test('Platform analytics server table sorts by any column and filters by name, ID and status', async () => {
  const h = ownerHarness(async url => platformReply(url, platformSnapshot()));
  h.app.navigate('platform-analytics');
  await settle();
  const panel = platformPanel(h, 'Servers');
  const header = (label) => [...panel.querySelectorAll('thead th')].find((th) => th.querySelector('button').firstChild.textContent === label);
  assert.equal(header('Actions').getAttribute('aria-sort'), 'descending');
  await fire(header('Server').querySelector('button'), 'click');
  assert.equal(header('Server').getAttribute('aria-sort'), 'ascending');
  assert.equal(header('Actions').getAttribute('aria-sort'), 'none');
  assert.deepEqual(platformServers(h), ['Alpha', 'Beta', 'Delta', 'Unknown server']);
  await fire(header('Server').querySelector('button'), 'click');
  assert.deepEqual(platformServers(h), ['Unknown server', 'Delta', 'Beta', 'Alpha']);
  await fire(header('Leaves').querySelector('button'), 'click');
  assert.deepEqual(platformServers(h), ['Beta', 'Alpha', 'Unknown server', 'Delta']);
  await fire(header('Members').querySelector('button'), 'click');
  assert.deepEqual(platformServers(h), ['Alpha', 'Beta', 'Unknown server', 'Delta']);

  const search = panel.querySelector('input[aria-label="Filter servers"]');
  search.value = 'BET';
  await fire(search, 'input');
  assert.deepEqual(platformServers(h), ['Beta']);
  search.value = '0000000004';
  await fire(search, 'input');
  assert.deepEqual(platformServers(h), ['Delta'], 'IDs match too');
  assert.equal(panel.querySelector('.pa-count').textContent, '1 of 4 servers');
  search.value = 'nothing';
  await fire(search, 'input');
  assert.deepEqual(platformServers(h), ['No servers match this filter.']);
  search.value = '';
  await fire(search, 'input');
  const status = panel.querySelector('select[aria-label="Server status"]');
  for (const [value, expected] of [['departed', ['Delta']], ['active', ['Alpha', 'Beta', 'Unknown server']], ['directory', ['Alpha', 'Unknown server']], ['activity', ['Alpha', 'Beta']]]) {
    status.value = value;
    await fire(status, 'change');
    assert.deepEqual(platformServers(h), expected, value);
  }
});

test('Platform analytics shows history while directory totals are delayed and refreshes totals only on request', async () => {
  const memberReads = [];
  const historyReads = [];
  const readDirectory = () => new Promise(resolve => memberReads.push(resolve));
  const snapshot = platformSnapshot();
  const h = ownerHarness(async (url, options) => {
    assert.equal(options.method, 'POST');
    if (url === platformMembersPath) return response(await readDirectory());

    const query = new URL(url, 'https://ui.example.test').searchParams;
    const days = Number(query.get('days'));
    const { members, ...history } = platformSnapshot(days);
    historyReads.push(days);
    // The legacy response cannot return its history until the directory read ends.
    return response(query.get('include_members') === 'false'
      ? history : { ...history, members: await readDirectory() });
  });
  h.app.navigate('platform-analytics');
  await settle();
  const page = platformPage(h);
  assert.equal(kpiValue(page, 'Warnings'), '5', 'history renders while the member directory read is still pending');
  assert.equal(page.querySelectorAll('.an-panel svg[role="img"]').length, 2);
  assert.equal(kpiValue(page, 'Members'), '…');
  assert.equal(page.querySelector('#platform-members-status'), null);
  assert.equal(platformPanel(h, 'Servers').querySelector('.an-badge-warn'), null);

  await fire(page.querySelector('[aria-label="Last 7 days"]'), 'click');
  assert.deepEqual(historyReads, [30, 7]);
  assert.equal(memberReads.length, 1, 'switching range leaves the pending directory read in place');
  assert.equal(kpiValue(page, 'Warnings'), '5');
  memberReads[0](snapshot.members);
  await settle();
  assert.equal(kpiValue(page, 'Members'), '40');
  assert.match(page.querySelector('#platform-members-status').textContent, /Member totals are partial/);

  await fire(page.querySelector('[aria-label="Last 90 days"]'), 'click');
  assert.deepEqual(historyReads, [30, 7, 90]);
  assert.equal(memberReads.length, 1, 'range changes reuse completed member totals too');
  assert.equal(kpiValue(page, 'Members'), '40');

  const refresh = page.querySelector('#refresh-platform-analytics');
  await fire(refresh, 'click');
  assert.deepEqual(historyReads, [30, 7, 90, 90]);
  assert.equal(memberReads.length, 2);
  assert.equal(kpiValue(page, 'Members'), '40', 'the prior totals stay visible while refreshing');
  memberReads[1]({ status: 'unavailable' });
  await settle();
  assert.equal(kpiValue(page, 'Warnings'), '5');
  assert.equal(kpiValue(page, 'Members'), '—');
  assert.match(page.querySelector('#platform-members-status').textContent, /Member totals are unavailable/);

  await fire(refresh, 'click');
  assert.equal(memberReads.length, 3);
  memberReads[2]({ ...snapshot.members, status: 'complete', current: 51, guilds_unavailable: 0, guilds_incomplete: 0 });
  await settle();
  assert.equal(kpiValue(page, 'Members'), '51');
  assert.equal(page.querySelector('#platform-members-status'), null);
});

test('Platform analytics uses the combined response on a legacy API', async () => {
  const calls = [];
  const rejected = (status, message) => ({
    ok: false, status, headers: { get: () => null }, text: async () => message,
  });
  const h = ownerHarness(async (url) => {
    calls.push(url);
    if (url === platformMembersPath) return rejected(404, '');
    const query = new URL(url, 'https://ui.example.test').searchParams;
    if (query.has('include_members')) return rejected(400, 'unknown field include_members');
    return response(platformSnapshot(Number(query.get('days'))));
  });
  h.app.navigate('platform-analytics');
  await settle();
  await settle();
  const page = platformPage(h);
  assert.equal(kpiValue(page, 'Warnings'), '5');
  assert.equal(kpiValue(page, 'Members'), '40');
  assert.equal(page.querySelector('#platform-analytics-status'), null);
  await fire(page.querySelector('[aria-label="Last 7 days"]'), 'click');
  await fire(page.querySelector('#refresh-platform-analytics'), 'click');
  assert.deepEqual(calls, [
    platformHistoryPath(30), platformMembersPath,
    '/api/platform/analytics?days=30', '/api/platform/analytics?days=7', '/api/platform/analytics?days=7',
  ]);
  assert.equal(kpiValue(page, 'Members'), '40');
});

test('Platform analytics distinguishes a server outside the saved directory snapshot from a failed read', async () => {
  let memberReads = 0;
  let historyFails = false;
  const initial = platformSnapshot();
  const ids = initial.guilds.filter(guild => guild.active).map(guild => guild.guild_id);
  const directory = {
    ...initial.members, status: 'complete', guilds_counted: 3, guilds_unavailable: 0, guilds_incomplete: 0,
    snapshot_guild_ids: ids,
    by_guild: Object.fromEntries(ids.map((id, index) => [id, { current: index === 0 ? 40 : 0, coverage: 'complete' }])),
  };
  const h = ownerHarness(async (url) => {
    if (url === platformMembersPath) {
      memberReads += 1;
      return response(memberReads !== 2 ? directory : {
        ...directory, status: 'partial', servers: 4, guilds_unavailable: 1, snapshot_guild_ids: PLATFORM_IDS,
      });
    }
    if (historyFails) throw new Error('history unavailable');
    const days = Number(new URL(url, 'https://ui.example.test').searchParams.get('days'));
    const snapshot = platformSnapshot(days);
    if (days === 7) {
      snapshot.servers = 4;
      snapshot.guilds[3].active = true;
    }
    return platformReply(url, snapshot);
  });
  h.app.navigate('platform-analytics');
  await settle();
  const page = platformPage(h);
  const delta = () => [...platformPanel(h, 'Servers').querySelectorAll('tbody tr')]
    .find(row => row.querySelector('.pa-server-name').textContent === 'Delta');
  assert.equal(page.querySelector('#platform-members-status'), null);
  await fire(page.querySelector('[aria-label="Last 7 days"]'), 'click');
  assert.equal(memberReads, 1);
  assert.equal(kpiValue(page, 'Members'), '40');
  assert.equal(delta().querySelector('.an-badge-warn').textContent, 'not in snapshot');
  assert.match(page.querySelector('#platform-members-status').textContent, /different sets of servers/);

  await fire(page.querySelector('#refresh-platform-analytics'), 'click');
  assert.equal(memberReads, 2);
  assert.equal(delta().querySelector('.an-badge-warn').textContent, 'unavailable');
  assert.doesNotMatch(page.querySelector('#platform-members-status').textContent, /different sets of servers/);

  historyFails = true;
  await fire(page.querySelector('#refresh-platform-analytics'), 'click');
  assert.equal(memberReads, 3);
  assert.match(page.querySelector('#platform-analytics-status').textContent, /stale/);
  assert.match(page.querySelector('#platform-members-status').textContent, /different sets of servers/);
  assert.equal(delta().querySelector('.an-badge-warn').textContent, 'not in snapshot');
});

test('Platform analytics reads the selected 7, 30 or 90 day range', async () => {
  const pending = [];
  const h = ownerHarness(async (url) => url === platformMembersPath
    ? platformReply(url, platformSnapshot())
    : new Promise((resolve) => pending.push({ url, resolve })));
  h.app.navigate('platform-analytics');
  await settle();
  pending.shift().resolve(platformReply(platformHistoryPath(30), platformSnapshot(30)));
  await settle();
  const page = platformPage(h);
  for (const [label, days] of [['Last 7 days', 7], ['Last 90 days', 90]]) {
    await fire(page.querySelector(`[aria-label="${label}"]`), 'click');
    assert.equal(pending.length, 1, label);
    assert.equal(pending[0].url, platformHistoryPath(days));
    assert.equal(kpiValue(page, 'Warnings'), '…', 'figures from another range are not shown while loading');
    const snapshot = platformSnapshot(days);
    // A 90-day previous window reaches past the membership counter horizon.
    if (days === 90) snapshot.previous = { ...snapshot.previous, joins: null, leaves: null };
    pending.shift().resolve(platformReply(platformHistoryPath(days), snapshot));
    await settle();
    assert.equal(page.querySelector('.page-header-detail').textContent, `All servers · last ${days} days (UTC)`);
    assert.equal(page.querySelector(`[aria-label="${label}"]`).getAttribute('aria-pressed'), 'true');
    assert.equal(kpi(page, 'Warnings').getAttribute('aria-label'), `Warnings: 5, up 4 vs previous ${days} days`);
  }
  assert.equal(kpi(page, 'Joins').querySelector('.an-delta'), null, 'no membership comparison without a recorded previous window');
  assert.equal(kpi(page, 'Net growth').querySelector('.an-delta'), null);
});

test('Platform analytics retains totals, charts and rows through refresh failures and recovers', async () => {
  const pending = [];
  const snapshot = platformSnapshot();
  const h = ownerHarness(async (url, options) => url === platformMembersPath
    ? platformReply(url, snapshot)
    : new Promise((resolve, reject) => pending.push({ resolve, reject, options })));
  h.app.navigate('platform-analytics');
  await settle();
  pending[0].resolve(platformReply(platformHistoryPath(30), snapshot));
  await settle();
  const panel = () => h.nodes.get('#content');
  const totals = () => [...panel().querySelectorAll('.an-kpi-value')].map(el => el.textContent);
  const originalTotals = totals();
  const [enforcement, membership] = panel().querySelectorAll('.an-panel svg[role="img"]');
  await fire(enforcement, 'keydown', { key: 'End' });
  await fire(membership.querySelector('.an-hit'), 'mouseover');
  assert.equal(panel().querySelectorAll('.an-cursor').length, 2, 'keyboard and hover select a day');
  const assertRetained = () => {
    assert.deepEqual(totals(), originalTotals);
    assert.equal(panel().querySelectorAll('.an-panel svg[role="img"]').length, 2);
    assert.equal(panel().querySelectorAll('.an-cursor').length, 2, 'the retained daily data keeps its cursor');
    assert.match(platformPanel(h, 'Servers').querySelector('table').textContent, /Alpha900000000000000001/);
  };
  await fire(h.nodes.get('#refresh-platform-analytics'), 'click');
  assertRetained();
  pending[1].reject(new Error('offline'));
  await settle();
  assertRetained();
  assert.match(h.nodes.get('#platform-analytics-status').textContent, /refresh failed: offline.*stale/i);
  assert.match(h.nodes.get('#platform-members-status').textContent, /1 counted server has incomplete member-directory coverage/);
  await fire(h.nodes.get('#refresh-platform-analytics'), 'click');
  assertRetained();
  assert.match(h.nodes.get('#platform-analytics-status').textContent, /refresh failed: offline.*stale/i, 'retained figures remain stale while retrying');
  assert.ok(h.nodes.get('#platform-analytics-status').classList.contains('alert-warning'));
  const timeout = [...h.timers.values()].find(timer => timer.delay === 30000);
  assert.ok(timeout);
  await timeout.fn();
  assert.equal(pending[2].options.signal.aborted, true);
  pending[2].reject(new Error('aborted'));
  await settle();
  assertRetained();
  assert.match(h.nodes.get('#platform-analytics-status').textContent, /timed out.*stale/i);
  await fire(h.nodes.get('#refresh-platform-analytics'), 'click');
  assertRetained();
  assert.match(h.nodes.get('#platform-analytics-status').textContent, /timed out.*stale/i, 'a timeout warning also survives the pending retry');
  pending[3].resolve(platformReply(platformHistoryPath(30), { ...snapshot, servers: 4 }));
  await settle();
  assert.equal(totals()[0], '4');
  assert.equal(h.nodes.get('#platform-analytics-status'), null, 'successful history clears only the history warning');
  assert.equal(panel().querySelectorAll('.an-cursor').length, 0, 'new daily data clears both cursors');
  assert.equal(panel().querySelector('.an-panel svg[role="img"]'), enforcement, 'the keyboard-operated chart remains mounted');
  await fire(enforcement, 'keydown', { key: 'ArrowRight' });
  assert.equal(enforcement.querySelector('.an-cursor').getAttribute('x'), enforcement.querySelector('.an-hit').getAttribute('x'),
    'the next keyboard move starts at the first day of the new response');
});

test('Platform analytics initial failure reports unavailability and retry restores the view', async () => {
  let fail = true;
  const h = ownerHarness(async url => {
    if (fail) throw new Error('offline');
    return platformReply(url, { servers: 0, series: [], guilds: [], members: { status: 'complete', servers: 0, current: 0, known: 0, by_guild: {} } });
  });
  h.app.navigate('platform-analytics');
  await settle();
  assert.match(h.nodes.get('#platform-analytics-status').textContent, /Platform analytics unavailable: offline/);
  assert.match(h.nodes.get('#platform-members-status').textContent, /Member totals unavailable. offline/);
  assert.equal(kpiValue(platformPage(h), 'Warnings'), '—', 'a failed read is not shown as zero');
  assert.equal(kpiValue(platformPage(h), 'Members'), '—');
  assert.doesNotMatch(platformPage(h).textContent, /No platform trend data recorded yet/);
  fail = false;
  await fire(h.nodes.get('#refresh-platform-analytics'), 'click');
  assert.match(platformPanel(h, 'Enforcement per day').textContent, /No platform trend data recorded yet/);
  assert.deepEqual(platformServers(h), ['No servers yet.']);
});

test('Database Usage polls only while visible, ages retained samples and cleans up on exit', async () => {
  let reads = 0, release, fail = false;
  const h = ownerHarness(async (url) => {
    if (url !== '/api/database-usage') return response({ servers: [] });
    reads++;
    if (reads > 1) await new Promise(resolve => { release = resolve; });
    if (fail) throw new Error('offline');
    return response(usageOverview([usageDatabase()]));
  });
  h.app.navigate('usage');
  await settle();
  const poll = () => [...h.timers].filter(([, timer]) => timer.delay === 60000);
  assert.equal(poll().length, 1, 'one poll follows the completed overview');
  const [id, timer] = poll()[0];
  h.timers.delete(id);
  h.advanceTime(60000);
  await timer.fn();
  assert.equal(reads, 2, 'the visible page refreshes after one minute');
  await fire(h.nodes.get('#refresh-usage'), 'click');
  assert.equal(reads, 2, 'manual refresh shares the pending poll');
  assert.equal(poll().length, 0, 'no next poll while a read is pending');
  fail = true;
  release();
  await settle();
  assert.match(usageCards(h)[0].querySelector('.du-chip').textContent, /Measured 3 min ago/);
  assert.equal(usageCards(h)[0].dataset.usageStale, '1');
  assert.equal(poll().length, 1, 'a failed poll schedules a bounded retry');
  h.document.visibilityState = 'hidden';
  h.document.dispatchEvent(new h.window.Event('visibilitychange'));
  await settle();
  assert.equal(poll().length, 0, 'hiding the page clears the timer');
  h.advanceTime(600000);
  h.document.visibilityState = 'visible';
  h.document.dispatchEvent(new h.window.Event('visibilitychange'));
  await settle();
  assert.equal(reads, 3, 'visibility restoration immediately refreshes');
  assert.match(usageCards(h)[0].querySelector('.du-chip').textContent, /Measured 13 min ago/, 'age advances even while the new read is pending');
  fail = false;
  release();
  await settle();
  assert.equal(usageCards(h)[0].dataset.usageStale, undefined);
  assert.equal(poll().length, 1);
  const pendingTimer = poll()[0][1];
  // Bot servers revalidates its own cached list while visible; leave for a page that does not.
  h.app.navigate('resources');
  await settle();
  assert.equal(poll().length, 0);
  assert.equal(h.documentListeners.has('visibilitychange'), false);
  await pendingTimer.fn();
  assert.equal(reads, 3, 'an already queued callback cannot read after unmount');
});

for (const retained of [false, true]) test(`Database Usage ignores a hidden overview completion with ${retained ? 'retained stale figures' : 'no previous sample'}`, async () => {
  const pending = [];
  const h = ownerHarness((url, options) => {
    assert.equal(url, '/api/database-usage');
    assert.equal(options.method, 'POST');
    return new Promise((resolve, reject) => pending.push({ resolve, reject }));
  });
  h.app.navigate('usage');
  await settle();
  if (retained) {
    pending.shift().resolve(response(usageOverview([usageDatabase()])));
    await settle();
    await fire(h.nodes.get('#refresh-usage'), 'click');
    pending.shift().reject(new Error('offline'));
    await settle();
    assert.equal(usageCards(h)[0].dataset.usageStale, '1');
    await fire(h.nodes.get('#refresh-usage'), 'click');
  }
  const previousCards = h.nodes.get('#usage-cards').textContent;
  const previousError = h.nodes.get('#usage-status')?.textContent;
  visibility(h, 'hidden');
  pending.shift().resolve(response(usageOverview([usageDatabase({ pages: 200 })])));
  await settle();
  assert.equal(h.nodes.get('#usage-cards').textContent, previousCards, 'a hidden completion must not paint or replace cards');
  assert.equal(h.nodes.get('#usage-status')?.textContent, previousError, 'a hidden completion must not clear a retained error');
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 60000).length, 0, 'no polling while hidden');
  visibility(h, 'visible');
  await settle();
  assert.equal(pending.length, 1, 'returning to the page starts a new overview read');
  pending.shift().resolve(response(usageOverview([usageDatabase({ pages: 300 })])));
  await settle();
  assert.equal(usageFigures(usageCards(h)[0])[0], '1.23 MB allocated', 'only the new visible response is applied');
  assert.equal(usageCards(h)[0].dataset.usageStale, undefined);
  assert.equal(h.nodes.get('#usage-status'), null);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 60000).length, 1, 'visible polling resumes');
});

test('a pending breakdown disables repeated clicks across overview refreshes and isolates visits', async () => {
  const pending = [];
  const h = ownerHarness(async (url) => {
    if (url === '/api/database-usage/core') return new Promise(resolve => pending.push(resolve));
    if (url === '/api/database-usage') return response(usageOverview([usageDatabase()]));
    return response({ servers: [] });
  });
  const button = () => findNode(usageCards(h)[0], n => n.localName === 'button' && n.textContent === 'Show current breakdown');
  h.app.navigate('usage');
  await settle();
  await fire(button(), 'click');
  assert.equal(button().disabled, true);
  await fire(button(), 'click');
  await fire(h.nodes.get('#refresh-usage'), 'click');
  await fire(button(), 'click');
  assert.equal(pending.length, 1, 'the native disabled control excludes overlapping reads');
  h.app.navigate('servers');
  await settle();
  h.app.navigate('usage');
  await settle();
  await fire(button(), 'click');
  assert.equal(pending.length, 2, 'the new visit owns an independent request');
  pending[0](response(usageDatabase({ pages: 1000 })));
  await settle();
  assert.equal(button().disabled, true, 'an old visit cannot clear the current loading state');
  pending[1](response(usageDatabase({ pages: 2000 })));
  await settle();
  assert.equal(button().disabled, false);
  assert.equal(usageFigures(usageCards(h)[0])[0], '8.19 MB allocated');
});

// Bot Resources (#652).
const RESOURCE_NOW_MS = fixtureClockEpoch();
const RESOURCE_TO = Math.floor(RESOURCE_NOW_MS / 1000 / 600) * 600 + 600;
function resourcePoints(values) {
  return values.map((value, i) => value == null
    ? { t: RESOURCE_TO - 86400 + i * 600, minutes: 0 }
    : { t: RESOURCE_TO - 86400 + i * 600, minutes: 10, cpu_avg_tenths: value, cpu_max_tenths: value * 2, memory_avg_bytes: 200e6, memory_max_bytes: 300e6,
        rates: { gateway_events: 12, api_requests: 4 }, p95_ms: 100, gauges: { shard_latency_ms: 45 } });
}
function resourceCurrent(overrides = {}) {
  return {
    availability: 'available', stale: false, age_ms: 2000, stale_after_ms: 15000, interval_ms: 5000, sampled_at_ms: RESOURCE_NOW_MS - 2000,
    uptime_ms: 3 * 3600e3, cpu_tenths: 125, memory: { program_bytes: 256e6, limit: { Bytes: 512e6 }, source: 'CgroupStat' },
    info: { version: '0.2.1', commit: '0123456789abcdef0123', started_at_ms: RESOURCE_NOW_MS - 3 * 3600e3, pod: 'pod-7', region: 'DE', ready: true, cpu_limit: { Millicores: 500 }, schedulable_cpus: 2 },
    disk: [
      { kind: 'container_root', path: '/', bytes: null, limit_bytes: null, complete: false, reason: 'host_filesystem' },
      { kind: 'tmp', path: '/tmp', bytes: 4096, limit_bytes: 64e6, complete: true, reason: null },
    ],
    gauges: { guilds: 3, shard_latency_ms: 45, shards: 1, shards_connected: 1, lease_generation: 9, lease_margin_ms: 50000, capture_queue_items: 2, capture_queue_bytes: 2048, sessions_active: 1 },
    ...overrides,
  };
}
function resourceHistory(overrides = {}) {
  return {
    points: resourcePoints([100, 200, null, 300]), minutes: 30, coverage: 0.02, cpu_avg_tenths: 200, cpu_peak_tenths: 600,
    memory_avg_bytes: 200e6, memory_peak_bytes: 300e6,
    totals: { gateway_events: 360, discord_rest: 60, discord_429: 2, discord_rate_limit_events: 5, api_requests: 120, api_4xx: 3, oauth_429: 1, db_ops: 600, db_reads: 90, db_writes: 30, log_bytes: 30e3, api_bytes_out: 6e6 },
    per_minute: { gateway_events: 12, discord_rest: 2, api_requests: 4, db_ops: 20, db_reads: 3, db_writes: 1, log_bytes: 1000, api_bytes_out: 200e3 },
    p50_ms: 25, p95_ms: 100, latency_requests: 120,
    breakdowns: { gateway: [['message', 300], ['guild_member_addition', 60]], discord_rate_limits: [['Post /channels/{channel_id}/messages', 5]] },
    gauges_peak: {}, restarts: 1, starts: [RESOURCE_NOW_MS - 3 * 3600e3],
    ...overrides,
  };
}
function resourceSnapshot({ bot = {}, api = {}, ...overrides } = {}) {
  return {
    generated_at_ms: RESOURCE_NOW_MS, range: '24h', span_secs: 60, bucket_secs: 600, from_secs: RESOURCE_TO - 86400, to_secs: RESOURCE_TO,
    history_status: 'available',
    cgroup_relation: { memory: 'disjoint', cpu: 'disjoint' },
    memory_billing: { block_mib: 64, rates: null },
    processes: {
      bot: { current: resourceCurrent({ interval_ms: 60000, stale_after_ms: 125000, age_ms: 20000 }), history: resourceHistory(), ...bot },
      api: {
        current: resourceCurrent(),
        history: resourceHistory({ breakdowns: { discord_rest_routes: [['/users/@me/guilds', 40], ['/users/@me', 20]], discord_429_routes: [['/users/@me/guilds', 2]] } }),
        ...api,
      },
    },
    rows_read: { status: 'unavailable', reason: 'not_reported_by_database_client' },
    provider: { status: 'not_configured', reason: 'no_scoped_read_only_key' },
    ...overrides,
  };
}
const resourceCards = (h) => [...h.nodes.get('#content').querySelectorAll('.br-card')];
const resourceMetricValue = (card, label) => [...card.querySelectorAll('.br-metric')]
  .find((metric) => metric.querySelector('.du-metric-label').textContent === label).querySelector('.br-value').textContent;
const resourceFact = (card, label) => [...card.querySelectorAll('.du-facts > div')]
  .find((row) => row.querySelector('dt').textContent === label)?.querySelector('dd').textContent;
const resourceTileValue = (h, label) => [...h.nodes.get('#content').querySelectorAll('.br-kpi')]
  .find((tile) => tile.querySelector('.an-kpi-label').textContent === label).querySelector('.an-kpi-value').textContent;

const ownerResourcePath = '/api/owner/resources?range=24h';
const workspaceConfigPath = guild => `/api/guilds/${guild.id}/config`;
const workspaceStatsPath = guild => `/api/guilds/${guild.id}/stats`;
test('a granted admin can request enrollment before they have a workspace', async () => {
  const guild = { id: '9007199254740995', name: 'Delegate community' };
  let pending = false;
  const h = harness(async (url, options) => {
    assert.equal(options.method, 'POST');
    if (url === '/api/me') return response({
      user: { id: '42' }, guilds: [], can_enroll_server: true, is_bot_owner: false,
    });
    if (url === '/api/server-enrollments') return response({
      grant: { grant_id: 'captured-grant' },
      guilds: [guild],
      requests: pending ? [{ guild_id: guild.id, guild_name: guild.name, status: 'pending', request_id: 'first' }] : [],
    });
    if (url === `/api/server-enrollments/${guild.id}/request`) {
      assert.deepEqual(JSON.parse(options.body), { grant_id: 'captured-grant' });
      pending = true;
      return response({ changed: true });
    }
    assert.fail(`unexpected request ${url}`);
  });
  await h.app.init();
  await settle();
  const content = h.nodes.get('#content');
  assert.equal(content.querySelector('h2').textContent, 'Your servers');
  assert.equal(h.nodes.get('#tabs [data-tab="servers"]'), null);
  await fire([...content.querySelectorAll('button')].find(btn => btn.textContent === 'Request enrollment'), 'click');
  assert.match(content.textContent, /Delegate community.*Awaiting approval/);
  assert.doesNotMatch(content.textContent, /Invite bot/);
});

test('Your servers asks for both approvals only after a new applicant submits', async () => {
  const guild = { id: '9007199254740995', name: 'Starting community', access: 'manage', enrolled: false };
  const mutations = [];
  let submitted = false;
  const h = harness(async (url, options) => {
    if (url === '/api/me') return response({
      user: { id: '42' }, guilds: [guild], can_request_server_enrollment: true,
    });
    if (url === '/api/server-enrollments') return response({
      grant: null,
      managed_servers: [{ ...guild, status: submitted ? 'pending' : 'bot_not_invited', can_request: !submitted }],
      admin_request: submitted ? { denied: false } : null,
      requests: submitted ? [{
        guild_id: guild.id, guild_name: guild.name, request_id: 'server-request', status: 'pending',
        needs_admin_approval: true,
      }] : [],
    });
    if (url === `/api/server-enrollments/${guild.id}/request`) {
      mutations.push(JSON.parse(options.body));
      submitted = true;
      return response({ changed: true });
    }
    assert.fail(`unexpected request ${url}`);
  });
  await h.app.init();
  await settle();
  const content = h.nodes.get('#content');
  assert.equal(content.querySelector('h2').textContent, 'Your servers');
  assert.equal(h.document.querySelector('#tabs [data-tab="dashboard"]'), null);
  assert.deepEqual(mutations, []);
  await fire([...content.querySelectorAll('button')].find(btn => btn.textContent === 'Request enrollment'), 'click');
  assert.deepEqual(mutations, [{}]);
  assert.match(content.textContent, /Your server admin request is awaiting approval/);
  assert.match(content.textContent, /Starting community.*Awaiting server admin approval/);
});

test('Your servers explains a hidden reservation and missing Discord role scope', async () => {
  const guild = { id: '9007199254740995', name: 'Available community' };
  let grant = null;
  const h = harness(async (url) => {
    if (url === '/api/me') return response({
      user: { id: '42' }, guilds: [], can_request_server_enrollment: true, role_scope_missing: true,
    });
    assert.equal(url, '/api/server-enrollments');
    return response({
      grant, managed_servers: [{ ...guild, status: 'bot_not_invited', can_request: true }],
      admin_request: grant ? null : { denied: false },
      requests: [], unavailable_reservations: 1,
    });
  });
  await h.app.init();
  await settle();
  const content = h.nodes.get('#content');
  assert.equal(content.querySelector('h2').textContent, 'Your servers');
  assert.match(content.textContent, /Sign out and sign in again so jModGuard can check your server roles/);
  assert.match(content.textContent, /still uses an enrollment slot.*Ask the instance owner to release it/);
  assert.match(content.textContent, /Available community.*Bot not invited/);
  assert.ok(![...content.querySelectorAll('button')].some(button => button.textContent === 'Request enrollment'));

  grant = { grant_id: 'approved-grant', server_limit: 1 };
  await fire([...content.querySelectorAll('button')].find(button => button.textContent === 'Refresh'), 'click');
  assert.match(content.textContent, /Your server admin access is approved/);
  assert.match(content.textContent, /still uses an enrollment slot.*Ask the instance owner to release it/);
});

test('Server approvals disables server approval until the matching admin request is approved', async () => {
  const user = '42', guild = '9007199254740995';
  const application = { user_id: user, request_id: 'admin-request' };
  const server = { user_id: user, guild_id: guild, guild_name: 'Starting community', request_id: 'server-request' };
  let adminApproved = false;
  const reviews = [];
  const h = harness(async (url, options) => {
    if (url === '/api/me') return response({
      user: { id: '99' }, guilds: [], is_system_admin: true, can_request_server_enrollment: true,
    });
    if (url === '/api/server-enrollments/pending') return response({
      admin_requests: adminApproved ? [] : [application],
      requests: [{ ...server, needs_admin_approval: !adminApproved }],
    });
    reviews.push([url, JSON.parse(options.body)]);
    if (url.endsWith('/approve')) adminApproved = true;
    return response({ changed: true });
  });
  await h.app.init();
  await settle();
  const content = h.nodes.get('#content');
  const approvals = () => [...content.querySelectorAll('button')].filter(btn => btn.textContent === 'Approve');
  assert.equal(approvals().length, 2);
  assert.equal(approvals()[0].disabled, false);
  assert.equal(approvals()[1].disabled, true);
  assert.match(content.textContent, /Approve the server admin request first/);
  await fire(approvals()[0], 'click');
  await settle();
  assert.equal(approvals().length, 1);
  assert.equal(approvals()[0].disabled, false);
  await fire([...content.querySelectorAll('button')].find(btn => btn.textContent === 'Deny'), 'click');
  assert.deepEqual(reviews, [
    [`/api/server-admin-requests/${user}/approve`, { request_id: application.request_id }],
    [`/api/server-enrollments/${guild}/deny`, { request_id: server.request_id }],
  ]);
});

test('Your servers shows enrollment status and confirms removal before ending access', async () => {
  const id = '9007199254740995';
  const membership = 'live-enrollment';
  const requestId = 'approved-request';
  const active = { id, name: 'Set up community', icon: 'a1b2c3' };
  const pending = { id: '20', name: 'Pending community' };
  const notInvited = { id: '30', name: 'Uninvited community' };
  const notEnrolled = { id: '40', name: 'Unenrolled community' };
  const approved = { id: '50', name: 'Approved community' };
  const inviteUrl = 'https://discord.com/oauth2/authorize?guild_id=50';
  const enrollmentActions = [];
  const inviteVisits = [];
  let botJoined = false;
  const removals = [];
  const confirmations = [];
  let confirmed = false;
  let removed = false;
  const h = harness(async (url, options) => {
    if (url === '/api/me') return response({
      user: { id: '42' }, can_request_server_enrollment: true,
      guilds: removed ? [] : [{ ...active, enrolled: true, access: 'manage' }],
      enrollment_statuses: removed ? {} : { [id]: 'set_up' },
      enrollment_guilds: [
        { ...pending, enrolled: false, enrollment_status: 'pending' },
        { ...notInvited, enrolled: false, enrollment_status: 'bot_not_invited' },
        { ...notEnrolled, enrolled: false, enrollment_status: 'not_enrolled' },
        ...(removed ? [{ ...active, enrolled: false, enrollment_status: 'not_enrolled' }] : []),
      ],
    });
    if (url === workspaceConfigPath(active)) return response({ enrollment_id: membership });
    if (url === workspaceStatsPath(active)) return response({});
    if (url === '/api/server-enrollments') return response({
      grant: { grant_id: 'current-grant' },
      managed_servers: [
        { ...active, status: removed ? 'not_enrolled' : 'set_up', can_request: removed,
          removal: removed ? null : { enrollment_id: membership, request_id: requestId } },
        { ...pending, status: 'pending', can_request: false },
        { ...notInvited, status: 'bot_not_invited', can_request: true },
        { ...notEnrolled, status: 'not_enrolled', can_request: true },
        { ...approved, status: 'pending', can_request: false },
      ],
      requests: [
        { guild_id: pending.id, request_id: 'pending-request', status: 'pending' },
        { guild_id: approved.id, request_id: 'install-request', status: 'approved', needs_install: !botJoined },
      ],
    });
    if (url === '/api/server-enrollments/50/install' || url === '/api/server-enrollments/50/finish') {
      enrollmentActions.push([url, JSON.parse(options.body)]);
      return response(url.endsWith('/install') ? { install_url: inviteUrl } : { changed: true });
    }
    if (url === `/api/server-enrollments/${id}`) {
      removals.push([options.method, JSON.parse(options.body)]);
      removed = true;
      return response({ changed: true });
    }
    assert.fail(`unexpected request ${url}`);
  }, new Map(), new Map(), message => {
    confirmations.push(message);
    return confirmed;
  });
  h.location.assign = url => inviteVisits.push(url);
  await h.app.init();
  await settle();
  await fire(h.nodes.get('#guild-select'), 'click');
  const option = guildId => h.document.querySelector(`#guild-option-${guildId}`);
  assert.ok(option(id).querySelector('[data-icon="check-circle"]'));
  assert.ok(option(pending.id).querySelector('[data-icon="clock"]'));
  assert.equal(option(notInvited.id).querySelector('[data-icon]'), null);
  await fire(option(pending.id), 'click');

  const content = h.nodes.get('#content');
  const row = guild => [...content.querySelectorAll('li')].find(item => item.textContent.includes(guild.name));
  const buttonIn = (parent, label) => [...parent.querySelectorAll('button')].find(button => button.textContent === label);
  const remove = () => buttonIn(row(active), 'Remove from system');
  assert.equal(content.querySelector('h2').textContent, 'Your servers');
  assert.match(row(pending).textContent, /Awaiting approval/);
  assert.match(row(notInvited).textContent, /Bot not invited.*Request enrollment/);
  assert.match(row(notEnrolled).textContent, /Not enrolled.*Request enrollment/);
  assert.equal(row(active).querySelector('img').getAttribute('src'), iconUrl(active));
  assert.equal(buttonIn(row(pending), 'Invite bot'), undefined);
  assert.equal(buttonIn(row(approved), 'Finish enrollment'), undefined);
  await fire(buttonIn(row(approved), 'Invite bot'), 'click');
  assert.deepEqual(inviteVisits, [inviteUrl]);
  botJoined = true;
  await fire(buttonIn(content, 'Refresh'), 'click');
  assert.equal(h.nodes.get('#guild-select-value').textContent, pending.name);
  assert.equal(buttonIn(row(approved), 'Invite bot'), undefined);
  await fire(buttonIn(row(approved), 'Finish enrollment'), 'click');
  assert.deepEqual(enrollmentActions, [
    ['/api/server-enrollments/50/install', { request_id: 'install-request' }],
    ['/api/server-enrollments/50/finish', { request_id: 'install-request' }],
  ]);

  await fire(remove(), 'click');
  assert.deepEqual(removals, []);
  assert.match(confirmations[0], /bot stays installed.*configuration and retained data.*kept/i);
  confirmed = true;
  await fire(remove(), 'click');
  assert.deepEqual(removals, [['DELETE', { enrollment_id: membership, request_id: requestId }]]);
  assert.match(row(active).textContent, /Not enrolled.*Request enrollment/);
  assert.equal(remove(), undefined);
});

test('Your servers preserves approved actions with an older API response', async () => {
  const inviteUrl = 'https://discord.com/oauth2/authorize?guild_id=10';
  const approved = { guild_id: '10', guild_name: 'Approved server', status: 'approved', request_id: 'prior-request' };
  const calls = [];
  let installed = false;
  const h = harness(async (url, options) => {
    if (url === '/api/me') return response({ user: { id: '42' }, guilds: [], can_enroll_server: true });
    if (url === '/api/server-enrollments') return response({
      grant: { grant_id: 'existing-grant' }, guilds: [{ id: '20', name: 'Available server' }],
      requests: [{ ...approved, needs_install: !installed }],
    });
    calls.push([url, JSON.parse(options.body)]);
    return response(url.endsWith('/install') ? { install_url: inviteUrl } : { changed: true });
  });
  const visits = [];
  h.location.assign = url => visits.push(url);
  await h.app.init();
  await settle();
  const content = h.nodes.get('#content');
  const button = text => [...content.querySelectorAll('button')].find(candidate => candidate.textContent === text);
  assert.ok(button('Request enrollment'));
  await fire(button('Invite bot'), 'click');
  assert.deepEqual(visits, [inviteUrl]);
  installed = true;
  await fire(button('Refresh'), 'click');
  await fire(button('Finish enrollment'), 'click');
  assert.deepEqual(calls, [
    ['/api/server-enrollments/10/install', { request_id: approved.request_id }],
    ['/api/server-enrollments/10/finish', { request_id: approved.request_id }],
  ]);
});

test('a system admin without a server admin grant can add a bot server', async () => {
  const installUrl = 'https://discord.com/oauth2/authorize?client_id=123456789012345678';
  let granted = true;
  let observed = false;
  let directoryUnavailable = false;
  let revokedReads = 0;
  let overlappingProfileReads = 0;
  let releaseEarlierProfile;
  let releaseProfile;
  let releaseFirstDenial;
  let releaseDirectory;
  const earlierProfile = new Promise(resolve => { releaseEarlierProfile = resolve; });
  const pendingProfile = new Promise(resolve => { releaseProfile = resolve; });
  const firstDenial = new Promise(resolve => { releaseFirstDenial = resolve; });
  const pendingDirectory = new Promise(resolve => { releaseDirectory = resolve; });
  const profile = () => response({
    user: { id: '42' }, guilds: [], is_bot_owner: false, is_system_admin: granted,
    can_enroll_server: !granted, can_request_server_enrollment: true, install_url: granted ? installUrl : null,
    role_discovery_incomplete: granted,
  });
  const previouslyGranted = profile();
  const denied = { ok: false, status: 403, headers: { get: () => null },
    text: async () => JSON.stringify({ error: 'bot owner or system admin required' }) };
  const h = harness(async (url, options) => {
    assert.equal(options.method, 'POST');
    if (url === '/api/me') {
      if (granted) return profile();
      overlappingProfileReads++;
      return overlappingProfileReads === 1 ? earlierProfile : pendingProfile;
    }
    if (url === '/api/server-enrollments/pending') return response({ requests: [] });
    if (url === '/api/server-enrollments') return response({ requests: [], guilds: [] });
    if (url === '/api/owner-servers') {
      if (granted && directoryUnavailable) return {
        ok: false, status: 503, headers: { get: () => null },
        text: async () => JSON.stringify({ error: 'directory unavailable' }),
      };
      if (granted) return response({ servers: observed ? [directoryServer] : [] });
      revokedReads++;
      return revokedReads === 1 ? firstDenial : pendingDirectory;
    }
    assert.fail(`unexpected request ${url}`);
  });
  await h.app.init();
  const botServersTab = () => h.nodes.get('#tabs [data-tab="servers"]');
  assert.ok(botServersTab());
  assert.equal(h.nodes.get('#tabs [data-tab="server-enrollment"]')?.textContent.trim(), 'Your servers');
  assert.equal(h.nodes.get('#tabs [data-tab="server-admins"]'), null);
  await fire(botServersTab(), 'click');
  const content = h.nodes.get('#content');
  assert.equal(content.querySelector('h2').textContent, 'Bot servers');
  const install = content.querySelector('a[aria-label^="Add server"]');
  assert.equal(install?.getAttribute('href'), installUrl);
  assert.equal(install?.getAttribute('target'), '_blank');
  observed = true;
  const refresh = () => [...content.querySelectorAll('button')].find(button => button.textContent === 'Refresh');
  await fire(refresh(), 'click');
  assert.match(content.textContent, /Alpha/);
  assert.doesNotMatch(content.textContent, /Manage server access/);
  assert.equal(content.querySelector('button[aria-label="Remove"]'), null);

  directoryUnavailable = true;
  await fire(refresh(), 'click');
  assert.match(content.textContent, /directory unavailable/);
  assert.equal(content.querySelector('a[aria-label^="Add server"]')?.getAttribute('href'), installUrl,
    'directory data failure leaves the current system admin able to install');

  granted = false;
  try {
    await fire(refresh(), 'click');
    const retryDiscovery = [...h.document.querySelectorAll('button')]
      .find(button => button.textContent === 'Retry server discovery');
    await fire(retryDiscovery, 'click');
    assert.equal(overlappingProfileReads, 1);
    releaseFirstDenial(denied);
    await settle();
    assert.equal(overlappingProfileReads, 2);
    assert.equal(content.querySelector('a[aria-label^="Add server"]'), null);
    releaseEarlierProfile(previouslyGranted);
    await settle();
    await fire(refresh(), 'click');
    assert.equal(revokedReads, 2);
    assert.equal(content.querySelector('a[aria-label^="Add server"]'), null,
      'a pending directory read cannot restore the link before authorization is confirmed');
  } finally {
    releaseFirstDenial(denied);
    releaseEarlierProfile(previouslyGranted);
    releaseDirectory(denied);
    releaseProfile(profile());
    await settle();
  }
  assert.equal(botServersTab(), null);
  assert.equal(content.querySelector('a[aria-label^="Add server"]'), null);
});

test('a superseded profile refresh cannot replace the workspace with startup feedback', async () => {
  let releaseEarlier;
  const earlierResponse = new Promise(resolve => { releaseEarlier = resolve; });
  const warmingUp = {
    ok: false, status: 503, headers: { get: () => null },
    text: async () => JSON.stringify({ error: 'not ready' }),
  };
  let reads = 0;
  const h = harness(async (url) => {
    assert.equal(url, '/api/me');
    reads++;
    if (reads === 1) return earlierResponse;
    if (reads === 2) return warmingUp;
    return response({ user: { id: '42' }, guilds: [] });
  });

  const earlier = h.app.init();
  const current = h.app.init();
  await settle();
  assert.match(h.nodes.get('#startup-status').textContent, /Waiting for the API/);
  const retry = [...h.timers.values()].find(timer => timer.delay === 500);
  assert.ok(retry, 'the current profile request retries a transient error');
  await retry.fn();
  await current;
  assert.equal(h.nodes.get('#main-view').classList.contains('hidden'), false);

  releaseEarlier(warmingUp);
  await settle();
  assert.equal(h.nodes.get('#main-view')?.classList.contains('hidden'), false,
    'a transient response for the obsolete profile must leave the workspace visible');
  await earlier;
  assert.equal(reads, 3);
});

function restoreResourcesFixture(guilds, configRead, preview = false, identity = {}) {
  const calls = [];
  const user = { id: '123456789012345678' };
  const h = harness(async (url, options) => {
    calls.push({ url, method: options.method, headers: options.headers });
    if (url === '/api/me') return response({ user, guilds, is_bot_owner: true, preview, ...identity });
    if (url === ownerResourcePath) return response(resourceSnapshot());
    if (url.endsWith('/config')) return configRead(url);
    if (url.endsWith('/stats')) return response({});
    throw new Error(`unexpected request ${url}`);
  });
  if (preview) h.session.set('jmodguard_preview', 'fixture-preview');
  h.storage.set(h.app.workspaceKey(), JSON.stringify({ guildId: guilds[0]?.id, tab: 'resources' }));
  return { h, calls, urls: () => calls.map(({ url }) => url) };
}

test('a system admin can grant and approve enrollment without an owner workspace', async () => {
  const userId = '9007199254740997';
  const guildId = '9007199254740999';
  const requestId = 'a'.repeat(32);
  const request = { guild_id: guildId, user_id: userId, guild_name: 'Enrolling server', request_id: requestId };
  let pending = false;
  let granted = false;
  let unavailable = false;
  let delayedRead = null;
  const h = harness(async (url, options) => {
    assert.equal(options.method, 'POST');
    if (url === '/api/me') return response({
      user: { id: '42' }, guilds: [], is_bot_owner: false, is_system_admin: true,
    });
    if (url === '/api/server-enrollments/pending') {
      if (unavailable) return readFailure(503, 'Approval queue temporarily unavailable');
      if (delayedRead) {
        const read = delayedRead;
        delayedRead = null;
        return read.promise;
      }
      return response({
        requests: pending ? [request] : [],
      });
    }
    if (url === '/api/server-admins/grant') {
      assert.deepEqual(JSON.parse(options.body), { user_id: userId });
      granted = true;
      return response({ changed: true });
    }
    if (url === `/api/server-enrollments/${guildId}/approve`) {
      assert.deepEqual(JSON.parse(options.body), { request_id: requestId });
      pending = false;
      unavailable = true;
      return response({ changed: true });
    }
    assert.fail(`unexpected request ${url}`);
  });
  await h.app.init();
  await settle();
  const content = h.nodes.get('#content');
  assert.equal(content.querySelector('h2').textContent, 'Server approvals');
  assert.match(content.textContent, /No requests awaiting approval/);
  visibility(h, 'hidden');
  pending = true;
  h.advanceTime(180000);
  visibility(h, 'visible');
  await settle();
  assert.match(content.textContent, /Enrolling server/, 'returning after the refresh interval reads new requests');
  for (const ownerTab of ['server-admins', 'system-admins']) {
    assert.equal(h.nodes.get(`#tabs [data-tab="${ownerTab}"]`), null);
  }
  assert.equal(h.document.querySelector('a[href="/administration/index.html"]'), null);
  const input = content.querySelector('input');
  input.value = userId;
  await fire(input, 'input');
  const button = label => [...content.querySelectorAll('button')].find(node => node.textContent === label);
  await fire(button('Grant access'), 'click');
  assert.equal(granted, true);
  const approve = button('Approve');
  approve.focus();
  const revalidation = Promise.withResolvers();
  delayedRead = revalidation;
  visibility(h, 'hidden');
  h.advanceTime(180000);
  visibility(h, 'visible');
  await settle();
  assert.equal(delayedRead, null, 'the queue started its scheduled read');
  assert.ok(h.document.activeElement === approve, 'a pending queue read preserves focus');
  revalidation.resolve(response({ requests: [request] }));
  await settle();
  assert.ok(h.document.activeElement === approve, 'refreshing the same request preserves focus');
  await fire(approve, 'click');
  assert.equal(pending, false);
  assert.match(content.querySelector('[role="alert"]')?.textContent ?? '', /Approval queue temporarily unavailable/);
  assert.equal(button('Approve'), undefined, 'a failed refresh leaves no stale approval action');
  unavailable = false;
  await fire(button('Refresh'), 'click');
  assert.match(content.textContent, /No requests awaiting approval/);
});

test('the owner can add and remove a system admin from the roster', async () => {
  const userId = '9007199254740997';
  const grantId = 'a'.repeat(32);
  let admins = [];
  let unavailable = false;
  let delayedRead = null;
  const h = harness(async (url, options) => {
    if (url === '/api/me') return response({
      user: { id: '99' }, guilds: [], is_bot_owner: true, is_system_admin: false,
    });
    if (url === '/api/system-admins') {
      assert.equal(options.method, 'POST');
      if (unavailable) return readFailure(503, 'System admin roster temporarily unavailable');
      if (delayedRead) {
        const read = delayedRead;
        delayedRead = null;
        return read.promise;
      }
      return response({ admins });
    }
    if (url === '/api/system-admins/grant') {
      assert.equal(options.method, 'POST');
      assert.deepEqual(JSON.parse(options.body), { user_id: userId });
      admins = [{ user_id: userId, grant_id: grantId }];
      return response({ changed: true });
    }
    if (url === `/api/system-admins/${userId}`) {
      assert.equal(options.method, 'DELETE');
      assert.deepEqual(JSON.parse(options.body), { grant_id: grantId });
      admins = [];
      unavailable = true;
      return response({ changed: true });
    }
    assert.fail(`unexpected request ${url}`);
  });
  await h.app.init();
  await fire(h.nodes.get('#hub-nav [data-hub="fleet"]'), 'click');
  await fire(h.nodes.get('#tabs [data-tab="system-admins"]'), 'click');
  const content = h.nodes.get('#content');
  assert.equal(content.querySelector('h2').textContent, 'System admins');
  assert.match(content.textContent, /No system admins/);
  const input = content.querySelector('input');
  input.value = userId;
  await fire(input, 'input');
  const button = label => [...content.querySelectorAll('button')].find(node => node.textContent === label);
  await fire(button('Grant access'), 'click');
  assert.match(content.textContent, new RegExp(userId));
  const revoke = button('Revoke access');
  revoke.focus();
  const revalidation = Promise.withResolvers();
  delayedRead = revalidation;
  const refresh = [...h.timers].find(([, timer]) => timer.delay === 180000);
  assert.ok(refresh, 'a visible roster schedules the next refresh');
  h.timers.delete(refresh[0]);
  h.advanceTime(refresh[1].delay);
  await refresh[1].fn();
  await settle();
  assert.equal(delayedRead, null, 'the roster started its scheduled read');
  assert.ok(h.document.activeElement === revoke, 'a pending roster read preserves focus');
  revalidation.resolve(response({ admins }));
  await settle();
  assert.ok(h.document.activeElement === revoke, 'refreshing the same grant preserves focus');
  await fire(revoke, 'click');
  assert.match(content.querySelector('[role="alert"]')?.textContent ?? '', /System admin roster temporarily unavailable/);
  assert.equal(button('Revoke access'), undefined, 'a failed refresh leaves no stale revoke action');
  unavailable = false;
  await fire(button('Refresh'), 'click');
  assert.match(content.textContent, /No system admins/);
});

test('restored Bot Resources defers a slow guild configuration until Dashboard opens', async () => {
  const [guild] = switcherGuilds;
  const config = Promise.withResolvers();
  const { h, calls, urls } = restoreResourcesFixture([guild], () => config.promise);
  const startup = h.app.init();
  await settle();
  assert.deepEqual(urls(), ['/api/me', ownerResourcePath]);
  await startup;
  assert.equal(h.nodes.get('#content h2')?.textContent, 'Bot Resources');

  await fire(h.nodes.get('#hub-nav [data-hub="command"]'), 'click');
  assert.deepEqual(urls(), ['/api/me', ownerResourcePath, workspaceConfigPath(guild)]);
  assert.match(h.nodes.get('#content').textContent, /Loading your workspace/);
  config.resolve(response({ enrollment_id: 'guild-membership' }));
  await settle();
  const dashboardCalls = calls.filter(({ url }) => url === workspaceStatsPath(guild) || url === `/api/guilds/${guild.id}/analytics?days=30`);
  assert.ok(dashboardCalls.some(({ url }) => url === workspaceStatsPath(guild)));
  assert.ok(dashboardCalls.every(({ method, headers }) => method === 'POST' && headers['x-jmodguard-enrollment'] === 'guild-membership'));
});

for (const switchServer of [false, true]) {
  test(`Bot Resources stays mounted when delayed guild config arrives ${switchServer ? 'after a server switch' : 'for the same server'}`, async () => {
    const [first, second] = switcherGuilds;
    const pending = Promise.withResolvers();
    const { h, calls, urls } = restoreResourcesFixture([first, second], url => url === workspaceConfigPath(first)
      ? pending.promise : response({ enrollment_id: 'second-membership' }));
    const startup = h.app.init();
    await settle();
    assert.deepEqual(urls(), ['/api/me', ownerResourcePath]);
    await startup;

    await fire(h.nodes.get('#hub-nav [data-hub="command"]'), 'click');
    assert.equal(urls().at(-1), workspaceConfigPath(first));
    await fire(h.nodes.get('#hub-nav [data-hub="analytics"]'), 'click');
    await fire(h.nodes.get('#tabs [data-tab="resources"]'), 'click');
    const header = h.nodes.get('#content h2');
    assert.equal(header?.textContent, 'Bot Resources');
    const ownerCalls = urls().slice();
    if (switchServer) {
      await fire(h.nodes.get('#guild-select'), 'click');
      await fire(h.document.querySelectorAll('#guild-select-list [role=option]')[1], 'click');
      assert.equal(h.app.state.guildId, second.id);
      assert.equal(h.nodes.get('#guild-select-value').textContent, second.name);
    }
    pending.resolve(response({ enrollment_id: 'first-membership' }));
    await settle();
    assert.deepEqual(urls(), ownerCalls);
    assert.equal(h.nodes.get('#content h2'), header);

    await fire(h.nodes.get('#hub-nav [data-hub="command"]'), 'click');
    const afterUrls = urls().slice(ownerCalls.length);
    const targetGuild = switchServer ? second : first;
    if (switchServer) assert.equal(afterUrls[0], workspaceConfigPath(second));
    assert.ok(afterUrls.includes(workspaceStatsPath(targetGuild)));
    const statsCall = calls.slice(ownerCalls.length).find(({ url }) => url === workspaceStatsPath(targetGuild));
    assert.equal(statsCall.headers['x-jmodguard-enrollment'], switchServer ? 'second-membership' : 'first-membership');
  });
}

test('retrying server discovery on Bot Resources defers a fresh enrollment until Dashboard opens', async () => {
  const [guild] = switcherGuilds;
  const identity = { role_discovery_incomplete: true };
  let enrollment = 'old-membership';
  const { h, calls, urls } = restoreResourcesFixture(
    [guild], () => response({ enrollment_id: enrollment }), false, identity,
  );
  await h.app.init();
  await fire(h.nodes.get('#hub-nav [data-hub="command"]'), 'click');
  await settle();
  const firstStats = calls.find(({ url }) => url === workspaceStatsPath(guild));
  assert.equal(firstStats.headers['x-jmodguard-enrollment'], 'old-membership');
  await fire(h.nodes.get('#hub-nav [data-hub="analytics"]'), 'click');
  await fire(h.nodes.get('#tabs [data-tab="resources"]'), 'click');

  enrollment = 'replacement-membership';
  identity.role_discovery_incomplete = false;
  const beforeRetry = calls.length;
  const retry = [...h.document.querySelectorAll('button')].find(button => button.textContent === 'Retry server discovery');
  assert.ok(retry);
  await fire(retry, 'click');
  await settle();
  const discoveryCalls = urls().slice(beforeRetry).filter(url => url === '/api/me' || url === workspaceConfigPath(guild));
  assert.deepEqual(discoveryCalls, ['/api/me']);

  const beforeDashboard = calls.length;
  await fire(h.nodes.get('#hub-nav [data-hub="command"]'), 'click');
  await settle();
  const afterCalls = calls.slice(beforeDashboard);
  assert.equal(afterCalls[0].url, workspaceConfigPath(guild));
  const freshStats = afterCalls.find(({ url }) => url === workspaceStatsPath(guild));
  assert.ok(freshStats);
  assert.equal(freshStats.headers['x-jmodguard-enrollment'], 'replacement-membership');
});

test('restored Bot Resources honors preview permissions and owner sessions without servers', async () => {
  const [guild] = switcherGuilds;
  const preview = restoreResourcesFixture([{ ...guild, access: 'dashboard' }], () => response({ enrollment_id: 'preview-membership' }), true);
  await preview.h.app.init();
  await settle();
  assert.ok(preview.urls().includes('/api/me'));
  assert.ok(preview.urls().includes(workspaceConfigPath(guild)));
  assert.ok(preview.urls().includes(workspaceStatsPath(guild)));
  assert.ok(!preview.urls().some(url => /owner|database-usage|platform/.test(url)));
  assert.ok(preview.calls.every(({ headers }) => headers['x-jmodguard-preview'] === 'fixture-preview'));
  assert.equal(preview.h.nodes.get('#tabs [data-tab="resources"]'), null);
  assert.ok(preview.h.nodes.get('#preview-banner'));

  const owner = restoreResourcesFixture([], () => { throw new Error('no selected server'); });
  await owner.h.app.init();
  await settle();
  assert.deepEqual(owner.urls(), ['/api/me', ownerResourcePath]);
  assert.equal(owner.h.nodes.get('#content h2')?.textContent, 'Bot Resources');
  assert.equal(owner.h.nodes.get('#guild-select'), null);
});

test('Bot Resources shows both processes against their limits with activity and cost drivers', async () => {
  const calls = [];
  const h = ownerHarness(async (url, options) => { calls.push([url, options.method]); return response(resourceSnapshot()); });
  h.app.navigate('resources');
  await settle();
  assert.deepEqual(calls, [['/api/owner/resources?range=24h', 'POST']], 'one owner read');
  const page = h.nodes.get('#content');
  assert.equal(page.querySelector('.page-header h2').textContent, 'Bot Resources');
  assert.equal(page.querySelector('[aria-label="Last 24 hours"]').getAttribute('aria-pressed'), 'true');
  const [bot, api] = resourceCards(h);
  assert.equal(bot.querySelector('.du-title').textContent, 'Bot');
  assert.equal(api.querySelector('.du-title').textContent, 'API');
  assert.equal(bot.querySelector('.du-health').textContent, 'Ready');
  assert.equal(resourceMetricValue(bot, 'CPU'), '25.0% of 0.50 CPU limit');
  assert.match(textOf(bot.querySelector('.br-metric')), /2 schedulable CPUs/);
  assert.equal(resourceMetricValue(api, 'Memory'), '244.14 MiB of 488.28 MiB (50.0%)');
  assert.match(textOf(api), /Source: cgroup stat/);
  assert.match(textOf(api), /peak 286\.1 MiB in last 24 hours/);
  assert.equal(resourceFact(bot, 'Commit'), '0123456789ab');
  assert.equal(resourceFact(bot, 'Pod'), 'pod-7');
  assert.equal(resourceFact(bot, 'Uptime'), '3 h 0 min');
  assert.equal(resourceFact(bot, 'Restarts in last 24 hours'), '1');
  assert.equal(resourceFact(bot, 'Container filesystem'), 'Not measured: its totals are the host\'s disk');
  assert.equal(resourceFact(bot, 'Temporary files'), '4.1 KB of 64.0 MB in /tmp');
  assert.ok(findNode(bot, n => n.localName === 'button' && n.textContent === 'Database Usage'), 'links to Database Usage for database size');
  assert.equal(resourceTileValue(h, 'Gateway/min'), '12.0');
  assert.equal(resourceTileValue(h, 'Discord 429s'), '2');
  assert.equal(resourceTileValue(h, 'Shard latency'), '45 ms');
  assert.equal(resourceTileValue(h, 'Lease gen.'), '9');
  assert.equal(resourceTileValue(h, 'Guilds'), '3');
  assert.equal(resourceTileValue(h, 'Capture queue'), '2 · 2.0 KB');
  assert.equal(resourceTileValue(h, 'Requests/min'), '4.00');
  assert.equal(resourceTileValue(h, 'p95 latency'), '100 ms');
  assert.equal(resourceTileValue(h, 'Active sessions'), '1');
  assert.equal(resourceTileValue(h, 'OAuth 429s'), '1');
  const ranks = (label) => [...page.querySelector(`ol[aria-label="${label}"]`).querySelectorAll('li')]
    .map((row) => [row.querySelector('.an-rank-label').textContent, row.querySelector('.an-rank-count').textContent]);
  assert.deepEqual(ranks('Discord requests by route'), [['/users/@me/guilds', '40'], ['/users/@me', '20']]);
  assert.deepEqual(ranks('Discord 429s by route'), [['/users/@me/guilds', '2']]);
  const costs = Object.fromEntries([...page.querySelectorAll('.br-costs tbody tr')].map((row) => [row.querySelector('th').textContent, [...row.querySelectorAll('td')].map((cell) => cell.textContent)]));
  assert.deepEqual(costs['Database round trips'], ['20.0', '20.0']);
  assert.deepEqual(costs['API response bytes'], ['—', '200.0 KB/min']);
  assert.match(costs['Database rows read'][0], /^Unavailable/);
  assert.match(textOf(page), /Hosting cost estimate is off/);
  // A bucket without samples breaks the line; it is not drawn at zero.
  const cpuChart = bot.querySelector('.br-metric svg');
  assert.equal(cpuChart.querySelectorAll('polyline.br-tone-avg').length, 1, 'the two samples before the gap');
  assert.equal(cpuChart.querySelectorAll('circle.br-tone-avg').length, 1, 'the lone sample after the gap');
  assert.equal(page.querySelector('.br-chart svg').getAttribute('aria-label').includes('CPU'), true);
});

test('Bot Resources distinguishes history preparation failure and labels reused history stale', async () => {
  for (const cached of [false, true]) {
    const snapshot = resourceSnapshot({
      history_status: 'preparation_failed',
      ...(!cached && {
        bot: { current: resourceCurrent(), history: null },
        api: { current: resourceCurrent(), history: null },
      }),
    });
    const h = ownerHarness(async () => response(snapshot));
    h.app.navigate('resources');
    await settle();
    assert.equal(h.nodes.get('#resources-status').textContent, cached
      ? 'History could not be prepared. Trends are from the last successful read (stale).'
      : 'History could not be prepared. Current API values are live.');
    assert.notEqual(resourceMetricValue(resourceCards(h)[1], 'CPU'), 'Unavailable');
  }
});

test('Bot Resources says Unavailable for unread values and never shows them as zero', async () => {
  const snapshot = resourceSnapshot({
    history_status: 'unavailable',
    bot: { current: { availability: 'unavailable', stale: false }, history: null },
    api: {
      current: resourceCurrent({ cpu_tenths: null, memory: null, disk: [], gauges: {}, info: { ...resourceCurrent().info, cpu_limit: null, schedulable_cpus: null, commit: null, pod: null, region: null } }),
      history: null,
    },
  });
  const h = ownerHarness(async () => response(snapshot));
  h.app.navigate('resources');
  await settle();
  const [bot, api] = resourceCards(h);
  assert.equal(bot.querySelector('.du-health').textContent, 'Unavailable');
  assert.match(textOf(bot), /has not saved a status yet/);
  assert.equal(resourceMetricValue(bot, 'CPU'), 'Unavailable');
  assert.equal(resourceMetricValue(api, 'CPU'), 'Unavailable');
  assert.equal(resourceMetricValue(api, 'Memory'), 'Unavailable');
  assert.match(textOf(api), /peak unavailable/);
  assert.match(textOf(api), /Unavailable: Commit, Restarts in last 24 hours, Pod, Region\./);
  assert.match(h.nodes.get('#resources-status').textContent, /History is unavailable/);
  for (const label of ['Gateway/min', 'Discord 429s', 'Shard latency', 'Guilds', 'Requests/min', 'p95 latency', 'Active sessions', '5xx']) {
    assert.equal(resourceTileValue(h, label), '—', `${label} is unavailable, not 0`);
  }
  const costs = [...h.nodes.get('#content').querySelectorAll('.br-costs tbody tr')].map((row) => textOf(row));
  assert.ok(costs.every((row) => !/\b0(\.0+)?\b/.test(row)), costs.join(' | '));
  assert.ok([...h.nodes.get('#content').querySelectorAll('.br-chart-empty')].length >= 4, 'empty charts say so');
});

test('Bot Resources hides Bunny costs without config and renders partial provider history', async () => {
  let snapshot = resourceSnapshot();
  const h = ownerHarness(async () => response(snapshot));
  h.app.navigate('resources');
  await settle();
  const section = () => h.nodes.get('#content').querySelector('[aria-labelledby="resources-bunny-costs"]');
  const detail = () => section().querySelector('[aria-label="Magic Containers month-to-date estimate components"]');
  assert.equal(section(), null);

  const sampledAt = new Date(RESOURCE_NOW_MS - 5 * 24 * 3600e3).toISOString();
  snapshot = resourceSnapshot({ provider: {
    status: 'configured', month: '2026-11',
    magic_containers: { status: 'available', configured_resources: 1, month_to_date_usd: 2.25, projected_usd: 4.75, last_updated_secs: RESOURCE_NOW_MS / 1000 },
    magic_breakdown: { cpu: 0.02, ram: 0.30, egress: 0.75, volume: null },
    magic_cpu_hourly_averages: { sampled_at: sampledAt, min: 1.04 * 0.08, max: 1.23 * 0.08 },
    database: { status: 'unavailable', configured_resources: 1 },
    storage: { status: 'unavailable', configured_resources: 1, month_to_date_usd: 0.005, projected_usd: 0.01, last_updated_secs: RESOURCE_NOW_MS / 1000, partial: true },
    cdn: { status: 'unavailable' },
    history: [{ month: '2026-10', magic_containers: { usd: 3.25, partial: false }, database: { usd: 0 }, storage: null }],
  } });
  await fire(h.nodes.get('#refresh-resources'), 'click');
  const panel = section();
  assert.ok(panel);
  assert.match(textOf(panel), /2026-11 \(UTC\)/);
  assert.match(textOf(panel), /Bunny’s monthly figure is the authoritative Magic Containers projection/);
  assert.match(textOf(panel), /Partial estimates cover CPU, RAM, egress, and allocated volumes when available/);
  assert.match(textOf(panel), /Projected month \(USD\)Month-to-date estimate \(USD\)/);
  assert.equal(panel.querySelector('[aria-labelledby="resources-bunny-history"] thead th:nth-child(2)').textContent, 'Subtotal of known estimates');
  assert.match(textOf(detail()), /CPU cost\$0\.02Estimated hourly average CPU cores per pod0\.08–0\.1/);
  assert.match(textOf(panel), /volume chart units are unverified/);
  assert.match(textOf(detail()), /VolumesNot available/);
  const sampleTime = detail().querySelector('dd time');
  assert.equal(sampleTime?.dateTime, sampledAt);
  assert.equal(sampleTime.textContent, new Date(sampledAt).toLocaleString(undefined, { timeZoneName: 'short' }));
  assert.match(textOf(sampleTime.closest('dd')), /0\.08–0\.1 · Sampled /);
  assert.equal(panel.querySelector('tbody strong').textContent, '$4.75');
  assert.match(textOf(panel), /Magic Containers\$4.75\$2.25 \(partial\)/);
  assert.match(textOf(panel), /Database \(1 database\)Not available/);
  assert.match(textOf(panel), /Storage\$0.01<\$0.01 \(partial\).*last successful figures shown/);
  assert.doesNotMatch(textOf(panel), /\bCDN\b/);
  assert.match(textOf(panel), /2026-10\$3.25\$3.25 \(partial\)\$0.00Not available/);
  assert.ok(h.nodes.get('#content').querySelector('[aria-labelledby="resources-memory-billing"]'));

  snapshot.provider.magic_containers.month_to_date_usd = null;
  snapshot.provider.magic_breakdown.egress = null;
  snapshot.provider.magic_breakdown.egress_rate_unknown = true;
  snapshot.provider.magic_breakdown.volume = 0;
  snapshot.provider.magic_cpu_hourly_averages.max = snapshot.provider.magic_cpu_hourly_averages.min;
  delete snapshot.provider.magic_cpu_hourly_averages.sampled_at;
  snapshot.provider.history[0].magic_containers = { usd: null, egress_rate_unknown: true, partial: true };
  await fire(h.nodes.get('#refresh-resources'), 'click');
  assert.match(textOf(section()), /Magic Containers\$4.75Not available/);
  assert.match(textOf(section()), /EgressUnknown regional rate/);
  assert.match(textOf(detail()), /Volumes\$0\.00/);
  assert.match(textOf(section()), /2026-10\$0.00Unknown egress rate \(partial\)/);
  assert.match(textOf(detail()), /0\.08 · Sample time unavailable/);
  assert.equal(detail().querySelector('time'), null);

  const volume = 0.60 * 0.5 / 720;
  snapshot.provider.magic_containers.month_to_date_usd = volume;
  snapshot.provider.magic_containers.partial = true;
  snapshot.provider.magic_breakdown = { cpu: null, ram: null, egress: null, volume, egress_rate_unknown: false };
  delete snapshot.provider.magic_cpu_hourly_averages;
  await fire(h.nodes.get('#refresh-resources'), 'click');
  assert.match(textOf(section()), /Magic Containers\$4\.75<\$0\.01 \(partial\)/);
  for (const label of ['CPU cost', 'RAM', 'Egress']) {
    assert.match(textOf(detail()), new RegExp(`${label}Not available`));
  }
  assert.match(textOf(detail()), /Volumes<\$0\.01/);

  snapshot = resourceSnapshot();
  await fire(h.nodes.get('#refresh-resources'), 'click');
  assert.equal(section(), null);
});

test('Bot Resources labels only incomplete Bunny database projections as partial', async () => {
  const database = {
    status: 'partial', configured_resources: 2, partial: true, projection_partial: true,
    month_to_date_usd: 0, projected_usd: 0, last_updated_secs: RESOURCE_NOW_MS / 1000,
  };
  const snapshot = resourceSnapshot({ provider: {
    status: 'configured', month: '2026-11',
    database,
    magic_containers: { status: 'available', configured_resources: 1, projected_usd: 4.75 },
  } });
  const h = ownerHarness(async () => response(snapshot));
  h.app.navigate('resources');
  await settle();
  const row = (label) => [...h.nodes.get('#content')
    .querySelectorAll('[aria-label="Current Bunny costs"] tbody tr')]
    .find((tr) => tr.querySelector('th').textContent === label);
  const project = () => row('Database').querySelector('td').textContent;

  assert.equal(project(), '$0.00 (partial)');
  assert.equal(row('Magic Containers').querySelector('td strong').textContent, '$4.75');

  database.status = 'unavailable';
  await fire(h.nodes.get('#refresh-resources'), 'click');
  assert.equal(project(), '$0.00 (partial)');
  assert.match(textOf(row('Database')), /Not available · last successful figures shown/);

  delete database.projection_partial;
  database.status = 'partial';
  await fire(h.nodes.get('#refresh-resources'), 'click');
  assert.equal(project(), '$0.00');
});

test('Bot Resources marks unknown Bunny costs in history bars and explains collector failures', async () => {
  let provider = {
    status: 'configured', month: '2026-11',
    magic_containers: { configured_resources: 1 },
    database: { configured_resources: 1 },
    history: [
      { month: '2026-07', magic_containers: { usd: 2 }, database: { usd: 0 } },
      { month: '2026-08', magic_containers: { usd: null, egress_rate_unknown: true }, database: { usd: 1 } },
      { month: '2026-09', magic_containers: { usd: null, egress_rate_unknown: true }, database: null },
      { month: '2026-10', magic_containers: { usd: 0 }, database: { usd: 0 } },
    ],
  };
  const h = ownerHarness(async () => response(resourceSnapshot({ provider })));
  h.app.navigate('resources');
  await settle();
  const section = () => h.nodes.get('#content').querySelector('[aria-labelledby="resources-bunny-costs"]');
  const bars = [...section().querySelectorAll('.du-share')];
  assert.deepEqual(bars.map(bar => bar.classList.contains('du-share-unknown')), [false, true, true, false]);
  assert.deepEqual(bars.map(bar => [...bar.querySelectorAll('.du-share-part')].map(part => parseFloat(part.style.width))),
    [[100], [50], [], []]);
  assert.match(bars[1].getAttribute('aria-label'), /Magic Containers Unknown egress rate, Database \$1\.00/);
  assert.match(textOf(bars[2].closest('td')), /Not available/);
  assert.match(textOf(bars[3].closest('td')), /\$0\.00/);

  for (const [reason, message] of [
    ['invalid_collector_configuration', /Check the scoped statistics keys and resource IDs/],
    ['collector_start_failed', /could not start. Check the API logs/],
  ]) {
    provider = { status: 'unavailable', reason };
    await fire(h.nodes.get('#refresh-resources'), 'click');
    assert.match(textOf(section()), message);
    assert.equal(section().querySelector('table'), null);
  }
});

test('Bot Resources marks where a Bunny resource changed in the same history series', async () => {
  const provider = {
    status: 'configured', month: '2026-11',
    magic_containers: { configured_resources: 1 },
    storage: { configured_resources: 1 },
    history: [
      { month: '2026-09', storage: { usd: 7.5, partial: false } },
      {
        month: '2026-10',
        // One app's estimate is known and the other's egress rate is not.
        magic_containers: { usd: 1.25, partial: false, egress_rate_unknown: true },
        storage: { usd: 10.25, partial: true, resource_changed: true },
      },
    ],
  };
  const h = ownerHarness(async () => response(resourceSnapshot({ provider })));
  h.app.navigate('resources');
  await settle();
  const history = h.nodes.get('#content').querySelector('[aria-labelledby="resources-bunny-history"]');
  const [september, october] = history.querySelectorAll('tbody tr');
  assert.match(textOf(september), /^2026-09\$7\.50/);
  assert.doesNotMatch(textOf(september), /resource changed/);
  assert.match(textOf(october), /^2026-10\$11\.50\$1\.25 \+ unknown egress rate \(partial\)Not available\$10\.25 \(partial\) \(resource changed\)$/);
  const bar = october.querySelector('.du-share');
  assert.ok(bar.classList.contains('du-share-unknown'));
  assert.deepEqual([...bar.querySelectorAll('.du-share-part')].map(part => parseFloat(part.style.width).toFixed(2)), ['10.87', '89.13']);
  assert.match(october.querySelector('[role="img"]').getAttribute('aria-label'), /Storage \$10\.25 \(partial\) \(resource changed\)/);
  const section = h.nodes.get('#content').querySelector('[aria-labelledby="resources-bunny-costs"]');
  assert.match(textOf(section), /“Resource changed” marks the last month with estimates for a previously configured resource/);
});

test('Bot Resources renders scoped CDN usage and includes its estimates in current and historical totals', async () => {
  const provider = {
    status: 'configured', month: '2026-11',
    magic_containers: { status: 'available', configured_resources: 1, month_to_date_usd: 2, projected_usd: 4 },
    cdn: { status: 'unavailable', configured_resources: 0 },
    history: [{ month: '2026-10', magic_containers: { usd: 1.25 } }],
  };
  const h = ownerHarness(async () => response(resourceSnapshot({ provider })));
  h.app.navigate('resources');
  await settle();
  const root = h.nodes.get('#content');
  const cost = () => root.querySelector('[aria-labelledby="resources-bunny-costs"]');
  const panel = () => root.querySelector('[aria-labelledby="resources-bunny-cdn"]');
  const reload = () => fire(h.nodes.get('#refresh-resources'), 'click');
  assert.equal(panel(), null);
  assert.doesNotMatch(textOf(cost()), /\bCDN\b/);

  provider.cdn.configured_resources = 1;
  await reload();
  assert.match(textOf(panel()), /Not available/);
  assert.doesNotMatch(textOf(panel()), /last successful|Top countries|CDN bandwidth/);

  const stats = JSON.parse(fs.readFileSync(new URL(
    '../crates/api/src/web/bunny_costs/fixtures/cdn_statistics.json', import.meta.url,
  ), 'utf8'));
  const day = '2026-11-17';
  const updated = RESOURCE_NOW_MS / 1000;
  provider.cdn = { status: 'available', configured_resources: 1,
    month_to_date_usd: 0.125, projected_usd: 0.25, last_updated_secs: updated };
  provider.cdn_usage = {
    bandwidth_bytes: 12_500_000_000, requests: 3200, cache_hit_rate: 72.5,
    origin_bytes: 3_400_000_000, origin_response_ms: 38, errors: [5, 7, 0],
    top_countries: [['SE', 3_500_000_000], ['US', 3_000_000_000]],
    bandwidth: { [day]: 8_000_000_000 }, requests_served: { [day]: 2200 },
    cache_hit: { [day]: 75 }, origin_traffic: { [day]: 3_400_000_000 },
    origin_response: { [day]: 38 }, error_charts: [{ [day]: 3 }, { [day]: 7 }, {}],
    UserBalanceHistoryChart: stats.UserBalanceHistoryChart,
  };
  provider.history[0].cdn = { usd: 0.5 };
  await reload();
  const assertUsage = () => {
    const text = textOf(panel());
    assert.match(text, /CDN bandwidth12.5 GB/);
    assert.match(text, /CDN requests3,200/);
    assert.match(text, /Cache hit rate72.5%/);
    assert.match(text, /Origin traffic3.4 GB/);
    assert.match(text, /Origin response time38.0 ms/);
    assert.match(text, /3xx responses5/);
    assert.match(text, /4xx responses7/);
    assert.match(text, /5xx responses0/);
    assert.match(text, /Sweden3.5 GBUnited States3.0 GB/);
    assert.ok(panel().querySelector('[role="img"][aria-label^="CDN bandwidth,"]'));
    assert.ok(panel().querySelector('[role="img"][aria-label^="4xx responses,"]'));
    assert.equal([...panel().querySelectorAll('time')][0]?.dateTime, new Date(updated * 1000).toISOString());
    assert.doesNotMatch(root.innerHTML, /UserBalanceHistoryChart|87654\.321/);
  };
  assertUsage();
  assert.match(textOf(cost().querySelector('tfoot')), /Total of available estimates\$4.25\$2.13/);
  assert.match(textOf(cost()), /CDN\$0.25\$0.13/);
  assert.match(textOf(cost()), /When Standard Network pricing is configured, CDN estimates use the lowest rate/);
  const history = cost().querySelector('[aria-labelledby="resources-bunny-history"]');
  assert.match(textOf(history.querySelector('tbody')), /2026-10\$1.75.*\$0.50/);
  assert.match(history.querySelector('[role="img"]').getAttribute('aria-label'), /CDN \$0.50/);

  provider.cdn.status = 'unavailable';
  await reload();
  assertUsage();
  assert.match(textOf(panel()), /Not available · last successful figures shown/);
  assert.match(textOf(cost()), /CDN\$0.25\$0.13.*last successful figures shown/);

  provider.cdn = { status: 'available', configured_resources: 1,
    month_to_date_usd: null, projected_usd: null, last_updated_secs: updated };
  delete provider.history[0].cdn;
  await reload();
  assertUsage();
  assert.doesNotMatch(textOf(panel()), /Not available · last successful/);
  assert.match(textOf(cost().querySelector('tfoot')), /Total of available estimates\$4.00\$2.00/);
  assert.match(textOf(cost()), /CDNNot availableNot available/);
  const unpricedHistory = cost().querySelector('[aria-labelledby="resources-bunny-history"]');
  assert.equal(unpricedHistory.querySelector('thead th:nth-child(2)').textContent, 'Subtotal of known estimates');
  assert.match(textOf(unpricedHistory.querySelector('tbody')), /2026-10\$1.25.*Not available/);
});

test('Bot Resources rounds combined memory up from bytes, including zero and block boundaries', async () => {
  const mib = 2 ** 20;
  for (const [botBytes, apiBytes, blocks, capacity, headroom] of [
    [0, 0, 1, '64', '64'],
    [40 * mib, 24 * mib, 1, '64', '0'],
    [40 * mib, 24 * mib + 1, 2, '128', '63.99'],
    [50 * mib, 60 * mib, 2, '128', '18'],
    [1024 ** 4, 1, 16385, '1,048,640', '63.99'],
  ]) {
    const snapshot = resourceSnapshot({
      bot: { current: resourceCurrent({ memory: { program_bytes: botBytes } }) },
      api: { current: resourceCurrent({ memory: { program_bytes: apiBytes } }) },
    });
    const h = ownerHarness(async () => response(snapshot));
    h.app.navigate('resources');
    await settle();
    const panel = h.nodes.get('#content').querySelector('[aria-labelledby="resources-memory-billing"]');
    assert.ok(panel);
    assert.ok(textOf(panel).includes(`${blocks.toLocaleString('en-US')} block${blocks === 1 ? '' : 's'} (${capacity} MiB)`));
    assert.ok(textOf(panel).includes(`${headroom} MiB headroom to the next block in this estimate`));
    if (botBytes === 50 * mib) {
      assert.equal(panel.querySelector('h3').textContent, 'Local memory block estimate');
      assert.match(textOf(panel), /These estimates exclude Bunny’s billed system overhead/);
      assert.match(textOf(panel), /whether hourly billing uses average or peak memory/);
      assert.match(textOf(panel), /whether blocks round per container or per pod/);
      assert.match(textOf(panel), /Combined cgroup memory110 MiB/);
      assert.match(textOf(panel), /Bot cgroup memory50 MiB/);
      assert.match(textOf(panel), /API cgroup memory60 MiB/);
      const [bot, api] = resourceCards(h);
      assert.equal(resourceMetricValue(bot, 'Memory'), '50 MiB');
      assert.equal(resourceMetricValue(api, 'Memory'), '60 MiB');
    }
  }
});

test('Bot Resources rounds the paired-period memory peak and shows its coverage', async () => {
  const mib = 2 ** 20;
  const responseTime = RESOURCE_NOW_MS + 150_000;
  for (const [range, span, windowHours, peak, expected, coverage, hasGap = false] of [
    ['24h', 60, 24, { peak_bytes: 128 * mib, periods: 1432, total_periods: 1432 }, '128 MiB · 2 blocks (128 MiB)', '1,432 of 1,432 minutes'],
    ['24h', 60, 24, { peak_bytes: 128 * mib + 1, periods: 1431, total_periods: 1432 }, '128 MiB · 3 blocks (192 MiB)', '1,431 of 1,432 minutes', true],
    ['7d', 3600, 168, { peak_bytes: 0, periods: 168, total_periods: 168 }, '0 MiB · 1 block (64 MiB)', '168 of 168 hours'],
    ['24h', 60, 24, { peak_bytes: 128 * mib, periods: 1432 }, '128 MiB · 2 blocks (128 MiB)', 'Unavailable'],
    ['24h', 60, 24, undefined, 'Unavailable', 'Unavailable'],
  ]) {
    const bucket = span === 3600 ? 3600 : 600;
    const to = Math.floor(responseTime / 1000 / bucket) * bucket + bucket;
    const snapshot = resourceSnapshot({
      range,
      generated_at_ms: responseTime,
      combined_memory_peak: peak,
      span_secs: span,
      from_secs: to - windowHours * 3600,
      to_secs: to,
      bucket_secs: bucket,
      bot: { current: resourceCurrent({ memory: { program_bytes: 50 * mib } }) },
      api: { current: resourceCurrent({ memory: { program_bytes: 60 * mib } }) },
    });
    const h = ownerHarness(async () => response(snapshot));
    h.app.navigate('resources');
    await settle();
    if (range === '7d') {
      await fire(h.nodes.get('[aria-label="Last 7 days"]'), 'click');
      await settle();
    }
    const panel = h.nodes.get('#content').querySelector('[aria-labelledby="resources-memory-billing"]');
    assert.equal(resourceFact(panel, 'Paired-period peak estimate'), expected);
    assert.equal(resourceFact(panel, 'Paired memory coverage'), coverage);
    assert.equal(textOf(panel).includes('can hide higher peaks'), hasGap);
  }
});

test('Bot Resources keeps complete paired coverage visible when history goes stale', async () => {
  let snapshot = resourceSnapshot({
    generated_at_ms: RESOURCE_NOW_MS + 150_000,
    combined_memory_peak: { peak_bytes: 128 * 2 ** 20, periods: 1432, total_periods: 1432 },
  });
  const h = ownerHarness(async () => response(snapshot));
  h.app.navigate('resources');
  await settle();
  assert.equal(h.nodes.get('#resources-status'), null);

  snapshot = { ...snapshot, generated_at_ms: RESOURCE_NOW_MS + 180_000, history_status: 'stale' };
  await fire(h.nodes.get('#refresh-resources'), 'click');
  const panel = h.nodes.get('#content').querySelector('[aria-labelledby="resources-memory-billing"]');
  assert.equal(resourceFact(panel, 'Paired memory coverage'), '1,432 of 1,432 minutes');
  assert.doesNotMatch(textOf(panel), /can hide higher peaks/);
  assert.match(h.nodes.get('#resources-status').textContent, /History could not be refreshed; trends are from the last successful read \(stale\)/);
});

test('Bot Resources displays sparse or empty paired coverage with an unpaired spike', async () => {
  const mib = 2 ** 20;
  const [pairedBucket, spikeBucket] = resourcePoints([100, 200]);
  for (const periods of [1, 0]) {
    const snapshot = resourceSnapshot({
      generated_at_ms: RESOURCE_NOW_MS + 150_000,
      combined_memory_peak: { peak_bytes: periods ? 110 * mib : null, periods, total_periods: 1432 },
      bot: {
        current: resourceCurrent({ memory: { program_bytes: 40 * mib } }),
        history: resourceHistory({
          points: [{ ...pairedBucket, minutes: 1, memory_max_bytes: 50 * mib }, { ...spikeBucket, minutes: 1, memory_max_bytes: 160 * mib }],
          memory_peak_bytes: 160 * mib,
        }),
      },
      api: {
        current: resourceCurrent({ memory: { program_bytes: 20 * mib } }),
        history: resourceHistory({
          points: periods ? [{ ...pairedBucket, minutes: 1, memory_max_bytes: 60 * mib }] : [{ t: pairedBucket.t, minutes: 0 }],
          memory_peak_bytes: periods ? 60 * mib : null,
        }),
      },
    });
    const h = ownerHarness(async () => response(snapshot));
    h.app.navigate('resources');
    await settle();
    const panel = h.nodes.get('#content').querySelector('[aria-labelledby="resources-memory-billing"]');
    const [bot] = resourceCards(h);
    assert.match(textOf(bot), /peak 160 MiB in last 24 hours/);
    assert.equal(resourceFact(panel, 'Paired-period peak estimate'), periods ? '110 MiB · 2 blocks (128 MiB)' : 'No paired memory readings');
    assert.equal(resourceFact(panel, 'Paired memory coverage'), `${periods} of 1,432 minutes`);
    assert.equal(resourceFact(panel, 'Peak combined memory in 24h'), undefined);
    assert.match(resourceFact(panel, 'Estimated blocks'), /^1 block \(64 MiB\)/);
    if (periods) {
      assert.match(textOf(panel), /covers only minutes with readings for both cgroups/);
      assert.match(textOf(panel), /sum of their separate maxima is an upper bound on sampled combined memory in each minute because the cgroups can peak at different times/);
      assert.match(textOf(panel), /Periods without both readings can hide higher peaks/);
    }
  }
});

test('Bot Resources estimates memory and CPU run rates from fresh samples at configured prices', async () => {
  const snapshot = resourceSnapshot({
    memory_billing: { block_mib: 64, rates: { memory_usd_per_block_hour: 0.0003125, cpu_usd_per_core_hour: 0.02 } },
    bot: { current: resourceCurrent({ memory: { program_bytes: 50 * 2 ** 20 }, cpu_tenths: 125 }) },
    api: { current: resourceCurrent({ memory: { program_bytes: 60 * 2 ** 20 }, cpu_tenths: 375 }) },
  });
  const check = async (memory, cpu) => {
    const h = ownerHarness(async () => response(snapshot));
    h.app.navigate('resources');
    await settle();
    const panel = h.nodes.get('#content').querySelector('[aria-labelledby="resources-memory-billing"]');
    assert.match(textOf(panel), /Hosting cost estimate \(USD\)/);
    assert.match(textOf(panel), /Excludes host system overhead and egress/);
    const rows = [...panel.querySelectorAll('tbody tr')].map(row => [...row.querySelectorAll('td')].map(cell => cell.textContent));
    assert.deepEqual(rows, [memory, cpu]);
    return textOf(panel);
  };
  const roundingNote = /rounds fresh cgroup readings up in 64 MiB blocks/;
  const fresh = await check(['$0.000625', '$0.45'], ['$0.01', '$7.20']);
  assert.match(fresh, roundingNote);
  snapshot.memory_billing.rates = { memory_usd_per_block_hour: 0.001, cpu_usd_per_core_hour: 0 };
  snapshot.processes.bot.current.memory.program_bytes = 0;
  snapshot.processes.api.current.memory.program_bytes = 0;
  await check(['$0.001', '$0.72'], ['$0', '$0.00']);
  snapshot.processes.bot.current.stale = true;
  const stale = await check(['Unavailable', 'Unavailable'], ['Unavailable', 'Unavailable']);
  assert.match(stale, /Combined cgroup memoryUnavailable/);
  assert.match(stale, /Estimated blocksUnavailable/);
  assert.match(stale, /Both cgroups need fresh, usable memory readings/);
  assert.doesNotMatch(stale, roundingNote);
  snapshot.processes.bot.current.stale = false;
  snapshot.processes.bot.current.cpu_tenths = null;
  await check(['$0.001', '$0.72'], ['Unavailable', 'Unavailable']);
});

test('Bot Resources shows one reading and suppresses combined estimates for unproven cgroup separation', async () => {
  const mib = 2 ** 20;
  const rates = { memory_usd_per_block_hour: 0.0003125, cpu_usd_per_core_hour: 0.02 };
  for (const [relation, expectedLabel, reason] of [
    ['shared', 'Shared cgroup memory', /share a cgroup/],
    ['overlapping', 'API cgroup memory', /cgroups overlap/],
    ['unverified', 'API cgroup memory', /no common visible ancestor/],
    ['unknown', 'API cgroup memory', /could not be verified as separate/],
    [undefined, 'API cgroup memory', /could not be verified as separate/],
  ]) {
    const snapshot = resourceSnapshot({
      cgroup_relation: relation && { memory: relation, cpu: relation },
      memory_billing: { block_mib: 64, rates },
      bot: { current: resourceCurrent({ memory: { program_bytes: 50 * mib }, age_ms: 4000 }) },
      api: { current: resourceCurrent({ memory: { program_bytes: 60 * mib } }) },
    });
    const h = ownerHarness(async () => response(snapshot));
    h.app.navigate('resources');
    await settle();
    const panel = h.nodes.get('#content').querySelector('[aria-labelledby="resources-memory-billing"]');
    assert.deepEqual([...panel.querySelectorAll('dt')].map(textOf), [expectedLabel]);
    assert.deepEqual([...panel.querySelectorAll('dd')].map(textOf), ['60 MiB']);
    assert.match(textOf(panel), reason);
    assert.equal(textOf(panel).includes('web.hosting_estimate.assume_disjoint_cgroups'), relation === 'unverified');
    assert.match(textOf(panel), /Combined CPU cost is unavailable/);
    assert.doesNotMatch(textOf(panel), /headroom|\$[\d.]/);
    assert.equal(panel.querySelector('table'), null);
  }
});

test('Bot Resources shows estimated blocks and costs with an operator separation declaration', async () => {
  const mib = 2 ** 20;
  const rates = { memory_usd_per_block_hour: 0.0003125, cpu_usd_per_core_hour: 0.02 };
  const snapshot = resourceSnapshot({
    cgroup_relation: { memory: 'operator_declared_disjoint', cpu: 'operator_declared_disjoint' },
    memory_billing: { block_mib: 64, rates },
    bot: { current: resourceCurrent({ memory: { program_bytes: 50 * mib }, cpu_tenths: 125 }) },
    api: { current: resourceCurrent({ memory: { program_bytes: 60 * mib }, cpu_tenths: 375 }) },
  });
  const h = ownerHarness(async () => response(snapshot));
  h.app.navigate('resources');
  await settle();
  const panel = h.nodes.get('#content').querySelector('[aria-labelledby="resources-memory-billing"]');
  assert.match(textOf(panel), /Combined cgroup memory110 MiB/);
  assert.match(textOf(panel), /2 blocks \(128 MiB\).*18 MiB headroom/);
  assert.match(textOf(panel), /operator’s cgroup separation declaration for memory and CPU/);
  assert.deepEqual([...panel.querySelectorAll('tbody td')].map(textOf), ['$0.000625', '$0.45', '$0.01', '$7.20']);
});

test('Bot Resources measures disjoint CPU and memory cgroups independently', async () => {
  const rates = { memory_usd_per_block_hour: 0.0003125, cpu_usd_per_core_hour: 0.02 };
  for (const [cgroup_relation, label] of [
    [{ memory: 'shared', cpu: 'disjoint' }, 'CPU time'],
    [{ memory: 'overlapping', cpu: 'operator_declared_disjoint' }, 'CPU time'],
    [{ memory: 'disjoint', cpu: 'unknown' }, 'Memory blocks'],
  ]) {
    const snapshot = resourceSnapshot({ cgroup_relation, memory_billing: { block_mib: 64, rates } });
    const h = ownerHarness(async () => response(snapshot));
    h.app.navigate('resources');
    await settle();
    const panel = h.nodes.get('#content').querySelector('[aria-labelledby="resources-memory-billing"]');
    assert.deepEqual([...panel.querySelectorAll('tbody th')].map(textOf), [label]);
    assert.equal(Boolean(panel.querySelector('dt')?.textContent === 'Combined cgroup memory'), label === 'Memory blocks');
  }
});

test('Bot Resources marks an old status stale and re-reads on range change and Refresh', async () => {
  const calls = [];
  const current = resourceCurrent({ interval_ms: 60000, stale_after_ms: 125000, age_ms: 300000 });
  const h = ownerHarness(async (url) => {
    calls.push(url);
    const range = url.endsWith('7d') ? { range: '7d', from_secs: RESOURCE_TO - 7 * 86400 } : {};
    const sample = calls.length < 3 ? current : { ...current, info: { ...current.info, cpu_limit: { Millicores: 1000 } } };
    const history = calls.length < 4 ? resourceHistory() : resourceHistory({ points: resourcePoints([100, 200, null, 0]) });
    return response(resourceSnapshot({ ...range, bot: { current: sample, history } }));
  });
  h.app.navigate('resources');
  await settle();
  const [bot, api] = resourceCards(h);
  assert.equal(bot.querySelector('.du-health').textContent, 'Stale');
  assert.match(bot.querySelector('.du-stale').textContent, /^Stale: older than 2 min/);
  assert.equal(bot.getAttribute('data-freshness'), 'stale');
  assert.equal(api.querySelector('.du-health').textContent, 'Ready');
  const cpuPlot = () => resourceCards(h)[0].querySelector('.br-metric svg');
  const originalLabel = cpuPlot().getAttribute('aria-label');
  assert.match(originalLabel, /Average latest 60\.0%/);
  await fire(h.nodes.get('#content').querySelector('[aria-label="Last 7 days"]'), 'click');
  assert.notEqual(cpuPlot().getAttribute('aria-label'), originalLabel, 'the range updates the plotted times');
  await fire(h.nodes.get('#refresh-resources'), 'click');
  assert.match(cpuPlot().getAttribute('aria-label'), /Average latest 30\.0%/, 'the new quota updates the CPU scale');
  await fire(h.nodes.get('#refresh-resources'), 'click');
  assert.match(cpuPlot().getAttribute('aria-label'), /Average latest 0%/, 'a measured zero is present');
  assert.equal(cpuPlot().querySelector('polyline.br-tone-avg').getAttribute('points').split(' ').length, 2, 'the unsampled bucket breaks the line');
  assert.ok(cpuPlot().querySelector('circle.br-tone-avg'), 'the zero after the gap is drawn');
  assert.deepEqual(calls, ['/api/owner/resources?range=24h', ...Array(3).fill('/api/owner/resources?range=7d')]);
});

async function runHarnessInterval(h, delay = 5000) {
  const pending = [...h.timers].find(([, timer]) => timer.repeating && timer.delay === delay);
  assert(pending, `expected a ${delay}ms interval`);
  h.advanceTime(delay);
  await pending[1].fn();
  await settle();
}

test('Bot Resources updates freshness and billing without rerendering history on idle ticks', async () => {
  const snapshot = resourceSnapshot({
    bot: { current: resourceCurrent({ age_ms: 2000, stale_after_ms: 15000, interval_ms: 5000 }) },
    api: { current: resourceCurrent({ age_ms: 2000, stale_after_ms: 15000, interval_ms: 5000 }) },
    generated_at_ms: RESOURCE_NOW_MS,
    memory_billing: { block_mib: 64, rates: { memory_usd_per_block_hour: 0.001, cpu_usd_per_core_hour: 0.02 } },
  });
  let reads = 0;
  const h = ownerHarness(async () => { ++reads; return response(snapshot); });
  const renders = h.measureResourceChartRenders();
  const resize = new Map();
  h.window.HTMLCanvasElement.prototype.getContext = () => null;
  h.window.ResizeObserver = class {
    constructor(measure) { this.measure = measure; }
    observe(element) { if (element.localName === 'svg') resize.set(element, this.measure); }
    disconnect() {}
  };
  h.app.navigate('resources');
  await settle();
  const [bot, api] = resourceCards(h);
  const billing = h.nodes.get('#content').querySelector('[aria-labelledby="resources-memory-billing"]');
  const costs = () => [...billing.querySelectorAll('tbody td')].map(textOf);
  const plot = bot.querySelector('.br-metric svg');
  const linePoints = () => plot.querySelector('polyline.br-tone-avg').getAttribute('points');
  assert.equal(bot.getAttribute('data-freshness'), 'fresh');
  assert.match(bot.querySelector('.du-chip').textContent, /Sampled 2 s ago/);
  assert.deepEqual(costs(), ['$0.008', '$5.76', '$0.005', '$3.60']);
  const mountedRenders = renders();
  assert.equal(mountedRenders, 8);
  await runHarnessInterval(h);
  assert.match(bot.querySelector('.du-chip').textContent, /Sampled 7 s ago/);
  assert.equal(renders() - mountedRenders, 0, 'idle freshness tick renders zero history charts');

  const previousPoints = linePoints();
  Object.defineProperty(plot, 'clientWidth', { value: 320 });
  plot.style.fontSize = '16px';
  resize.get(plot)();
  await settle();
  assert.equal(renders() - mountedRenders, 1, 'the resized chart redraws');
  assert.notEqual(linePoints(), previousPoints);

  h.advanceTime(10_000);
  await runHarnessInterval(h);
  assert.equal(bot.getAttribute('data-freshness'), 'stale');
  assert.equal(api.getAttribute('data-freshness'), 'stale');
  assert.deepEqual(costs(), Array(4).fill('Unavailable'));
  assert.equal(renders() - mountedRenders, 1, 'the stale transition leaves history untouched');
  assert.equal(reads, 1, 'clock and layout changes make no requests');
});

// #1060: moderators handle deletion requests; an ID alone is never enough.
test('a moderation-only server opens Deletions and walks a request through verify, preview and confirm', async () => {
  const subject = '4242424242424242';
  let request = null;
  const calls = [];
  const h = harness(async (url, options) => {
    const method = options.method || 'GET';
    calls.push([method, url, options.headers['x-jmodguard-enrollment'] || null, options.body ? JSON.parse(options.body) : null]);
    if (url.endsWith('/deletions') && method === 'POST') {
      return response({ enrollment_id: 'membership', requests: request ? [request] : [], retention: { unconfirmed_days: 30, completed_days: 90 } });
    }
    const match = url.match(/\/deletions\/([0-9a-f]{32})(\/[a-z]+)?$/);
    if (match && method === 'PUT') {
      request = { request_id: match[1], state: 'verifying', subject_id: subject, created_at_ms: 1, result: {} };
      return response({ request });
    }
    if (match?.[2] === '/verify') { request = { ...request, state: 'verified', verification: 'discord_dm' }; return response({ request }); }
    if (match?.[2] === '/preview') return response({ guild: { cases_about: 2, cases_mentioning: 1, message_snapshots: 3 }, core: { warnings: 1, active_bans: 1 } });
    if (match?.[2] === '/confirm') { request = { ...request, state: 'queued' }; return response({ request }); }
    return new Promise(() => {});
  });
  Object.assign(h.app.state.guilds[0], { access: 'none', manage: false, can_ban_members: false, can_delete_cases: false, can_handle_deletions: true });
  h.app.state.config = null;
  h.app.navigate('cases');
  assert.equal(h.app.state.tab, 'deletions', 'a server opened only for deletions lands on Deletions');
  assert.deepEqual([...h.document.querySelectorAll('#hub-nav [data-tab], #tabs [data-tab]')].map((n) => n.dataset.tab), ['deletions']);
  await settle();
  assert.ok(!calls.some(([, url]) => url.endsWith('/config')), 'Deletions needs no dashboard configuration read');

  const input = [...h.document.querySelectorAll('#content input')].find((n) => n.placeholder === '123456789012345678');
  input.value = subject;
  await fire(input, 'input');
  await fire([...h.document.querySelectorAll('#content button')].find((n) => n.textContent === 'Record request'), 'click');
  await settle();
  const put = calls.find(([method]) => method === 'PUT');
  assert.ok(put, 'the request is recorded');
  assert.equal(put[2], 'membership', 'writes present the token the list returned');
  assert.deepEqual(put[3], { subject_id: subject });
  const buttons = () => [...h.document.querySelectorAll('#content button')].map((n) => n.textContent);
  assert.ok(!buttons().includes('Confirm erasure'), 'nothing can be erased before verification');

  await fire([...h.document.querySelectorAll('#content button')].find((n) => n.textContent === 'Mark verified'), 'click');
  await settle();
  assert.deepEqual(calls.find(([, url]) => url.endsWith('/verify'))[3], { method: 'discord_dm' });
  const confirmButton = () => [...h.document.querySelectorAll('#content button')].find((n) => n.textContent === 'Confirm erasure');
  assert.ok(confirmButton().disabled, 'confirmation waits for the preview');
  await fire([...h.document.querySelectorAll('#content button')].find((n) => n.textContent === 'Preview what will be removed'), 'click');
  await settle();
  assert.match(h.nodes.get('#content').textContent, /Cases filed against them: 2/);
  assert.match(h.nodes.get('#content').textContent, /active ban keeps only the Discord ID/);
  await fire(confirmButton(), 'click');
  await settle();
  assert.ok(calls.some(([method, url]) => method === 'POST' && url.endsWith('/confirm')));
  assert.match(h.nodes.get('#content').textContent, /In progress/);
});

test('the private deletion result names counts but never the requester', () => {
  const { app } = harness();
  const text = app.deletionResultText({
    request_id: 'abcdef0123456789abcdef0123456789', state: 'complete', subject_id: null, completed_at_ms: Date.UTC(2026, 10, 30),
    result: { directory_entries: 1, message_snapshots: 4, cases_redacted: 2, retained_active_bans: 1 },
  }, 'First');
  assert.match(text, /reference ABCDEF01/);
  assert.match(text, /1 member-directory entries, 4 saved message snapshots, 2 moderation cases edited/);
  assert.match(text, /active ban keeps only your Discord ID/);
  assert.match(text, /were not changed/);
  assert.doesNotMatch(text, /\d{15,}/, 'no Discord ID in the result');
});

test('View as keeps Deletions read-only', async () => {
  const h = harness(async (url) => url.endsWith('/deletions')
    ? response({ enrollment_id: 'membership', requests: [{ request_id: 'a'.repeat(32), state: 'verifying', subject_id: '42', created_at_ms: 1, result: {} }] })
    : new Promise(() => {}));
  h.location.hash = '#preview=fixture-preview';
  h.app.capturePreviewToken();
  h.app.state.me.preview = { profile: 'administrator', guild_id: h.app.state.guilds[0].id };
  h.app.state.guilds[0].can_handle_deletions = true;
  const panel = h.app.TabDeletions();
  await settle();
  assert.equal(panel.querySelector('input'), null, 'no request form');
  assert.match(panel.textContent, /Read-only preview/);
  assert.ok(![...panel.querySelectorAll('button')].some((n) => /Mark verified|Cancel request|Record request/.test(n.textContent)));
});

test('fleet deletions never report completion or success for servers that did not take part', async () => {
  const id = 'c'.repeat(32);
  const complete = { request_id: id, state: 'complete', subject_id: null, completed_at_ms: 1, created_at_ms: 1, result: { message_snapshots: 2 } };
  const h = ownerHarness(async (url, options) => {
    const method = options.method || 'GET';
    if (url.endsWith('/api/owner/deletions') && method === 'POST') {
      return response({ requests: [{ request_id: id, guilds: [{ guild_id: '10', request: complete }] }], hosted_guilds: [{ guild_id: '10', joined_at_ms: 0 }, { guild_id: '20', joined_at_ms: 0 }, { guild_id: '30', joined_at_ms: 5 }], unavailable_guilds: [] });
    }
    if (method === 'PUT') return response({ request_id: 'x', guilds: [{ guild_id: '10', ok: {} }, { guild_id: '20', error: 'guild store is unavailable' }] });
    return new Promise(() => {});
  });
  h.app.navigate('owner-deletions');
  await settle();
  const content = () => h.nodes.get('#content').textContent;
  assert.match(content(), /Not recorded in 1 server: 20/, 'a server that joined after the request is not missing');
  assert.match(content(), /Waiting for every server to finish/);
  assert.doesNotMatch(content(), /Result for the requester/, 'no completion message while a server never ran');

  const input = [...h.document.querySelectorAll('#content input')].find((n) => n.placeholder === '123456789012345678');
  input.value = '4242424242';
  await fire(input, 'input');
  await fire([...h.document.querySelectorAll('#content button')].find((n) => n.textContent === 'Record request'), 'click');
  await settle();
  assert.match(h.toast().textContent, /1 server\(s\) did not accept this step/);
  assert.doesNotMatch(h.toast().textContent, /Request recorded/);
});

test('a partly finished fleet request confirms only previewed servers and keeps each stop reason', async () => {
  const id = 'd'.repeat(32);
  const row = (state, extra = {}) => ({ request_id: id, state, subject_id: state === 'complete' ? null : '4242', created_at_ms: 10, result: {}, ...extra });
  let late = false;
  const confirms = [];
  const h = ownerHarness(async (url, options) => {
    const method = options.method || 'GET';
    if (url.endsWith('/api/owner/deletions') && method === 'POST') {
      return response({
        requests: [{ request_id: id, guilds: [
          { guild_id: '10', request: row(late ? 'verified' : 'complete') },
          { guild_id: '20', request: row('verified') },
          { guild_id: '30', request: row('attention', { attention: 'evidence_cleanup_pending' }) },
          { guild_id: '40', request: row('attention', { attention: 'moderation_in_progress' }) },
        ] }],
        hosted_guilds: ['10', '20', '30', '40'].map((guild_id) => ({ guild_id, joined_at_ms: 0 })),
        unavailable_guilds: [],
      });
    }
    if (url.endsWith('/preview')) {
      const coded = { error: 'deletion request is not in a state that allows this step', code: 'deletion_state' };
      return response({ guilds: [
        { guild_id: '10', ...coded },
        { guild_id: '20', ok: { subject_id: '4242', guild: { cases_about: 1 }, core: {} } },
        { guild_id: '30', ...coded },
        { guild_id: '40', ...coded },
        { guild_id: '50', error: 'this server is not assigned a guild store', code: 'guild_store_unplaced' },
      ] });
    }
    if (url.endsWith('/confirm')) {
      confirms.push(JSON.parse(options.body));
      return response({ guilds: [{ guild_id: '20', ok: row('queued') }] });
    }
    return new Promise(() => {});
  });
  const content = () => h.nodes.get('#content').textContent;
  const button = (label) => [...h.document.querySelectorAll('#content button')].find((n) => n.textContent === label);
  h.app.navigate('owner-deletions');
  await settle();
  assert.match(content(), /Private evidence files could not be deleted yet/, 'each stop reason survives');
  assert.match(content(), /A ban for this account is still being recorded/, 'a second reason is not hidden');
  await fire(button('Preview what will be removed'), 'click');
  await settle();
  assert.match(content(), /Cases filed against them: 1/);
  assert.equal(button('Confirm erasure').disabled, false, 'finished servers do not block the waiting one');

  // A server that becomes ready after the preview needs a fresh preview.
  late = true;
  await fire(button('Refresh'), 'click');
  await settle();
  assert.equal(button('Confirm erasure').disabled, true, 'the old preview does not cover the new server');
  assert.match(content(), /Preview again before confirming/);

  late = false;
  await fire(button('Refresh'), 'click');
  await settle();
  await fire(button('Confirm erasure'), 'click');
  await settle();
  assert.deepEqual(confirms, [{ guilds: ['20'], subject_id: '4242' }], 'confirmation names only the previewed servers and account');
});

test('a zero-removal result with a retained ban does not claim nothing was stored', () => {
  const { app } = harness();
  const text = app.deletionResultText({
    request_id: 'abcdef0123456789abcdef0123456789', state: 'complete', subject_id: null, completed_at_ms: Date.UTC(2026, 10, 30),
    result: { retained_active_bans: 1 },
  }, 'First');
  assert.doesNotMatch(text, /We found no stored data about your account\./);
  assert.match(text, /Apart from the active ban described below/);
  assert.match(text, /active ban keeps only your Discord ID/);
});

test('an owner request recovers a partial create under the same ID and reports the last completion', async () => {
  const id = 'e'.repeat(32);
  const puts = [];
  let firstPut = true;
  const day = (d) => Date.UTC(2026, 0, d);
  let rows = [];
  let recoveryOpen = false;
  const h = ownerHarness(async (url, options) => {
    const method = options.method || 'GET';
    if (url.endsWith('/api/owner/deletions') && method === 'POST') {
      return response({
        requests: rows.length ? [{ request_id: id, guilds: rows, recovery_open: recoveryOpen }] : [],
        hosted_guilds: [{ guild_id: '10', joined_at_ms: 0 }, { guild_id: '20', joined_at_ms: 0 }, { guild_id: '30', joined_at_ms: day(20) }],
        unavailable_guilds: ['30'],
        retention: { unconfirmed_days: 30, completed_days: 90 },
      });
    }
    const match = url.match(/\/api\/owner\/deletions\/([0-9a-f]{32})$/);
    if (match && method === 'PUT') {
      puts.push([match[1], JSON.parse(options.body)]);
      if (firstPut) {
        firstPut = false;
        return response({ guilds: [{ guild_id: '10', ok: {} }, { guild_id: '20', error: 'guild store is unavailable' }] });
      }
      return response({ guilds: [{ guild_id: '10', ok: {} }, { guild_id: '20', ok: {} }] });
    }
    return new Promise(() => {});
  });
  h.app.navigate('owner-deletions');
  await settle();
  const content = () => h.nodes.get('#content').textContent;
  const button = (label) => [...h.document.querySelectorAll('#content button')].find((n) => n.textContent === label);
  const input = () => [...h.document.querySelectorAll('#content input')].find((n) => n.placeholder === '123456789012345678');
  input().value = '4242';
  await fire(input(), 'input');
  await fire(button('Record request'), 'click');
  await settle();
  assert.equal(input().value, '4242', 'a partial create keeps the entered account');
  await fire(button('Record request'), 'click');
  await settle();
  assert.equal(puts.length, 2);
  assert.equal(puts[1][0], puts[0][0], 'the retry reuses the original request ID');
  assert.equal(input().value, '', 'a finished create clears the form');

  // An unfinished request missing a server offers to record it under the same ID.
  rows = [{ guild_id: '10', request: { request_id: id, state: 'verifying', subject_id: '4242', created_at_ms: day(1), result: {} } }];
  recoveryOpen = true;
  await fire(button('Refresh'), 'click');
  await settle();
  assert.match(content(), /Not recorded in 1 server: 20\./);
  await fire(button('Record in the missing servers'), 'click');
  await settle();
  assert.deepEqual(puts[2], [id, { subject_id: '4242' }]);

  // Once the API reports the window closed it can take no more servers.
  rows = [{ guild_id: '10', request: { request_id: id, state: 'queued', subject_id: '4242', created_at_ms: day(1), result: {} } }];
  recoveryOpen = false;
  await fire(button('Refresh'), 'click');
  await settle();
  assert.match(content(), /Not recorded in 1 server: 20\. Record a new request to cover them\./);
  assert.equal(button('Record in the missing servers'), undefined);

  // Both servers finished on different days; server 30 joined later and is unreadable.
  rows = [
    { guild_id: '10', request: { request_id: id, state: 'complete', subject_id: null, created_at_ms: day(1), completed_at_ms: day(3), result: { warnings: 1 } } },
    { guild_id: '20', request: { request_id: id, state: 'complete', subject_id: null, created_at_ms: day(1), completed_at_ms: day(9), result: {} } },
  ];
  await fire(button('Refresh'), 'click');
  await settle();
  assert.doesNotMatch(content(), /their status is unknown/, 'a later-joined unreadable server does not block');
  assert.match(content(), /Result for the requester/);
  const last = new Date(day(9)).toLocaleDateString(undefined, { year: 'numeric', month: 'long', day: 'numeric' });
  assert.ok(content().includes(`completed on ${last}`), 'the receipt uses the last completion');
});

test('an owner create whose saved request ID has closed starts a new request', async () => {
  const puts = [];
  const h = ownerHarness(async (url, options) => {
    const method = options.method || 'GET';
    if (url.endsWith('/api/owner/deletions') && method === 'POST') {
      return response({ requests: [], hosted_guilds: [], unavailable_guilds: [] });
    }
    const match = url.match(/\/api\/owner\/deletions\/([0-9a-f]{32})$/);
    if (match && method === 'PUT') {
      puts.push(match[1]);
      if (puts.length === 1) return response({ guilds: [{ guild_id: '10', ok: {} }, { guild_id: '20', error: 'guild store is unavailable' }] });
      // The saved ID finished in server 10 before the retry, so it is closed.
      if (puts.length === 2) {
        return { ok: false, status: 409, headers: { get: () => null }, text: async () => JSON.stringify({ error: 'deletion request conflicts with an existing request', code: 'deletion_conflict' }) };
      }
      return response({ guilds: [{ guild_id: '10', ok: {} }, { guild_id: '20', ok: {} }] });
    }
    return new Promise(() => {});
  });
  h.app.navigate('owner-deletions');
  await settle();
  const content = () => h.nodes.get('#content').textContent;
  const button = (label) => [...h.document.querySelectorAll('#content button')].find((n) => n.textContent === label);
  const input = () => [...h.document.querySelectorAll('#content input')].find((n) => n.placeholder === '123456789012345678');
  input().value = '4242';
  await fire(input(), 'input');
  await fire(button('Record request'), 'click');
  await settle();
  assert.match(content(), /Record request finishes request [0-9A-F]{8} for account 4242/);
  assert.ok(button('Start a new request instead'), 'the owner can leave the saved request explicitly');
  await fire(button('Record request'), 'click');
  await settle();
  assert.equal(puts[1], puts[0], 'a recoverable create keeps its ID');
  assert.doesNotMatch(content(), /Record request finishes request/, 'a closed ID is dropped');
  assert.equal(input().value, '4242', 'the account stays entered');
  await fire(button('Record request'), 'click');
  await settle();
  assert.notEqual(puts[2], puts[0], 'the next attempt starts a new request');
  assert.equal(input().value, '');

  // Leaving a saved request explicitly also starts a new one.
  input().value = '5353';
  await fire(input(), 'input');
  puts.length = 0;
  await fire(button('Record request'), 'click');
  await settle();
  await fire(button('Start a new request instead'), 'click');
  await settle();
  assert.doesNotMatch(content(), /Record request finishes request/);
});

test('guild log channels omit stale system mappings and block access to the system console', async () => {
  const calls = [];
  const h = harness(async (url) => {
    calls.push(url);
    return response({});
  });
  h.app.state.config = { enrollment_id: 'membership', log_channels: [
    { event: 'system', effective: '111' },
    { event: 'member_join', effective: '222' },
  ] };
  h.app.navigate('logchannels');
  const content = h.nodes.get('#content');
  assert.match(content.textContent, /Member join/i);
  assert.doesNotMatch(content.textContent, /System/i);
  assert.equal(h.document.querySelector('#tabs [data-tab="system-log-channels"]'), null);
  h.app.navigate('system-log-channels');
  assert.equal(h.app.state.tab, 'dashboard');
  assert.ok(!calls.includes('/api/system-log-channels'));
});

test('system admins explicitly approve migrated channel IDs in their own workspace', async () => {
  const guildId = '9007199254740999';
  const channelId = '9007199254740997';
  const enrollment = { id: 'current' };
  let approval = false;
  let saves = 0;
  const h = harness(async (url, options) => {
    if (url === '/api/me') return response({
      user: { id: '42' }, guilds: [], is_bot_owner: false, is_system_admin: true,
    });
    if (url === '/api/server-enrollments/pending') return response({ requests: [] });
    if (url === '/api/system-log-channels') {
      assert.equal(options.method, 'POST');
      return response({ destinations: [
        { guild_id: guildId, guild_name: 'Fixture server', channel_id: channelId, approved: approval, enrollment },
      ] });
    }
    assert.equal(url, `/api/system-log-channels/${guildId}`);
    assert.equal(options.method, 'PUT');
    assert.deepEqual(JSON.parse(options.body), { enrollment_id: enrollment.id, channel_id: channelId });
    saves += 1;
    approval = true;
    return response({ changed: true });
  });
  await h.app.init();
  await fire(h.document.querySelector('#tabs [data-tab="system-log-channels"]'), 'click');
  const content = h.nodes.get('#content');
  assert.match(content.textContent, /Old per-server mappings need approval/);
  assert.match(content.textContent, /Needs approval/);
  assert.match(content.textContent, new RegExp(channelId));
  const select = content.querySelector('select');
  select.value = guildId;
  await fire(select, 'change');
  const label = 'Approve channel';
  const button = () => [...content.querySelectorAll('button')].find(node => node.textContent === label);
  assert.equal(content.querySelector('input').value, channelId);
  assert.equal(saves, 0);
  await fire(button(), 'click');
  assert.equal(saves, 1);
  assert.match(content.textContent, /Approved/);
  assert.equal(button().disabled, true);
});

test('Command Center inline shield controls cycle Off, Dry, and Live with captured enrollment', async () => {
  const saves = [];
  const h = harness(async (url, options) => {
    if (url.endsWith('/stats')) return response({ events: 12, warns: 3, bans: 1, cases: 4 });
    if (url.includes('/analytics')) return response({ series: [], heatmap: [] });
    if (url.includes('/rules/mention_spam') && options.method === 'PUT') {
      const body = JSON.parse(options.body);
      saves.push({ url, enrollment: options.headers['x-jmodguard-enrollment'], body });
      return response({
        config_patch: { kind: 'rule', id: 'mention_spam', scope: 'guild', value: body.data },
      });
    }
    return response({});
  });
  h.app.state.config = {
    enrollment_id: 'mem-cc-1',
    settings: { prefix: '!', bot_name: 'Guard' },
    rules: [{
      rule_id: 'mention_spam',
      name: 'Mention spam',
      description: 'Limits mentions',
      effective: { enabled: true, dry_run: false, params: { max_mentions: 5 }, actions: [{ at: 1, action: 'delete', duration_minutes: 0, delete_days: 0, reason: '' }], whitelist_roles: [], whitelist_channels: [], whitelist_users: [], include_channels: [] },
      guild_override: null,
      global: { enabled: true, dry_run: false },
    }],
    commands: [{ name: 'warn', effective: { enabled: true } }],
    log_channels: [{ event: 'automod', effective: '123456789012345678' }],
    badwords: [],
  };
  h.app.navigate('dashboard');
  await settle();
  const group = h.document.querySelector('.sf-tri[aria-label="Mention spam mode"]');
  assert.ok(group, 'inline 3-state shield toggle renders for settings editors');
  const dryBtn = [...group.querySelectorAll('button')].find((b) => b.textContent === 'Dry');
  await fire(dryBtn, 'click');
  await settle();
  assert.equal(saves.length, 1);
  assert.equal(saves[0].enrollment, 'mem-cc-1');
  assert.equal(saves[0].body.data.enabled, true);
  assert.equal(saves[0].body.data.dry_run, true);

  const offBtn = [...h.document.querySelectorAll('.sf-tri[aria-label="Mention spam mode"] button')].find((b) => b.textContent === 'Off');
  await fire(offBtn, 'click');
  await settle();
  assert.equal(saves.length, 2);
  assert.equal(saves[1].body.data.enabled, false);

  // Read-only users never see inline mutation controls.
  const ro = harness(async (url) => response(url.includes('/analytics') ? { series: [], heatmap: [] } : { events: 0, warns: 0, bans: 0, cases: 0 }));
  ro.app.state.guilds[0].access = 'dashboard';
  ro.app.state.config = h.app.state.config;
  ro.app.navigate('dashboard');
  await settle();
  assert.equal(ro.document.querySelector('.sf-tri'), null, 'read-only access hides inline rule switches');
});

test('Command Center owner infrastructure strip respects active placement, uses fleet metric when unknown, and reserves stale badge for retained samples', async () => {
  const ownerCalls = [];
  const guildId = '111111111111111111';
  const unmigratedDedicated = usageDatabase({
    id: 'dedicated-registered',
    kind: 'guild',
    pages: 9000,
    policy: { kind: 'dedicated', guild_id: guildId },
  });
  const sharedOne = usageDatabase({
    id: 'shared-1',
    kind: 'guild',
    pages: 100,
    policy: { kind: 'shared' },
  });
  const sharedTwo = usageDatabase({
    id: 'shared-2',
    kind: 'guild',
    pages: 256,
    policy: { kind: 'shared' },
  });
  const botResource = {
    generated_at_ms: fixtureClockEpoch(),
    processes: {
      bot: {
        info: { ready: true },
        current: {
          availability: 'available',
          age_ms: 1000,
          stale_after_ms: 120000,
          stale: false,
          cpu_tenths: 62,
          memory: { program_bytes: 88080384, limit: { Bytes: 268435456 } },
          gauges: { shard_latency_ms: 42 },
        },
      },
    },
  };

  // Case 1: Active placement points at shared-2 while a dedicated store is registered for the same guild.
  const placed = ownerHarness(async (url) => {
    ownerCalls.push(url);
    if (url === '/api/database-usage') return response(usageOverview([unmigratedDedicated, sharedOne, sharedTwo]));
    if (url.startsWith('/api/owner/resources')) return response(botResource);
    if (url.includes('/analytics')) return response({ series: [], heatmap: [] });
    return response({ events: 5, warns: 1, bans: 0, cases: 1 });
  });
  placed.app.state.config = { ...configuredDashboard(), store_id: 'shared-2' };
  placed.app.navigate('dashboard');
  await settle();
  const strip = placed.document.querySelector('.sf-infra');
  assert.ok(strip, 'owner sees the infrastructure strip');
  assert.ok(ownerCalls.includes('/api/database-usage'));
  assert.ok(ownerCalls.some((u) => u.startsWith('/api/owner/resources')));
  assert.match(strip.textContent, /Guild store DB/);
  assert.match(strip.textContent, /1\.05 MB/, 'active placement selects shared-2 over unmigrated dedicated and shared-1');
  assert.match(strip.textContent, /84 MiB \/ 256 MiB/);
  assert.match(strip.textContent, /6\.20%.*42 ms/);
  assert.doesNotMatch(strip.textContent, /Stale sample/);

  // Case 2: Unknown placement uses an explicitly fleet-level metric rather than guessing guild placement.
  const fleet = ownerHarness(async (url) => {
    if (url === '/api/database-usage') return response(usageOverview([sharedOne, sharedTwo]));
    if (url.startsWith('/api/owner/resources')) return response(botResource);
    if (url.includes('/analytics')) return response({ series: [], heatmap: [] });
    return response({ events: 5, warns: 1, bans: 0, cases: 1 });
  });
  fleet.app.state.config = configuredDashboard();
  fleet.app.navigate('dashboard');
  await settle();
  assert.match(fleet.document.querySelector('.sf-infra').textContent, /Fleet DB peak/);

  // Case 3: Unmeasured first probe shows Unavailable without a Stale sample badge; retained stale sample shows the badge.
  const unmeasured = ownerHarness(async (url) => {
    if (url === '/api/database-usage') return response(usageOverview([unknownDatabase()]));
    if (url.startsWith('/api/owner/resources')) return response(botResource);
    if (url.includes('/analytics')) return response({ series: [], heatmap: [] });
    return response({ events: 5, warns: 1, bans: 0, cases: 1 });
  });
  unmeasured.app.state.config = configuredDashboard();
  unmeasured.app.navigate('dashboard');
  await settle();
  assert.match(unmeasured.document.querySelector('.sf-infra').textContent, /Unavailable/);
  assert.doesNotMatch(unmeasured.document.querySelector('.sf-infra').textContent, /Stale sample/);

  const retainedStale = ownerHarness(async (url) => {
    if (url === '/api/database-usage') return response(usageOverview([{ ...sharedTwo, status: 'stale', stale: true }]));
    if (url.startsWith('/api/owner/resources')) return response(botResource);
    if (url.includes('/analytics')) return response({ series: [], heatmap: [] });
    return response({ events: 5, warns: 1, bans: 0, cases: 1 });
  });
  retainedStale.app.state.config = { ...configuredDashboard(), store_id: 'shared-2' };
  retainedStale.app.navigate('dashboard');
  await settle();
  assert.match(retainedStale.document.querySelector('.sf-infra').textContent, /Stale sample/);

  const nonOwnerCalls = [];
  const nonOwner = harness(async (url) => {
    nonOwnerCalls.push(url);
    return response(url.includes('/analytics') ? { series: [], heatmap: [] } : { events: 5, warns: 1, bans: 0, cases: 1 });
  });
  nonOwner.app.state.config = configuredDashboard();
  nonOwner.app.navigate('dashboard');
  await settle();
  assert.equal(nonOwner.document.querySelector('.sf-infra'), null, 'non-owner never sees infrastructure strip');
  assert.ok(!nonOwnerCalls.some((u) => /database-usage|owner\/resources/.test(u)));
});

test('Sentinel Fleet server rail switches servers, returns from Fleet, and ribbon ignores disabled dry-run rules', async () => {
  const h = ownerHarness(async (url) => response(url.endsWith('/config') ? { ...configuredDashboard(), enrollment_id: 'e2' } : {}));
  h.app.state.config = configuredDashboard();
  h.app.navigate('dashboard');
  await settle();
  // configuredDashboard() has 1 enabled non-dry rule and 1 disabled rule with dry_run: true.
  const ribbon = h.document.querySelector('.sf-ribbon');
  assert.doesNotMatch(ribbon.textContent, /1 dry/, 'disabled rule with dry_run=true is not counted as dry in telemetry ribbon');

  const railButtons = () => [...h.document.querySelectorAll('.sf-rail-guilds .sf-srv-btn')];
  assert.equal(railButtons().length, 2, 'rail lists each server');
  await fire(railButtons()[1], 'click');
  await settle();
  assert.equal(h.app.state.guildId, h.app.state.guilds[1].id);
  const fleetBtn = h.document.querySelector('[data-rail-fleet]');
  assert.ok(fleetBtn);
  await fire(fleetBtn, 'click');
  assert.equal(h.app.state.tab, 'servers');

  // Clicking the already-selected server from Fleet returns to its workspace.
  await fire(railButtons()[1], 'click');
  await settle();
  assert.equal(h.app.state.tab, 'dashboard', 'clicking already-selected server from Fleet opens Command Center');

  // Clicking a different server from Fleet switches guild and opens Command Center.
  await fire(h.document.querySelector('[data-rail-fleet]'), 'click');
  assert.equal(h.app.state.tab, 'servers');
  await fire(railButtons()[0], 'click');
  await settle();
  assert.equal(h.app.state.guildId, h.app.state.guilds[0].id);
  assert.equal(h.app.state.tab, 'dashboard', 'clicking another server from Fleet opens its Command Center');
});

test('expandable server rail shows enlarged icons, names, status, fleet label, persists state, and survives blocked storage', async () => {
  const storage = new Map();
  const makeGuilds = () => [
    { id: '987654321098765432', name: 'Alpha Community', icon: 'hash1', enrollment_status: 'set_up', access: 'manage', can_ban_members: true, can_delete_cases: true },
    { id: '987654321098765433', name: 'Very Long Beta Guild Name That Should Truncate Cleanly', icon: null, enrollment_status: 'pending', access: 'manage', can_ban_members: true, can_delete_cases: true },
  ];
  const setupRail = (sharedStorage) => {
    const h = harness(async (url) => response(url.endsWith('/config') ? { ...configuredDashboard(), enrollment_id: 'e-rail' } : {}), sharedStorage);
    h.app.state.me = { user: { id: '123456789012345678', username: 'owner' }, is_bot_owner: true, owner_preview: false };
    h.app.state.guilds = makeGuilds();
    h.app.state.guildId = h.app.state.guilds[0].id;
    h.app.state.config = configuredDashboard();
    h.app.navigate('dashboard');
    return h;
  };

  const h = setupRail(storage);
  await settle();
  const rail = () => h.document.querySelector('#server-rail');
  const toggle = () => h.document.querySelector('[data-rail-toggle]');
  const railButtons = () => [...h.document.querySelectorAll('.sf-rail-guilds .sf-srv-btn')];
  const fleetBtn = () => h.document.querySelector('[data-rail-fleet]');

  // Default collapsed state: enlarged 32px rail icons vs 20px ServerPicker icon, icon-only rows with accessible names.
  assert.equal(rail().classList.contains('sf-rail-expanded'), false);
  assert.equal(rail().getAttribute('data-rail-expanded'), 'false');
  assert.equal(toggle().tagName, 'BUTTON');
  assert.equal(toggle().getAttribute('type'), 'button');
  assert.equal(toggle().getAttribute('aria-expanded'), 'false');
  assert.equal(toggle().getAttribute('aria-controls'), 'server-rail');
  assert.equal(toggle().getAttribute('aria-label'), 'Expand server rail');
  assert.equal(railButtons()[0].querySelector('img.server-icon').getAttribute('width'), '32');
  assert.equal(railButtons()[0].querySelector('img.server-icon').getAttribute('height'), '32');
  assert.equal(h.document.querySelector('#guild-select img.server-icon').getAttribute('width'), '20');
  assert.equal(h.document.querySelectorAll('.sf-srv-name').length, 0, 'collapsed rail hides server name labels');
  assert.equal(railButtons()[0].getAttribute('aria-label'), 'Alpha Community — Set up');
  assert.equal(railButtons()[1].getAttribute('aria-label'), 'Very Long Beta Guild Name That Should Truncate Cleanly — Pending');
  assert.equal(fleetBtn().getAttribute('aria-label'), 'Fleet and server access');

  // Expand rail: shows brand name, full server names with tooltip title, explicit enrollment status, and Fleet label.
  await fire(toggle(), 'click');
  await settle();
  assert.equal(rail().classList.contains('sf-rail-expanded'), true);
  assert.equal(rail().getAttribute('data-rail-expanded'), 'true');
  assert.equal(toggle().getAttribute('aria-expanded'), 'true');
  assert.equal(toggle().getAttribute('aria-label'), 'Collapse server rail');
  assert.equal(h.document.querySelector('.sf-brand-name').textContent, 'jModGuard');
  assert.equal(railButtons()[0].querySelector('.sf-srv-name').textContent, 'Alpha Community');
  assert.equal(railButtons()[0].querySelector('.sf-srv-status').textContent, 'Set up');
  assert.equal(railButtons()[1].querySelector('.sf-srv-name').textContent, 'Very Long Beta Guild Name That Should Truncate Cleanly');
  assert.equal(railButtons()[1].querySelector('.sf-srv-name').getAttribute('title'), 'Very Long Beta Guild Name That Should Truncate Cleanly');
  assert.equal(railButtons()[1].querySelector('.sf-srv-status').textContent, 'Pending');
  assert.equal(railButtons()[0].getAttribute('aria-label'), null, 'expanded server rows use visible text as accessible name');
  assert.equal(fleetBtn().querySelector('.sf-srv-name').textContent, 'Fleet & Access');
  assert.equal(storage.get('jmodguard.railExpanded'), 'true');

  // Selection and Fleet shortcut keep working while expanded and leave expanded state intact.
  await fire(railButtons()[1], 'click');
  await settle();
  assert.equal(h.app.state.guildId, '987654321098765433');
  assert.equal(rail().classList.contains('sf-rail-expanded'), true);
  await fire(fleetBtn(), 'click');
  await settle();
  assert.equal(h.app.state.tab, 'servers');
  assert.equal(rail().classList.contains('sf-rail-expanded'), true);

  // Reloading restores the persisted expanded preference.
  const reloaded = setupRail(storage);
  await settle();
  assert.equal(reloaded.document.querySelector('#server-rail').classList.contains('sf-rail-expanded'), true);
  assert.equal(reloaded.document.querySelector('[data-rail-toggle]').getAttribute('aria-expanded'), 'true');
  assert.equal(reloaded.document.querySelectorAll('.sf-rail-guilds .sf-srv-name').length, 2);

  // Collapsing updates the DOM and persists false.
  await fire(reloaded.document.querySelector('[data-rail-toggle]'), 'click');
  await settle();
  assert.equal(reloaded.document.querySelector('#server-rail').classList.contains('sf-rail-expanded'), false);
  assert.equal(reloaded.document.querySelector('[data-rail-toggle]').getAttribute('aria-expanded'), 'false');
  assert.equal(reloaded.document.querySelectorAll('.sf-srv-name').length, 0);
  assert.equal(storage.get('jmodguard.railExpanded'), 'false');

  // Blocked browser storage starts collapsed without throwing and toggles cleanly in memory.
  const blockedStorage = { get() { throw new Error('blocked'); }, set() { throw new Error('blocked'); } };
  const blocked = setupRail(blockedStorage);
  await settle();
  assert.equal(blocked.document.querySelector('#server-rail').classList.contains('sf-rail-expanded'), false);
  await fire(blocked.document.querySelector('[data-rail-toggle]'), 'click');
  await settle();
  assert.equal(blocked.document.querySelector('#server-rail').classList.contains('sf-rail-expanded'), true);
});

test('Automod Rules workbench selects rules via keyboard, compares underlying values, handles onboarding expected state, and hides empty search', async () => {
  const puts = [];
  const h = harness(async (url, options) => {
    if (options?.method === 'PUT') {
      puts.push({ url, body: JSON.parse(options.body) });
      return response({ config_patch: { kind: 'rule', id: 'onboarding_bot_trap', scope: 'guild', value: JSON.parse(options.body).data } });
    }
    return response({});
  });
  const trapEffective = { enabled: true, dry_run: false, params: { role_id: '555', join_window_minutes: 30, cleanup_window_minutes: 10 }, actions: [], whitelist_roles: [], whitelist_channels: [], whitelist_users: [], include_channels: [] };
  h.app.state.config = {
    enrollment_id: 'mem-wb-1',
    settings: { prefix: '!', bot_name: 'Guard' },
    rules: [
      {
        rule_id: 'mention_spam',
        name: 'Mention spam',
        description: 'Limits mentions',
        effective: { enabled: true, dry_run: false, params: { max_mentions: 5 }, actions: [{ at: 1, action: 'ban', duration_minutes: 0, delete_days: 0, purge_last_hour: true, reason: '' }], whitelist_roles: ['222'], whitelist_channels: [], whitelist_users: [], include_channels: [] },
        guild_override: { enabled: true, dry_run: false, params: { max_mentions: 5 }, actions: [{ at: 1, action: 'ban', duration_minutes: 0, delete_days: 0, purge_last_hour: true, reason: '' }], whitelist_roles: ['222'] },
        global: { enabled: true, dry_run: true, params: { max_mentions: 5 }, actions: [{ at: 1, action: 'ban', duration_minutes: 0, delete_days: 0, purge_last_hour: false, reason: '' }], whitelist_roles: ['111'], whitelist_channels: [], whitelist_users: [], include_channels: [] },
      },
      {
        rule_id: 'onboarding_bot_trap',
        name: 'Onboarding bot trap',
        description: 'Catches onboarding bots',
        effective: trapEffective,
        guild_override: trapEffective,
        global: null,
      },
      {
        rule_id: 'invite',
        name: 'Invite links',
        description: 'Blocks Discord invites',
        effective: { enabled: false, dry_run: false, params: { allowlist_codes: [] }, actions: [{ at: 1, action: 'delete', duration_minutes: 0, delete_days: 0, reason: '' }], whitelist_roles: [], whitelist_channels: [], whitelist_users: [], include_channels: [] },
        guild_override: null,
        global: { enabled: false, dry_run: false, params: { allowlist_codes: [] }, actions: [{ at: 1, action: 'delete', duration_minutes: 0, delete_days: 0, reason: '' }] },
      },
    ],
    commands: [],
    log_channels: [{ event: 'automod', effective: '999888777666555444' }],
    badwords: [],
  };
  h.app.navigate('rules');
  await settle();
  const inspector = () => h.document.querySelector('.sf-wb-inspector');
  assert.ok(inspector(), 'rule inspector renders beside the rule list');
  assert.equal(inspector().querySelector('#sf-rule-inspector-title').textContent, 'Mention spam');
  assert.match(inspector().textContent, /#999888777666555444/, 'Discord preview shows routed automod channel');

  // Switch to Global Diff tab inside the inline inspector: detects purge_last_hour, swapped role IDs, and labels matching fields.
  const diffTab = [...inspector().querySelectorAll('[role="tab"]')].find((b) => b.textContent === 'Global Diff');
  await fire(diffTab, 'click');
  const diffRows = Object.fromEntries([...inspector().querySelectorAll('.sf-diff-table tbody tr')].map((tr) => [tr.querySelector('th').textContent, tr.textContent]));
  assert.match(diffRows.Enabled, /Matches global/, 'equal field on a stored guild override says Matches global');
  assert.match(diffRows.Mode, /Dry-run[\s\S]*Enforce[\s\S]*Override/);
  assert.match(diffRows.Actions, /purge 1h[\s\S]*Override/, 'ban purge_last_hour difference is detected');
  assert.match(diffRows.Exemptions, /111[\s\S]*222[\s\S]*Override/, 'swapped exemption role ID is detected');
  assert.equal(h.app.isDirty(), false, 'switching inspector view never marks drafts dirty');

  // Keyboard-operable selection button switches to Onboarding bot trap, and Off sends expected state.
  const trapSelectBtn = [...h.document.querySelectorAll('.rule-list-card button.sf-wb-select-btn')].find((b) => b.textContent === 'Onboarding bot trap');
  assert.ok(trapSelectBtn, 'rule list exposes a focusable selection button');
  assert.equal(trapSelectBtn.getAttribute('aria-pressed'), 'false');
  await fire(trapSelectBtn, 'click');
  assert.equal(inspector().querySelector('#sf-rule-inspector-title').textContent, 'Onboarding bot trap');
  const offBtn = [...inspector().querySelectorAll('.sf-tri[aria-label="Onboarding bot trap inspector mode"] button')].find((b) => b.textContent === 'Off');
  await fire(offBtn, 'click');
  await settle();
  assert.equal(puts.length, 1);
  assert.deepEqual(puts[0].body.expected, trapEffective, 'onboarding trap inline toggle includes expected rule');
  assert.equal(puts[0].body.data.enabled, false);

  // Zero-match filter hides the inspector instead of leaving an unrelated rule editable.
  const search = h.document.querySelector('input[aria-label="Filter automod rules"]');
  search.value = 'no-matching-rule-xyz';
  await fire(search, 'input');
  assert.equal(h.app.isDirty(), false, 'rule search never marks drafts dirty');
  assert.equal(h.document.querySelectorAll('.rule-list-card').length, 0);
  assert.equal(inspector(), null, 'zero-match search hides the inspector');

  // Matching search shows only matching rule and updates inspector.
  search.value = 'invite';
  await fire(search, 'input');
  assert.equal(h.document.querySelectorAll('.rule-list-card').length, 1);
  assert.equal(inspector().querySelector('#sf-rule-inspector-title').textContent, 'Invite links');
});

test('Commands workbench uses roles/grant_roles, shipped built-in baselines, and keyboard row selection', async () => {
  const h = harness(async () => response({}));
  h.app.state.config = {
    enrollment_id: 'mem-cmd-1',
    settings: { prefix: '!', bot_name: 'Guard' },
    rules: [],
    commands: [
      {
        name: 'warn',
        scope: 'guild',
        builtin: true,
        guild_override: { name: 'warn', category: 'Moderation', description: 'Warn user', permission: 'Moderator', enabled: true, cooldown_secs: 10, aliases: ['w'], roles: ['222'], grant_roles: ['333'] },
        global: { name: 'warn', category: 'Moderation', description: 'Warn user', permission: 'Moderator', enabled: true, cooldown_secs: 0, aliases: [], roles: ['111'], grant_roles: [] },
        default: { name: 'warn', category: 'Moderation', description: 'Warn user', permission: 'Moderator', enabled: true, cooldown_secs: 0, aliases: [], roles: ['111'], grant_roles: [] },
        effective: { name: 'warn', category: 'Moderation', description: 'Warn user', permission: 'Moderator', enabled: true, cooldown_secs: 10, aliases: ['w'], roles: ['222'], grant_roles: ['333'] },
      },
      {
        name: 'ban',
        scope: 'global',
        builtin: true,
        guild_override: null,
        global: { name: 'ban', category: 'Moderation', description: 'Ban user', permission: 'BanMembers', enabled: false, cooldown_secs: 0, aliases: [], roles: [], grant_roles: [] },
        default: { name: 'ban', category: 'Moderation', description: 'Ban user', permission: 'BanMembers', enabled: true, cooldown_secs: 0, aliases: [], roles: [], grant_roles: [] },
        effective: { name: 'ban', category: 'Moderation', description: 'Ban user', permission: 'BanMembers', enabled: true, cooldown_secs: 0, aliases: [], roles: [], grant_roles: [] },
      },
      {
        name: 'softban',
        scope: 'default',
        builtin: true,
        guild_override: null,
        global: null,
        default: { name: 'softban', category: 'Moderation', description: 'Softban user', permission: 'BanMembers', enabled: true, cooldown_secs: 0, aliases: [], roles: [], grant_roles: [] },
        effective: { name: 'softban', category: 'Moderation', description: 'Softban user', permission: 'BanMembers', enabled: true, cooldown_secs: 0, aliases: [], roles: [], grant_roles: [] },
      },
      {
        name: 'ping',
        scope: 'global',
        builtin: true,
        guild_override: null,
        global: { name: 'ping', category: 'Utility', description: 'Check latency', permission: 'Everyone', enabled: true, cooldown_secs: 5, aliases: [], roles: [], grant_roles: [] },
        default: { name: 'ping', category: 'Utility', description: 'Check latency', permission: 'Everyone', enabled: true, cooldown_secs: 5, aliases: [], roles: [], grant_roles: [] },
        effective: { name: 'ping', category: 'Utility', description: 'Check latency', permission: 'Everyone', enabled: true, cooldown_secs: 5, aliases: [], roles: [], grant_roles: [] },
      },
    ],
    log_channels: [],
    badwords: [],
  };
  h.app.navigate('commands');
  await settle();
  const inspector = () => h.document.querySelector('.sf-wb-inspector');
  assert.equal(inspector().querySelector('#sf-cmd-inspector-title').textContent, '!warn');
  const warnRows = Object.fromEntries([...inspector().querySelectorAll('.sf-diff-table tbody tr')].map((tr) => [tr.querySelector('th').textContent, tr.textContent]));
  assert.match(warnRows.Cooldown, /0s[\s\S]*10s[\s\S]*Override/);
  assert.match(warnRows['Role restrictions'], /111[\s\S]*222[\s\S]*Override/, 'swapped role restriction ID flags Override');
  assert.match(warnRows['Role grants'], /None[\s\S]*333[\s\S]*Override/, 'role grants are compared separately from restrictions');

  // Stale disabled global seed on a built-in without guild_override uses resolved default (shipped default, no false Override).
  const banBtn = h.document.querySelector('.commands-table button[aria-label="Inspect ban"]');
  assert.ok(banBtn, 'command row exposes keyboard-focusable Inspect icon button');
  await fire(banBtn, 'click');
  assert.equal(inspector().querySelector('#sf-cmd-inspector-title').textContent, '!ban');
  assert.match(inspector().textContent, /shipped default/);
  const banRows = Object.fromEntries([...inspector().querySelectorAll('.sf-diff-table tbody tr')].map((tr) => [tr.querySelector('th').textContent, tr.textContent]));
  assert.match(banRows.State, /Enabled[\s\S]*Enabled[\s\S]*Inherited/, 'ignores stale disabled global seed for built-in');

  // Keyboard selection button selects shipped built-in softban and shows shipped default baseline (not Server only).
  const softbanBtn = h.document.querySelector('.commands-table button[aria-label="Inspect softban"]');
  assert.ok(softbanBtn, 'command row exposes focusable Inspect button for softban');
  await fire(softbanBtn, 'click');
  assert.equal(inspector().querySelector('#sf-cmd-inspector-title').textContent, '!softban');
  assert.match(inspector().textContent, /shipped default/);
  assert.doesNotMatch(inspector().textContent, /Server only/);

  const filter = h.document.querySelector('select[aria-label="Filter commands by category"]');
  filter.value = 'Utility';
  await fire(filter, 'change');
  assert.equal(h.app.isDirty(), false, 'category filter never marks drafts dirty');
  assert.equal(h.document.querySelectorAll('.commands-table tbody tr').length, 1);
  assert.equal(inspector().querySelector('#sf-cmd-inspector-title').textContent, '!ping');
});

test('Log Channels routing nav preserves focused stream across refreshes and restores All streams', async () => {
  const h = harness(async () => response({}));
  h.app.state.config = {
    enrollment_id: 'mem-log-1',
    settings: { prefix: '!' },
    rules: [],
    commands: [],
    log_channels: [
      { event: 'automod', effective: '111222333444555666', ignore: { users: [], channels: [] } },
      { event: 'member_join', effective: '0', ignore: { users: [], channels: [] } },
    ],
    badwords: [],
  };
  h.app.navigate('logchannels');
  await settle();
  assert.equal(h.document.querySelectorAll('.log-channel-card').length, 2, 'default shows all streams');
  const navButtons = [...h.document.querySelectorAll('.sf-log-nav-btn')];
  assert.equal(navButtons.length, 3, 'All streams + 2 event streams');
  await fire(navButtons[2], 'click');
  assert.equal(h.document.querySelectorAll('.log-channel-card').length, 1, 'focuses selected stream');
  assert.match(h.document.querySelector('.log-channel-card').textContent, /Member join/i);

  // A background receipt or save remounting Content keeps the focused stream selected.
  h.app.renderTab();
  await settle();
  assert.equal(h.document.querySelectorAll('.log-channel-card').length, 1, 'focused stream survives renderTab remount');
  assert.match(h.document.querySelector('.log-channel-card').textContent, /Member join/i);

  await fire(h.document.querySelectorAll('.sf-log-nav-btn')[0], 'click');
  assert.equal(h.document.querySelectorAll('.log-channel-card').length, 2, 'All streams restores full list');

  // Switching to another guild resets focused stream cleanly.
  await fire(h.document.querySelectorAll('.sf-log-nav-btn')[2], 'click');
  assert.equal(h.document.querySelectorAll('.log-channel-card').length, 1);
  h.app.state.guildId = h.app.state.guilds[1].id;
  h.app.state.config = { ...h.app.state.config, enrollment_id: 'mem-log-2' };
  h.app.renderTab();
  await settle();
  assert.equal(h.document.querySelectorAll('.log-channel-card').length, 2, 'guild switch resets focused log stream');
});

test('Workbench preserves filters across same-server refreshes, resets across server switches, and renders ban delete_days, invite allowlist, command behavior diff, and global/fenced rule toggles', async () => {
  const pendingSaves = [];
  const h = harness((url, options) => {
    if (options?.method === 'PUT') {
      return new Promise((resolve) => pendingSaves.push({ url, body: JSON.parse(options.body), resolve }));
    }
    return Promise.resolve(response({}));
  });
  h.app.state.config = {
    enrollment_id: 'mem-s1',
    settings: { prefix: '!' },
    rules: [
      {
        rule_id: 'invite',
        name: 'Invite links',
        description: 'Blocks Discord invites',
        effective: { enabled: true, dry_run: false, params: { allowlist_codes: ['partner1'] }, actions: [{ at: 1, action: 'ban', duration_minutes: 0, delete_days: 3, purge_last_hour: false, reason: 'Promo' }], whitelist_roles: [], whitelist_channels: [], whitelist_users: [], include_channels: [] },
        guild_override: null,
        global: { enabled: true, dry_run: false, params: { allowlist_codes: ['partner1'] }, actions: [{ at: 1, action: 'ban', duration_minutes: 0, delete_days: 3, purge_last_hour: false, reason: 'Promo' }] },
      },
    ],
    commands: [
      {
        name: 'custom_welcome',
        scope: 'guild',
        builtin: false,
        guild_override: { name: 'custom_welcome', category: 'Custom', description: 'Welcome', permission: 'Everyone', enabled: true, cooldown_secs: 0, aliases: [], roles: [], grant_roles: [], behavior: { kind: 'plan', params: { steps: [{ type: 'reply', text: 'Hi' }, { type: 'log' }] } } },
        global: { name: 'custom_welcome', category: 'Custom', description: 'Welcome', permission: 'Everyone', enabled: true, cooldown_secs: 0, aliases: [], roles: [], grant_roles: [], behavior: { kind: 'plan', params: { steps: [{ type: 'reply', text: 'Hi' }] } } },
        default: { name: 'custom_welcome', category: 'Custom', description: 'Welcome', permission: 'Everyone', enabled: true, cooldown_secs: 0, aliases: [], roles: [], grant_roles: [], behavior: { kind: 'plan', params: { steps: [{ type: 'reply', text: 'Hi' }] } } },
        effective: { name: 'custom_welcome', category: 'Custom', description: 'Welcome', permission: 'Everyone', enabled: true, cooldown_secs: 0, aliases: [], roles: [], grant_roles: [], behavior: { kind: 'plan', params: { steps: [{ type: 'reply', text: 'Hi' }, { type: 'log' }] } } },
      },
    ],
    log_channels: [],
    badwords: [],
  };

  // Invite allowlist summary + ban delete_days preview + filter persistence across renderTab().
  h.app.navigate('rules');
  await settle();
  const ruleInsp = h.document.querySelector('.sf-wb-inspector');
  assert.match(ruleInsp.textContent, /isn't on the allowed list/, 'invite allowlist summary reflects allowlist_codes');
  assert.match(ruleInsp.textContent, /delete 3d/, 'ban escalation preview renders delete_days');

  const ruleSearch = h.document.querySelector('input[aria-label="Filter automod rules"]');
  ruleSearch.value = 'invite';
  await fire(ruleSearch, 'input');
  h.app.renderTab();
  await settle();
  assert.equal(h.document.querySelector('input[aria-label="Filter automod rules"]').value, 'invite', 'rule filter persists across same-server refresh');

  // Pending rule mode save ignores late response after switching servers.
  const dryBtn = [...h.document.querySelectorAll('.sf-tri[aria-label="Invite links inspector mode"] button')].find((b) => b.textContent === 'Dry');
  const savePromise = fire(dryBtn, 'click');
  assert.equal(pendingSaves.length, 1);
  assert.equal(pendingSaves[0].body.scope, 'guild');
  // Switch server before the PUT resolves.
  h.app.state.guildId = h.app.state.guilds[1].id;
  h.app.state.config = {
    enrollment_id: 'mem-s2',
    settings: { prefix: '?' },
    rules: [{ ...h.app.state.config.rules[0], effective: { ...h.app.state.config.rules[0].effective, dry_run: false } }],
    commands: [],
    log_channels: [],
    badwords: [],
  };
  pendingSaves[0].resolve(response({ config_patch: { kind: 'rule', id: 'invite', scope: 'guild', value: { ...pendingSaves[0].body.data, dry_run: true } } }));
  await savePromise;
  await settle();
  assert.equal(h.app.state.config.rules[0].effective.dry_run, false, 'late response from server A never patches server B');

  // Server switch resets rule search filter.
  h.app.renderTab();
  await settle();
  assert.equal(h.document.querySelector('input[aria-label="Filter automod rules"]').value, '', 'server switch resets rule filter');

  // Global workspace (guildId === "0") sends scope: "global".
  h.app.state.guildId = '0';
  h.app.state.guilds.push({ id: '0', name: 'Global', access: 'manage' });
  h.app.state.config = { ...h.app.state.config, enrollment_id: null };
  h.app.navigate('rules');
  await settle();
  const globalDry = [...h.document.querySelectorAll('.sf-tri[aria-label="Invite links inspector mode"] button')].find((b) => b.textContent === 'Dry');
  const globalSave = fire(globalDry, 'click');
  assert.equal(pendingSaves.at(-1).body.scope, 'global', 'global workbench rule toggle targets global scope');
  pendingSaves.at(-1).resolve(response({ config_patch: { kind: 'rule', id: 'invite', scope: 'global', value: pendingSaves.at(-1).body.data } }));
  await globalSave;
  await settle();

  // Command diff includes behavior comparison, including parameter changes within a matching step count/type.
  h.app.state.guildId = h.app.state.guilds[0].id;
  h.app.state.config = {
    enrollment_id: 'mem-s1',
    settings: { prefix: '!' },
    rules: [],
    commands: [
      {
        name: 'custom_welcome',
        scope: 'guild',
        builtin: false,
        guild_override: { name: 'custom_welcome', category: 'Custom', description: 'Welcome', permission: 'Everyone', enabled: true, cooldown_secs: 0, aliases: [], roles: [], grant_roles: [], behavior: { kind: 'plan', params: { steps: [{ type: 'reply', template: 'Welcome aboard!' }] } } },
        global: { name: 'custom_welcome', category: 'Custom', description: 'Welcome', permission: 'Everyone', enabled: true, cooldown_secs: 0, aliases: [], roles: [], grant_roles: [], behavior: { kind: 'plan', params: { steps: [{ type: 'reply', template: 'Hi' }] } } },
        default: { name: 'custom_welcome', category: 'Custom', description: 'Welcome', permission: 'Everyone', enabled: true, cooldown_secs: 0, aliases: [], roles: [], grant_roles: [], behavior: { kind: 'plan', params: { steps: [{ type: 'reply', template: 'Hi' }] } } },
        effective: { name: 'custom_welcome', category: 'Custom', description: 'Welcome', permission: 'Everyone', enabled: true, cooldown_secs: 0, aliases: [], roles: [], grant_roles: [], behavior: { kind: 'plan', params: { steps: [{ type: 'reply', template: 'Welcome aboard!' }] } } },
      },
    ],
    log_channels: [],
    badwords: [],
  };
  h.app.navigate('commands');
  await settle();
  const cmdRows = Object.fromEntries([...h.document.querySelectorAll('.sf-diff-table tbody tr')].map((tr) => [tr.querySelector('th').textContent, tr.textContent]));
  assert.match(cmdRows.Behavior, /template=Hi[\s\S]*template=Welcome aboard![\s\S]*Override/, 'command plan step parameter changes are displayed and flagged as Override');
});

test('DataTable and direct Mantine Table use Mantine striping and row borders without daisy classes', async () => {
  const { fetchImpl } = caseFixture();
  const h = harness(fetchImpl);
  const casesRoot = await casesView(h);
  await settle();
  const region = casesRoot.querySelector('.table-scroll[role="region"]');
  assert.ok(region, 'DataTable preserves its scrollable region wrapper');
  assert.equal(region.getAttribute('aria-label'), 'Scrollable data table');
  const caseTable = region.querySelector('table');
  assert.ok(caseTable.classList.contains('mantine-Table-table'), 'DataTable renders Mantine Table');
  assert.ok(caseTable.classList.contains('case-table'), 'DataTable keeps page-specific table class');
  assert.equal(caseTable.classList.contains('table'), false, 'daisy .table class is removed');
  assert.equal(caseTable.classList.contains('table-zebra'), false, 'daisy .table-zebra class is removed');
  assert.equal(caseTable.style.getPropertyValue('--table-striped-color'), 'var(--panel2)');
  assert.equal(caseTable.style.getPropertyValue('--table-border-color'), 'var(--shell-border)');
  const caseBody = caseTable.querySelector('tbody');
  assert.ok(caseBody.classList.contains('mantine-Table-tbody'), 'DataTable uses Mantine Table.Tbody');
  const caseRow = caseBody.querySelector('tr');
  assert.ok(caseRow.classList.contains('mantine-Table-tr'), 'DataTable rows use Mantine Table.Tr');
  assert.equal(caseRow.getAttribute('data-striped'), 'even', 'zebra tables match even-row striping via Mantine prop');
  assert.equal(caseRow.getAttribute('data-with-row-border'), 'true', 'row borders come from Mantine Table');

  h.app.state.config = {
    settings: { prefix: '!' },
    rules: [],
    commands: [
      {
        name: 'warn',
        scope: 'guild',
        builtin: true,
        guild_override: null,
        global: null,
        default: { name: 'warn', category: 'Moderation', description: 'Warn a member', permission: 'Moderate Members', enabled: true, cooldown_secs: 0, aliases: [], roles: [], grant_roles: [], behavior: { kind: 'warn', params: {} } },
        effective: { name: 'warn', category: 'Moderation', description: 'Warn a member', permission: 'Moderate Members', enabled: true, cooldown_secs: 0, aliases: [], roles: [], grant_roles: [], behavior: { kind: 'warn', params: {} } },
      },
    ],
    log_channels: [],
    badwords: [],
  };
  h.app.navigate('commands');
  await settle();
  const cmdTable = h.document.querySelector('.commands-table');
  assert.ok(cmdTable.classList.contains('mantine-Table-table'));
  assert.equal(cmdTable.classList.contains('table'), false);
  assert.equal(cmdTable.classList.contains('table-zebra'), false);
  assert.equal(cmdTable.querySelector('tbody tr').getAttribute('data-striped'), null, 'commands-table opts out of zebra striping');
  const diffTable = h.document.querySelector('.sf-diff-table');
  assert.ok(diffTable.classList.contains('mantine-Table-table'));
  assert.equal(diffTable.classList.contains('table'), false);
  assert.equal(diffTable.querySelector('tbody tr').getAttribute('data-striped'), null, 'direct Table stays unstriped');
});

test('workspace form controls render Mantine TextInput, NativeSelect, Textarea, Switch, and Checkbox without daisy classes', async () => {
  const { fetchImpl } = caseFixture();
  const h = harness(fetchImpl);
  const casesRoot = await casesView(h);
  await settle();
  const dateInput = casesRoot.querySelector('input[type="date"]');
  assert.ok(dateInput, 'list filters retain native type="date" inputs');
  assert.ok(dateInput.classList.contains('mantine-TextInput-input'), 'date filter uses Mantine TextInput');
  assert.equal(dateInput.classList.contains('input'), false);
  const filterSelect = casesRoot.querySelector('.list-filters select');
  assert.ok(filterSelect.classList.contains('mantine-NativeSelect-input'), 'list filter uses Mantine NativeSelect');
  assert.equal(filterSelect.classList.contains('select'), false);

  h.app.state.config = {
    enrollment_id: 'e1',
    settings: { prefix: '!', bot_name: '' },
    global_settings: { prefix: '!' },
    rules: [],
    commands: [],
    log_channels: [{ event: 'message_delete', effective: '123456789012345678', ignore: { users: [], channels: [] } }],
    badwords: [],
    templates: [],
  };
  const modal = await h.app.editRule({
    rule_id: 'custom:12345678',
    name: 'Custom',
    custom: true,
    effective: {
      name: 'Custom',
      enabled: true,
      dry_run: true,
      skip_moderators: true,
      log_automod: true,
      open_case: false,
      params: { kind: 'channel_content', links: true, attachments: false, gifs: false, stickers: false, allowed_domains: [] },
      actions: [{ at: 1, action: 'warn', reason: '' }],
      whitelist_roles: [],
      whitelist_channels: [],
      whitelist_users: [],
      include_channels: [],
    },
  });
  const switchInput = modal.querySelector('input[role="switch"]');
  assert.ok(switchInput?.classList.contains('mantine-Switch-input'), 'rule toggles use Mantine Switch');
  assert.equal(switchInput.classList.contains('toggle'), false);
  const checkboxInput = modal.querySelector('.checkbox-group input[type="checkbox"]');
  assert.ok(checkboxInput?.classList.contains('mantine-Checkbox-input'), 'rule checkboxes use Mantine Checkbox');
  assert.equal(checkboxInput.classList.contains('checkbox'), false);
  const textInput = modal.querySelector('input[type="text"]');
  assert.ok(textInput?.classList.contains('mantine-TextInput-input'), 'rule text inputs use Mantine TextInput');
  assert.equal(textInput.classList.contains('input'), false);

  h.app.navigate('badwords');
  await settle();
  const textarea = h.document.querySelector('#content textarea');
  assert.ok(textarea?.classList.contains('mantine-Textarea-input'), 'multiline fields use Mantine Textarea');
  assert.equal(textarea.classList.contains('textarea'), false);
});
