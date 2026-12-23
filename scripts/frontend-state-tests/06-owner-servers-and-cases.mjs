import {
  React, createIconSet, findNode, fire, fixtureClockEpoch, harness, mantine, openTooltip, response, settle, test, textOf,
} from '../frontend-state-harness.mjs';
import assert from '../frontend-test-assert.mjs';
import {
  CASE_AUTHOR, CASE_ID, CASE_MODERATOR, CASE_SUBJECT, assertShortHelp, banRows, bansView, builtinRecord,
  button, caseDialog, caseFixture, caseHistory, caseNames, caseRecord, caseRoles, casesView, clickButton, commandFixture,
  directoryServer, flushMembers, iconAction, memberLabelled, memberView, nav, ownerHarness, queuedAction,
  readFailure, setCaseRoles, setControl, settleMemberSearch, switcherGuilds, switcherHarness, visibility,
} from './shared.mjs';
import fs from 'node:fs';

const INSTALL_URL = 'https://discord.com/oauth2/authorize?client_id=123456789012345678&scope=bot%20applications.commands&integration_type=0&permissions=1099645922438';
const BASE_URL = 'https://fixture.test';
const iconSet = createIconSet({ React, mantine });

const parseUrl = (url) => new URL(url, BASE_URL);
const locationQuery = (h) => new URLSearchParams(h.location.search);
const callsEnding = (calls, suffix) => calls.filter(c => parseUrl(c.url ?? c).pathname.endsWith(suffix));
const hubIds = (h) => [...h.document.querySelectorAll('#hub-nav [data-hub]')].map(n => n.dataset.hub);
const tabIds = (h) => [...h.document.querySelectorAll('#tabs [data-tab]')].map(n => n.dataset.tab);
const readCacheKeys = (session) => [...session.keys()].filter(key => key.startsWith('jmodguard.read:'));
const readRefreshTimers = (h) => [...h.timers].filter(([, timer]) => timer.delay === 180000);
const listTable = (root) => root.querySelector('table:has(th[aria-sort])');
const directoryName = (h) => h.nodes.get('#content tbody tr :is(.ban-person-name, td[colspan])').textContent;
const lastUpdated = (h) => h.nodes.get('#content').querySelector('.last-updated')?.textContent ?? null;
const triggerDebounce = (h) => [...h.timers.values()].find(timer => timer.delay === 300).fn();
const setVis = async (h, state) => { visibility(h, state); await settle(); };
const resolveSettle = async (fn, ...args) => { fn(...args); await settle(); };
const initSettle = async (h) => { await h.app.init(); await settle(); };

function assertParams(params, expected, ctx = '') {
  for (const [key, value] of Object.entries(expected)) {
    const label = ctx ? `${ctx}: ${key}` : key;
    assert.equal(value === null ? params.has(key) : params.get(key), value === null ? false : value, label);
  }
}

function assertMatches(text, patterns, ctx = '') {
  for (const pattern of patterns) {
    if (typeof pattern === 'string') assert.ok(text.includes(pattern), `${ctx}${ctx ? ': ' : ''}expected "${pattern}" in "${text}"`);
    else assert.match(text, pattern, ctx || undefined);
  }
}

async function runTimer(h, delay, advanceMs = delay, message = `expected timer ${delay}ms`) {
  const pending = [...h.timers].find(([, timer]) => timer.delay === delay);
  assert.ok(pending, message);
  if (!pending[1].repeating) h.timers.delete(pending[0]);
  h.advanceTime(advanceMs);
  await pending[1].fn();
}

const runDirectoryPoll = async (h, delay) => { await runTimer(h, delay, delay, 'expected a queued directory receipt poll'); await settle(); };
const runReadRefresh = (h, advanceMs) => runTimer(h, 180000, advanceMs, 'expected an armed display refresh');

async function ownerDirectoryHarness({ servers = () => [directoryServer], onLeave, actionPath, onAction, failDirectory, installUrl, session = new Map(), confirm } = {}) {
  const calls = [];
  const h = harness(async (url, opts = {}) => {
    calls.push({ url, method: opts.method, body: opts.body ? JSON.parse(opts.body) : null, headers: opts.headers });
    if (url.endsWith('/api/owner-servers')) return failDirectory ? failDirectory(url, opts) : response({ servers: typeof servers === 'function' ? servers() : servers });
    if (url.endsWith('/leave') && onLeave) return onLeave(url, opts);
    if (actionPath && url.endsWith(actionPath) && onAction) return onAction(url, opts);
    throw new Error(`unexpected fetch ${url}`);
  }, new Map(), session, confirm);
  h.app.state.me.is_bot_owner = true;
  if (installUrl) h.app.state.me.install_url = installUrl;
  h.app.state.config = null;
  const panel = h.app.TabOwnerServers();
  await settle();
  return { h, panel, calls };
}

async function openServerDirectory(h, wait = true) {
  h.app.state.me.is_bot_owner = true;
  h.app.state.config = { enrollment_id: 'membership', rules: [] };
  h.app.navigate('servers');
  if (wait) await settle();
}

async function settingsRolesHarness({ roles = [{ role_id: '111111111111111111', level: 'dashboard' }], caseDeleteRoles = [], revision = 'r1', ttlSecs = 240, enrollmentId, holdAccessPut = false, useRenderTab = false, secondAccess, owner = false } = {}) {
  const calls = [];
  const cfg = { settings: { prefix: '!', bot_name: 'Guard' }, settings_override: {}, global_settings: { prefix: '/' }, ...(enrollmentId ? { enrollment_id: enrollmentId } : {}) };
  let revNum = 1;
  let ackPut;
  const h = harness(async (url, options) => {
    const body = options.body ? JSON.parse(options.body) : null;
    calls.push({ url, method: options.method, body, enrollment: options.headers['x-jmodguard-enrollment'] });
    if (url.endsWith('/access-roles?include_case_delete_roles=true') && options.method === 'POST') {
      return response({ roles, case_delete_roles: caseDeleteRoles, revision, ttl_secs: ttlSecs });
    }
    if (options.method === 'PUT' && /\/(access-roles|case-delete-roles)$/.test(url)) {
      revNum += 1;
      const reply = () => response({ roles: body.roles, revision: revision.startsWith('revision-') ? `revision-${revNum}` : `r${revNum}` });
      return holdAccessPut && url.endsWith('/access-roles') ? new Promise(resolve => { ackPut = () => resolve(reply()); }) : reply();
    }
    if (url.endsWith('/settings') && options.method === 'PUT') {
      const scope = url.includes('/0/') ? 'global' : 'guild';
      return response({ ok: true, config_patch: { kind: 'settings', scope, settings: { ...cfg.settings, prefix: body.prefix }, prefix_present: true, prefix: body.prefix } });
    }
    return response(cfg);
  });
  if (secondAccess) h.app.state.guilds[1].access = secondAccess;
  h.app.state.me.is_bot_owner = owner;
  h.app.state.config = cfg;
  h.app.state.tab = 'settings';
  (useRenderTab ? h.app.renderTab : h.app.tabSettings)();
  await settle();
  return {
    h, calls,
    panel: () => h.document.querySelector('.test-panel') ?? h.document,
    rows: () => [...h.document.querySelectorAll('.access-role-row')],
    values: () => [...h.document.querySelectorAll('.access-role-row')].map(row =>
      [row.querySelector('.picker-chips > li')?.getAttribute('title') ?? '', row.querySelector('select').value]),
    puts: (suffix) => calls.filter(c => c.method === 'PUT' && (!suffix || c.url.endsWith(suffix))),
    ackPut: () => ackPut,
  };
}

function collectHubs(h) {
  return hubIds(h).map(id => {
    const hubBtn = h.document.querySelector(`#hub-nav [data-hub="${id}"]`);
    if (hubBtn.dataset.tab) return [id, hubBtn.dataset.tab];
    h.app.navigate({ command: 'analytics', config: 'rules', records: 'events', fleet: 'servers' }[id]);
    return [id, ...tabIds(h)];
  });
}

function assertIconAction(button, action, label) {
  assert.ok(button, `missing ${label} action`);
  const expected = iconSet.ACTION_ICONS[action];
  const svg = button.querySelector('svg');
  assert.deepEqual(
    { actionIcon: button.classList.contains('mantine-ActionIcon-root'), ariaLabel: button.getAttribute('aria-label'), title: button.getAttribute('title'), text: button.textContent.trim(), ariaHidden: svg?.getAttribute('aria-hidden'), icon: svg?.getAttribute('data-icon'), intent: svg?.classList.contains(`icon-${expected.intent}`) },
    { actionIcon: true, ariaLabel: label, title: label, text: '', ariaHidden: 'true', icon: expected.icon, intent: true },
    label,
  );
}

function assertIconRows(root) {
  const buttons = [...root.querySelectorAll('tbody button')];
  for (const button of buttons) assert.ok(button.classList.contains('mantine-ActionIcon-root'), `text-only row action: ${button.textContent}`);
  return buttons.length;
}

function assertNavIcon(control, key, label, { checkLabel = true } = {}) {
  assert.ok(control, `missing ${label}`);
  const icons = control.querySelectorAll('svg');
  const [icon] = icons;
  assert.deepEqual(
    { label: checkLabel ? control.textContent : label, iconCount: icons.length, ariaHidden: icon?.getAttribute('aria-hidden'), navIcon: icon?.classList.contains('nav-icon'), dataIcon: icon?.getAttribute('data-icon'), intent: icon?.classList.contains(`icon-${iconSet.NAV_ICONS[key].intent}`) },
    { label, iconCount: 1, ariaHidden: 'true', navIcon: true, dataIcon: iconSet.NAV_ICONS[key].icon, intent: true },
    label,
  );
}

const openCase = async (root, id = CASE_ID) => { await fire(iconAction(root, `Open case ${id}`), 'click', {}); await settle(); };
const closeCase = (h) => fire(iconAction(caseDialog(h), 'Close case'), 'click', {});

async function caseHarness(overrides = {}, { storage = new Map(), session = new Map(), confirm, access, search } = {}) {
  const { calls, fetchImpl } = caseFixture(overrides);
  const h = harness(fetchImpl, storage, session, confirm);
  if (access) h.app.state.guilds[0].access = access;
  if (search) h.location.search = search;
  const root = await casesView(h);
  return {
    h, root, calls, fetchImpl,
    dialog: () => caseDialog(h),
    dialogText: () => textOf(caseDialog(h)),
    open: (id = CASE_ID) => openCase(root, id),
    close: () => closeCase(h),
    listQueries: () => callsEnding(calls, '/cases').map(c => parseUrl(c.url).searchParams),
  };
}

async function reauthAndRestore(h) {
  const { me, guilds } = h.app.state;
  h.app.handleAuthLoss({ status: 401 });
  await settle();
  const login = h.document.getElementById('login-link');
  login.addEventListener('click', event => event.preventDefault());
  await fire(login, 'click', { button: 0 });
  h.location.search = '';
  Object.assign(h.app.state, { me, guilds });
  h.app.restoreWorkspace();
}

async function auditLogView(h, eventTypes = ['member_ban', 'member_kick']) {
  h.app.state.config = { enrollment_id: 'membership', event_types: eventTypes };
  await nav(h, 'events');
  return h.document.querySelector('#content');
}

function pageSizeFixture(list, count = 1037) {
  return (query) => {
    const offset = Number(query.get('after')?.split(':')[1] || 0);
    const end = Math.min(count, offset + Number(query.get('limit')));
    const rows = Array.from({ length: end - offset }, (_, i) => {
      const id = offset + i + 1;
      if (list === 'events') return { id, user_id: String(id), event_type: 'member_ban', created_at: '2026-01-01T00:00:00Z' };
      return list === 'cases' ? id.toString(16).padStart(32, '0') : { id, user_id: String(id), display_name: `Member ${id}`, user_name: `User ${id}`, is_current: true };
    });
    return { [list]: rows, total: count, next_cursor: end < count ? `cursor:${end}` : null };
  };
}

async function pagedListHarness(list, view, { count = 105, storage = new Map(), search, onFetch } = {}) {
  const requests = [];
  const fixture = pageSizeFixture(list, count);
  const fetchPage = async (url, opts) => {
    const { pathname, searchParams } = parseUrl(url);
    if (!pathname.endsWith(`/${list}`)) return response({});
    requests.push({ params: searchParams, signal: opts?.signal });
    return onFetch ? onFetch(searchParams, opts, fixture) : response(fixture(searchParams));
  };
  const h = harness(fetchPage, storage);
  if (search) h.location.search = typeof search === 'function' ? search(h.app.state.guildId) : search;
  const root = await view(h);
  await settle();
  return { h, root, requests, fetchPage, table: () => listTable(root), size: () => memberLabelled(root, 'Rows per page') };
}

// --- Owner Fleet pages: Bot servers & Server admins ---

test('owner-only Fleet pages are gated to the bot owner', async () => {
  const navLabels = (h) => [...h.document.querySelectorAll('#tabs [data-tab]')].map(n => n.textContent.trim());
  const serversOwner = ownerHarness(async () => response({ servers: [] }));
  serversOwner.app.navigate('servers');
  assert.ok(navLabels(serversOwner).some(label => label.includes('Bot servers')));
  const nonOwner = harness(async () => response({ servers: [] }));
  nonOwner.app.navigate('analytics');
  assert.deepEqual({
    fleetHub: nonOwner.document.querySelector('#hub-nav [data-hub="fleet"]'),
    hasBotServers: navLabels(nonOwner).some(label => label.includes('Bot servers')),
  }, { fleetHub: null, hasBotServers: false });
  nonOwner.app.navigate('servers');
  assert.equal(nonOwner.app.state.tab, 'analytics');

  const calls = [];
  const adminsOwner = ownerHarness(async (url, options) => {
    calls.push([url, options.method]);
    return response(url.endsWith('/pending') ? { requests: [] } : { admins: [] });
  });
  await nav(adminsOwner, 'server-admins');
  assert.equal(adminsOwner.document.querySelector('#tabs [aria-current="page"]').textContent, 'Server admins');
  assert.match(adminsOwner.document.querySelector('#content').textContent, /No server admins/);
  assert.deepEqual(calls, [['/api/server-admins', 'POST'], ['/api/server-enrollments/pending', 'POST']]);

  const regular = harness(async (url) => { throw new Error(`unexpected fetch ${url}`); });
  regular.app.navigate('server-admins');
  assert.deepEqual([regular.app.state.tab, regular.document.querySelector('#tabs [data-tab="server-admins"]')], ['analytics', null]);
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
  const names = { [userId]: { display_name: 'Ada', username: null } };
  const changes = [];
  const h = ownerHarness(async (url, options) => {
    if (url === '/api/server-admins') return response({ admins, names });
    if (url === '/api/server-enrollments/pending') return response({ requests: pending, names });
    const body = JSON.parse(options.body);
    changes.push([url, options.method, body]);
    if (url.endsWith('/approve')) { pending = []; second.status = 'active'; unused.server_limit = 5; }
    else if (options.method === 'PUT') admin.server_limit = body.server_limit;
    else if (url.includes('/servers/')) admin.guilds = [second];
    else admins = [unused];
    return response(null);
  });
  const asked = [];
  h.app.confirmUi.subscribe(() => asked.push(h.app.confirmUi.getSnapshot().dialog?.message));
  await nav(h, 'server-admins');
  const content = () => h.document.querySelector('#content');
  const row = () => [...content().querySelectorAll('tbody tr')].find(n => n.textContent.includes(userId));
  const rowInput = () => row().querySelector('input');
  const submit = () => row().querySelector('[type="submit"]');
  assert.match(row().textContent, /^AAda222222222222222222.*Alpha.*Active.*Beta.*Pending approval/);
  assert.match(content().textContent, /Discord user444444444444444444No servers/);
  assert.ok(submit().disabled);
  for (const [val, disabled, msg] of [['-1', true, 'negative limit'], ['0', false, 'zero pauses requests'], ['3', false, 'positive limit']]) {
    await setControl(rowInput(), val);
    assert.equal(submit().disabled, disabled, msg);
  }
  await clickButton(content(), 'Approve');
  assert.deepEqual({ draftLimit: rowInput().value, unusedLimit: content().querySelector(`[aria-label="Enrollment limit for ${unused.user_id}"]`).value }, { draftLimit: '3', unusedLimit: '5' });
  await fire(row().querySelector('form'), 'submit');
  assert.deepEqual({ savedLimit: rowInput().value, disabled: submit().disabled }, { savedLimit: '3', disabled: true });

  await setControl(rowInput(), '04');
  admin.server_limit = 4;
  await clickButton(content(), 'Refresh');
  assert.ok(submit().disabled, 'saved limit agrees with draft');
  admin.server_limit = 5;
  await clickButton(content(), 'Refresh');
  assert.deepEqual({ updatedLimit: rowInput().value, disabled: submit().disabled }, { updatedLimit: '5', disabled: true });

  await fire(row().querySelector('[aria-label="Revoke access to Alpha"]'), 'click');
  assert.doesNotMatch(row().textContent, /Alpha/);
  await clickButton(row(), 'Revoke grant');
  assert.equal(row(), undefined);
  assert.match(content().textContent, /444444444444444444/);
  assert.deepEqual(asked.filter(Boolean), [
    `Revoke access to Alpha for Ada, Discord user ${userId}?`,
    `Revoke this server admin grant for Ada, Discord user ${userId}?`,
  ]);
  assert.deepEqual(changes, [
    [`/api/server-enrollments/${second.guild_id}/approve`, 'POST', { request_id: second.request_id }],
    [`/api/server-admins/${userId}`, 'PUT', { grant_id: grantId, server_limit: 3 }],
    [`/api/server-admins/${userId}/servers/${first.guild_id}`, 'DELETE', { grant_id: grantId, request_id: requestId }],
    [`/api/server-admins/${userId}`, 'DELETE', { grant_id: grantId }],
  ]);
});

test('Bot servers directory renders facts, leave icon, and repeat enrollment across success and failure', async () => {
  const departed = { ...directoryServer, guild_id: '333333333333333333', name: null, icon_hash: null, member_count: null, added_by: null, added_by_name: null, active: false };
  const dir = await ownerDirectoryHarness({ servers: [directoryServer, departed] });
  assertShortHelp(dir.panel, 'Bot servers');
  assertMatches(textOf(dir.panel), [/Every server the bot is in or has left, who added it and when\./, /Alpha/, /111111111111111111/, /Admin Ada222222222222222222/, /Unknown server333333333333333333/, /Departed/, /Active/]);
  assert.ok(dir.calls.every(c => c.url.endsWith('/api/owner-servers')));
  assertIconAction(iconAction(dir.panel, 'Remove'), 'leave', 'Remove');
  assert.equal(dir.panel.querySelectorAll('button[aria-label="Remove"]').length, 1, 'a departed server has nothing to remove');

  let servers = Array.from({ length: 500 }, (_, index) => ({ ...directoryServer, guild_id: String(index + 1) }));
  const enroll = await ownerDirectoryHarness({ servers: () => servers, installUrl: INSTALL_URL });
  assert.equal(enroll.panel.querySelectorAll('tbody tr').length, 500, 'the browser can find any server on the page');
  servers = [directoryServer];
  const addServer = (root) => findNode(root, n => n.localName === 'a' && n.textContent === 'Add server');
  const link = addServer(enroll.panel);
  assert.deepEqual([enroll.calls[0].method, link?.getAttribute('href'), link.target, link.relList.contains('noopener')], ['POST', INSTALL_URL, '_blank', true]);
  assert.doesNotMatch(textOf(enroll.panel), /New Server/);
  servers = [...servers, { ...directoryServer, guild_id: '333333333333333333', name: 'New Server' }];
  await fire(button(enroll.panel, 'Refresh'), 'click');
  assertMatches(textOf(enroll.panel), [/New Server/, /Alpha/]);
  assert.equal(addServer(enroll.panel)?.getAttribute('href'), INSTALL_URL);

  const failed = await ownerDirectoryHarness({ installUrl: INSTALL_URL, failDirectory: () => readFailure(503, 'directory unavailable') });
  assert.match(textOf(failed.panel), /Could not load the directory: directory unavailable/);
  assert.equal(addServer(failed.panel)?.getAttribute('href'), INSTALL_URL);
});

test('Bot servers removal requires confirmation, follows receipt, and manages request identity', async () => {
  const leaveKeys = (s) => [...s.keys()].filter(key => key.includes(':owner-leave:'));
  const job = { id: 'job-1', guild_id: '111111111111111111', actor_id: '123456789012345678', state: 'pending', outcome: null };
  const actionPath = `/api/owner-servers/${job.guild_id}/actions/${job.id}`;
  const clickRemove = (panel) => fire(iconAction(panel, 'Remove'), 'click', {});

  const declined = await ownerDirectoryHarness({ confirm: () => false });
  await clickRemove(declined.panel);
  assert.equal(callsEnding(declined.calls, '/leave').length, 0);

  let servers = [{ ...directoryServer }];
  const confirmed = await ownerDirectoryHarness({
    servers: () => servers,
    onLeave: () => { servers = [{ ...directoryServer, active: false }]; return response(job); },
    actionPath,
    onAction: () => response({ ...job, state: 'succeeded', outcome: 'left_guild' }),
  });
  await clickRemove(confirmed.panel);
  assert.equal(callsEnding(confirmed.calls, '/api/owner-servers/111111111111111111/leave').length, 1);
  await runDirectoryPoll(confirmed.h, 1000);
  assert.match(textOf(confirmed.panel), /Departed/);

  const session = new Map();
  const bodies = [];
  const enrollments = [];
  let admitted = false;
  const lostOpts = {
    session,
    onLeave: (_url, opts) => {
      bodies.push(JSON.parse(opts.body));
      enrollments.push(opts.headers['x-jmodguard-enrollment']);
      if (!admitted) { admitted = true; throw new TypeError('Failed to fetch'); }
      return response(job);
    },
    actionPath,
    onAction: () => response({ ...job, state: 'succeeded', outcome: 'left_guild' }),
  };
  await clickRemove((await ownerDirectoryHarness(lostOpts)).panel);
  assert.deepEqual([bodies.length, leaveKeys(session).length], [1, 1]);

  const reloaded = await ownerDirectoryHarness(lostOpts);
  await clickRemove(reloaded.panel);
  assert.equal(bodies.length, 2);
  assert.equal(bodies[1].request_id, bodies[0].request_id);
  assert.deepEqual(enrollments, ['enrollment-a', 'enrollment-a']);
  await runDirectoryPoll(reloaded.h, 1000);
  assert.equal(leaveKeys(session).length, 0);

  const refusedSession = new Map();
  const refusedBodies = [];
  const refused = await ownerDirectoryHarness({
    session: refusedSession,
    onLeave: (_url, opts) => {
      refusedBodies.push(JSON.parse(opts.body));
      return readFailure(409, 'Server membership changed.', 'action_enrollment_changed');
    },
  });
  await clickRemove(refused.panel);
  assert.equal(leaveKeys(refusedSession).length, 0);
  await clickRemove(refused.panel);
  assert.equal(refusedBodies.length, 2);
  assert.notEqual(refusedBodies[1].request_id, refusedBodies[0].request_id);
});

// --- Workspace access, preview profiles, Settings & Access roles ---

test('workspace access guards redirect inaccessible tabs and server links to Command Center', async () => {
  const h = harness(async () => response({}));
  h.app.state.guilds[0].access = 'dashboard';
  h.app.state.guilds[0].can_ban_members = false;
  h.app.state.config = null;
  h.app.navigate('rules');
  assert.equal(h.app.state.tab, 'analytics');
  const guildId = h.app.state.guilds[0].id;
  h.storage.set(h.app.workspaceKey(), JSON.stringify({ guildId, tab: 'settings' }));
  h.location.search = `?tab=settings&guild=${guildId}`;
  h.app.restoreWorkspace();
  assert.deepEqual([h.app.state.tab, h.location.search], ['analytics', `?tab=analytics&guild=${guildId}`]);

  const fallback = harness(async (url) => response(url.endsWith('/api/me')
    ? { user: { id: '42' }, guilds: [{ id: '20', name: 'Second', access: 'dashboard' }] }
    : { enrollment_id: 'membership', rules: [], commands: [] }));
  fallback.location.search = `?list=cases&guild=10&sort=date&case=${CASE_ID}`;
  await fallback.app.init();
  assert.deepEqual([fallback.app.state.guildId, fallback.app.state.tab, fallback.location.search], ['20', 'analytics', '?tab=analytics&guild=20']);
});

test('workspace access and preview profiles match navigation and available controls', async () => {
  const dashboard = ['analytics', 'cases', 'bans', 'members', 'actions', 'events'];
  const settings = [...dashboard, 'rules', 'badwords', 'known-spam', 'known-bad-images', 'settings', 'logchannels', 'commands', 'templates'];
  const banControls = ['ban', 'edit reason', 'unban', 'cancel ban', 'cancel unban'];
  const settingsEdits = ['custom rule', 'add words', 'add spam', 'add image', 'template save', 'log routing'];
  const previewStatus = 'Preview — changes disabled';
  const cfg = {
    enrollment_id: 'membership', settings: { prefix: '!', bot_name: 'Guard' }, global_settings: { prefix: '!' },
    rules: [], badwords: [],
    commands: [{ name: 'ping', scope: 'guild', effective: { name: 'ping', category: 'util', description: 'Ping', permission: 'everyone', enabled: true } }],
    log_channels: [{ event: 'member_join', effective: '0' }],
    templates: [{ event: 'member_join', effective: 'Welcome {user}' }],
  };
  for (const [label, access, profile, expectedStatus, expectedNav, expectedControls] of [
    ['no servers', null, null, '', [], []],
    ['missing access', undefined, null, '', [], []],
    ['unknown access', 'unrecognized', null, '', [], []],
    ['dashboard', 'dashboard', null, 'Read-only access', dashboard, []],
    ['dashboard with Ban Members', 'dashboard', null, 'Dashboard access', dashboard, banControls],
    ['settings', 'settings', null, 'Changes saved with each action', settings, ['settings save', ...settingsEdits]],
    ['Discord admin', 'manage', null, 'Changes saved with each action', settings, [...banControls, 'settings save', 'access roles', 'case removal', 'copy', 'custom command', ...settingsEdits]],
    ['manage only', 'manage', null, 'Changes saved with each action', settings, ['settings save', 'access roles', 'copy', 'custom command', ...settingsEdits]],
    ['member preview', null, 'member', previewStatus, [], []],
    ['moderator preview', 'dashboard', 'moderator', previewStatus, dashboard, []],
    ['settings preview', 'settings', 'settings', previewStatus, settings, []],
    ['administrator preview', 'manage', 'administrator', previewStatus, settings, ['access roles']],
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
      if (url.endsWith('/api/me')) return response({ user: { id: '42' }, guilds, is_bot_owner: false, preview: profile ? { profile, guild_id: '10' } : null });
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
    if (profile) { h.location.hash = '#preview=fixture-preview'; h.app.capturePreviewToken(); }
    await initSettle(h);

    const hubs = collectHubs(h);
    if (label === 'dashboard') assert.deepEqual(hubs, [['command', 'analytics'], ['records', 'events', 'bans', 'members', 'actions', 'cases']], 'read-only hub grouping');
    if (expectedNav.length) h.app.navigate('analytics');
    assert.deepEqual({
      status: h.nodes.get('#workspace-status').textContent,
      nav: hubs.flatMap(([, ...tabs]) => tabs).sort(),
      hasHubNav: Boolean(h.document.querySelector('#hub-nav')),
      railCount: h.document.querySelectorAll('.sf-rail-guilds .sf-srv-btn').length,
      name: h.nodes.get('#workspace-name').textContent,
      marker: h.nodes.get('.workspace-header .server-enrollment-marker'),
      hasLogout: Boolean(h.nodes.get('#logout-btn')),
      ownerAdmin: h.nodes.get('#owner-tools a'),
    }, {
      status: expectedStatus, nav: [...expectedNav].sort(), hasHubNav: Boolean(expectedNav.length),
      railCount: guilds.length, name: guilds[0]?.name ?? 'Your servers', marker: null, hasLogout: true, ownerAdmin: null,
    }, label);
    assert.doesNotMatch(h.document.body.textContent, /View as…|OWNER ADMINISTRATION/, label);
    if (!expectedNav.length) {
      assert.match(h.nodes.get('#content').textContent, /You don't have access to any servers using jModGuard/, label);
      assert.deepEqual([h.location.search, calls], ['', ['/api/me']], label);
    }

    const controls = [];
    const has = (sel) => h.nodes.get(sel);
    const hasBtn = (name) => Boolean(button(h.document.querySelector('#content'), name));
    const pushIf = (cond, name) => { if (cond) controls.push(name); };
    const visit = async (tab, wait = false) => { h.app.navigate(tab); if (wait) await settle(); };

    await visit('bans', true);
    for (const [cond, name] of [[hasBtn('Ban user'), 'ban'], [has('#content [aria-label="Edit reason"]'), 'edit reason'], [has('#content [aria-label^="Unban "]'), 'unban']]) pushIf(cond, name);

    await visit('actions', true);
    const cancels = [...h.document.querySelectorAll('#content [aria-label="Cancel"]')];
    for (const [kind, text] of [['ban', 'Ban?Unknown user42'], ['unban', 'Unban?Unknown user99']]) pushIf(cancels.some(c => c.closest('tr').textContent.includes(text)), `cancel ${kind}`);
    if (access === 'dashboard') assert.equal(has('#content [aria-label="Force cancel"]'), null, label);

    await visit('settings', true);
    const settingsText = h.nodes.get('#content').textContent;
    for (const [cond, name] of [[hasBtn('Save'), 'settings save'], [settingsText.includes('Web UI access by role'), 'access roles'], [hasBtn('Save case-removal roles'), 'case removal'], [hasBtn('Copy'), 'copy']]) pushIf(cond, name);
    assert.doesNotMatch(settingsText, /Global (defaults|prefix)/, label);
    if (label === 'settings') {
      assert.match(settingsText, /This server/);
      assert.doesNotMatch(settingsText, /Copy configuration|Web UI access by role|Case removal/);
      assert.equal(calls.filter(url => /access-roles|case-delete-roles/.test(url)).length, 0);
    }

    await visit('commands');
    pushIf(hasBtn('+ New custom command'), 'custom command');
    if (label === 'settings') {
      assertMatches(h.nodes.get('#content').textContent, [/ping/, /Editing commands needs Manage Server: allowed roles change who can use a command/]);
      const cmdButtons = [...h.document.querySelectorAll('#content button')].map(b => b.getAttribute('aria-label') || b.textContent);
      assert.ok(!cmdButtons.includes('Edit') && !cmdButtons.includes('+ New custom command'), cmdButtons.join(','));
    }

    for (const [tab, probe, control] of [
      ['rules', () => hasBtn('Add custom rule'), 'custom rule'], ['badwords', () => has('#content .list-add'), 'add words'],
      ['known-spam', () => hasBtn('Add sample'), 'add spam'], ['known-bad-images', () => hasBtn('Add hash'), 'add image'],
      ['templates', () => hasBtn('Save'), 'template save'], ['logchannels', () => hasBtn('Set'), 'log routing'],
    ]) { await visit(tab); pushIf(probe(), control); }
    assert.deepEqual(controls, expectedControls, label);

    if (label === 'Discord admin' || profile === 'administrator') {
      for (const tab of ['servers', 'server-admins', 'resources', 'usage', 'platform-analytics']) {
        h.app.navigate(tab);
        assert.equal(h.app.state.tab, 'analytics', label);
      }
      assert.ok(!calls.some(url => /\/api\/(owner|database-usage|platform|preview|updates)/.test(url)), label);
    }
  }
});

test('configured bot owner can open the fleet workspace without a server selection', async () => {
  const calls = [];
  const h = harness(async (url) => {
    calls.push(url);
    return response(url.endsWith('/api/me') ? { user: { id: '42' }, is_bot_owner: true, guilds: [] } : { servers: [] });
  });
  await initSettle(h);
  assert.deepEqual(
    { hubs: hubIds(h), tabs: tabIds(h), rail: h.nodes.get('.sf-rail-guilds'), ownerLink: Boolean(h.nodes.get('#owner-tools a')), calls },
    { hubs: ['command', 'fleet'], tabs: ['platform-analytics', 'resources', 'usage'], rail: null, ownerLink: true, calls: ['/api/me'] },
  );
  await nav(h, 'servers');
  assert.deepEqual(
    { name: h.nodes.get('#workspace-name').textContent, tabs: tabIds(h), calls },
    { name: 'Fleet & Access', tabs: ['servers', 'system-log-channels', 'server-admins', 'owner-deletions', 'system-admins'], calls: ['/api/me', '/api/owner-servers'] },
  );
});

test('access-role saves normalize role mentions, enforce icons, and share revisions across Settings drafts', async () => {
  const first = await settingsRolesHarness({ revision: 'revision-1', ttlSecs: 240 });
  const panel = first.panel();
  assert.equal(panel.querySelector('.access-role-row option[value="dashboard"]').textContent, 'Dashboard');
  assertMatches(panel.textContent, [
    /Discord’s Ban Members permission allows ban actions at either access level/,
    /Removing case records requires server ownership or both Manage Server and Administrator permissions\./,
    /stops working as soon as the bot sees the change, and within 4 minutes at most/,
  ]);
  assert.doesNotMatch(panel.textContent, /case removal[^.]*need Manage Server/);
  assertIconAction(iconAction(first.rows()[0], 'Remove role'), 'remove', 'Remove role');
  for (const b of panel.querySelectorAll('.access-role-row button:not(.picker-chip-remove)')) assert.ok(b.classList.contains('mantine-ActionIcon-root'));

  await fire(button(panel, 'Add role'), 'click', {});
  assert.deepEqual(first.values(), [['111111111111111111', 'dashboard'], ['', 'dashboard']]);
  await fire(button(panel, 'Save access roles'), 'click', {});
  assert.match(first.h.toast().textContent, /Choose a role in every row, or remove the empty row\./);
  // Save takes the IDs still typed in both rows' boxes.
  await setControl(first.rows()[0].querySelector('input'), '333333333333333333');
  await setControl(first.rows()[1].querySelector('input'), '<@&222222222222222222>');
  await setControl(first.rows()[1].querySelector('select'), 'settings', 'change');
  await fire(button(panel, 'Save access roles'), 'click', {});
  const puts = first.puts('/access-roles');
  assert.equal(puts.length, 1);
  assert.equal(puts[0].url, '/api/guilds/987654321098765432/access-roles');
  assert.deepEqual(puts[0].body, {
    roles: [{ role_id: '333333333333333333', level: 'dashboard' }, { role_id: '222222222222222222', level: 'settings' }],
    revision: 'revision-1',
  });

  const shared = await settingsRolesHarness({ roles: [], caseDeleteRoles: ['777'], revision: 'revision-1', ttlSecs: 30, enrollmentId: 'page-membership', secondAccess: 'settings' });
  const roleReads = shared.calls.filter(c => c.method === 'POST' && /\/(?:access-roles|case-delete-roles)(?:\?|$)/.test(c.url));
  assert.deepEqual(roleReads.map(c => [c.url, c.enrollment]), [['/api/guilds/987654321098765432/access-roles?include_case_delete_roles=true', 'page-membership']]);
  assert.ok(!shared.h.elements.filter(n => n.localName === 'option').map(n => n.textContent).includes('Second'));

  const sp = shared.panel();
  assert.equal(caseRoles(shared.h), '777');
  await setCaseRoles(shared.h, '778');
  await fire(button(sp, 'Add role'), 'click', {});
  await setControl(shared.rows()[0].querySelector('input'), '555');
  await fire(button(sp, 'Save access roles'), 'click', {});
  assert.deepEqual([caseRoles(shared.h), Object.keys(shared.h.app.currentDrafts())], ['778', ['settings:roles']]);
  await fire(button(sp, 'Save case-removal roles'), 'click', {});
  assert.deepEqual({
    revisions: shared.puts().map(c => c.body.revision),
    roles: shared.puts().map(c => c.body.roles),
    dirty: shared.h.app.isDirty(),
  }, {
    revisions: ['revision-1', 'revision-2'],
    roles: [[{ role_id: '555', level: 'dashboard' }], ['778']],
    dirty: false,
  });
});

test('Settings roles put back or typed and cleared leave nothing unsaved', async () => {
  const s = await settingsRolesHarness({ caseDeleteRoles: ['7', '8'], useRenderTab: true });
  const box = () => s.rows()[0].querySelector('input');
  await setCaseRoles(s.h, '8, <@&7>,');
  assert.equal(s.h.app.isDirty(), false);
  await setControl(box(), '55');
  assert.equal(s.h.app.isDirty(), true);
  await setControl(box(), '');
  assert.equal(s.h.app.isDirty(), false);
  // A removed row takes its typed text along, and new rows are separate.
  await setControl(box(), '55');
  await fire(button(s.panel(), 'Add role'), 'click');
  await fire(button(s.panel(), 'Add role'), 'click');
  await fire(iconAction(s.rows()[0], 'Remove role'), 'click');
  await fire(iconAction(s.rows()[0], 'Remove role'), 'click');
  assert.deepEqual([s.values(), Object.keys(s.h.app.currentDrafts())], [[['', 'dashboard']], ['settings:access-roles']]);
  // The saved role again, in the new row, with an ID still typed.
  await setControl(box(), '111111111111111111');
  await fire(box(), 'keydown', { key: 'Enter' });
  assert.equal(s.h.app.isDirty(), false);
  await fire(button(s.panel(), 'Add role'), 'click');
  await setControl(s.rows()[1].querySelector('input'), '111111111111111111');
  await fire(s.rows()[1].querySelector('input'), 'keydown', { key: 'Enter' });
  await setControl(s.rows()[1].querySelector('input'), '55');
  await fire(iconAction(s.rows()[0], 'Remove role'), 'click');
  assert.deepEqual([s.values(), box().value, s.h.app.isDirty()], [[['111111111111111111', 'dashboard']], '55', true]);
  await setControl(box(), '');
  assert.equal(s.h.app.isDirty(), false);
});

test('access-role drafts survive unrelated Settings saves and stay locked during delayed saves', async () => {
  const pickRole = async (row, id) => {
    await setControl(row.querySelector('input'), id);
    await fire(row.querySelector('input'), 'keydown', { key: 'Enter' });
  };
  // The bot owner's global prefix is its own draft group, so its save keeps the server's edits too.
  for (const [removeAll, prefix, save] of [[false, '!', 'Save'], [true, '/', 'Save global prefix']]) {
    const s = await settingsRolesHarness({ enrollmentId: 'membership', useRenderTab: true, owner: true });
    if (removeAll) {
      await fire(iconAction(s.rows()[0], 'Remove role'), 'click');
    } else {
      await pickRole(s.rows()[0], '222222222222222222');
      await setControl(s.rows()[0].querySelector('select'), 'settings', 'change');
      await fire(button(s.h.document, 'Add role'), 'click');
      await pickRole(s.rows()[1], '333333333333333333');
    }
    assert.equal(s.h.app.isDirty(), true);
    await setControl(s.h.elements.find(n => n.localName === 'input' && n.value === prefix), '?');
    await fire(button(s.h.document, save), 'click');
    assert.equal(s.puts('/settings')[0].url, `/api/guilds/${removeAll ? '0' : '987654321098765432'}/settings`);
    assert.deepEqual(s.values(),
      removeAll ? [] : [['222222222222222222', 'settings'], ['333333333333333333', 'dashboard']]);
    assert.equal(s.h.app.isDirty(), true);
    await clickButton(s.h.document, 'Save access roles');
    assert.deepEqual(s.puts('/access-roles')[0].body.roles,
      removeAll ? [] : [{ role_id: '222222222222222222', level: 'settings' }, { role_id: '333333333333333333', level: 'dashboard' }]);
    assert.equal(s.h.app.isDirty(), false);
  }

  const locked = await settingsRolesHarness({ holdAccessPut: true, useRenderTab: true });
  const role = () => locked.rows()[0].querySelector('input');
  const level = () => locked.rows()[0].querySelector('select');
  await pickRole(locked.rows()[0], '222222222222222222');
  await setControl(level(), 'settings', 'change');
  assert.equal(locked.h.app.isDirty(), true);
  await fire(button(locked.h.document, 'Save access roles'), 'click');
  try {
    assert.deepEqual({
      busy: locked.h.app.isBusy(),
      railDisabled: locked.h.nodes.get('.sf-rail-guilds .sf-srv-btn').disabled,
      roleDisabled: role().disabled,
      levelDisabled: level().disabled,
      submitted: locked.puts('/access-roles').at(-1).body.roles,
    }, { busy: true, railDisabled: true, roleDisabled: true, levelDisabled: true, submitted: [{ role_id: '222222222222222222', level: 'settings' }] });
  } finally {
    await resolveSettle(locked.ackPut());
  }
  assert.deepEqual({
    busy: locked.h.app.isBusy(), roleDisabled: role().disabled, levelDisabled: level().disabled,
    values: locked.values(), dirty: locked.h.app.isDirty(),
  }, { busy: false, roleDisabled: false, levelDisabled: false, values: [['222222222222222222', 'settings']], dirty: false });
});

test('log action cancel controls and incomplete server discovery recovery match role access', async () => {
  for (const access of ['dashboard', 'settings', 'manage']) {
    const jobs = ['pending', 'claimed', 'running', 'uncertain'].map((state, i) => ({
      ...queuedAction(state), id: `log-${i}`, action: { kind: 'set_log_channel', event: 'member_join', channel_id: '1' },
    }));
    const h = harness(async () => response(jobs));
    h.app.state.guilds[0].access = access;
    h.app.state.config = { enrollment_id: 'membership' };
    h.app.tabActions();
    await settle();
    assert.equal(h.elements.filter(n => n.localName === 'button' && /^(Force cancel|Cancel)$/.test(n.getAttribute('aria-label'))).length, access === 'dashboard' ? 0 : 4, access);
  }

  let attempts = 0;
  const guild = { id: '987654321098765432', name: 'First', access: 'settings' };
  const other = { ...guild, id: '987654321098765433', name: 'Second' };
  const failed = { check: 'role_access', guild_id: guild.id, guild_name: 'First', reason: 'discord_unavailable', retry_after: null };
  // First stays unfinished until the fourth answer; Second's access is confirmed gone in the third.
  const answers = [[], [guild, other], [], [other], [{ ...guild, access: 'dashboard' }]];
  const h = harness(async (url) => url.endsWith('/api/me')
    ? response({ user: { id: '123456789012345678' }, guilds: answers[attempts++], role_discovery_incomplete: attempts < 4, discovery_failures: attempts < 4 ? [failed] : [] })
    : response(url.endsWith('/config') ? { enrollment_id: 'membership', settings: { prefix: '!' }, rules: [], commands: [], log_channels: [], badwords: [] } : {}));
  await h.app.init();
  h.app.renderTab();
  await settle();
  assert.equal(h.app.state.me.user.id, '123456789012345678');
  assert.match(h.document.querySelector('#content').textContent, /Server discovery incomplete/);
  assert.doesNotMatch(h.document.querySelector('#content').textContent, /No servers to manage yet/);
  const retry = () => button(h.document, 'Retry server discovery');
  const incompleteBanner = () => h.document.body.textContent.includes('Some server access checks could not finish');
  await fire(retry(), 'click');
  assert.deepEqual({ attempts, guildId: h.app.state.guildId, banner: incompleteBanner(), hasRetry: Boolean(retry()) }, { attempts: 2, guildId: guild.id, banner: true, hasRetry: true });
  assert.match((await openTooltip(h.document.querySelector('[aria-label="About these server access checks"]'))).textContent, /Your roles in First: Discord did not answer\./);
  // The page checks again by itself, only while visible, and leaves the open server and its unsaved work alone.
  h.app.navigate('badwords');
  await settle();
  h.app.markDirty();
  const page = h.document.querySelector('#content').firstElementChild;
  const shown = () => ({
    attempts, servers: h.app.state.guilds.map(entry => entry.name), guildId: h.app.state.guildId, tab: h.app.state.tab,
    linked: new URLSearchParams(h.location.search).get('tab'), banner: incompleteBanner(),
  });
  const kept = { servers: ['First'], guildId: guild.id, tab: 'badwords', linked: 'badwords', banner: true };
  await setVis(h, 'hidden');
  h.advanceTime(5000);
  assert.equal(attempts, 2);
  await setVis(h, 'visible');
  assert.deepEqual(shown(), { ...kept, attempts: 3 });
  await runTimer(h, 10000);
  await settle();
  assert.deepEqual(shown(), { ...kept, attempts: 4, banner: false }, 'a removed server waits for the unsaved work, the finished warning does not');
  assert.deepEqual([h.app.isDirty(), h.document.querySelector('#content').firstElementChild === page], [true, true]);
  h.app.resetDirty();
  await runTimer(h, 20000);
  await settle();
  assert.deepEqual(shown(), { attempts: 5, servers: ['First'], guildId: guild.id, tab: 'analytics', linked: 'analytics', banner: false });
  assert.equal(retry(), null);
  await setVis(h, 'visible');
  assert.equal(attempts, 5, 'a finished discovery is not read again');
});

// --- Shared SVG icon system, row actions, and sidebar navigation ---

test('shared SVG icon map defines fixed intents and frontend files contain no emoji or glyph chrome', () => {
  for (const [label, [icon, intent]] of Object.entries({
    ban: ['hammer', 'danger'], unban: ['user-check', 'success'], remove: ['trash', 'danger'],
    edit: ['pencil', 'info'], view: ['eye', 'info'], copy: ['copy', 'neutral'], cancel: ['x-circle', 'neutral'], approve: ['check-circle', 'success'],
  })) assert.deepEqual({ ...iconSet.ACTION_ICONS[label] }, { icon, intent }, label);
  assert.doesNotMatch(iconSet.ACTION_ICONS.unban.icon, /lock/);
  for (const paths of Object.values(iconSet.ICON_PATHS)) assert.ok(!paths.includes('M7 11V7a5 5 0 0 1 9.9-1'));
  for (const [name, entry] of [...Object.entries(iconSet.ACTION_ICONS), ...Object.entries(iconSet.NAV_ICONS)]) {
    assert.ok(iconSet.ICON_PATHS[entry.icon]?.length && iconSet.ICON_INTENTS.includes(entry.intent), name);
  }
  assert.deepEqual(
    { bans: { ...iconSet.NAV_ICONS.bans }, analytics: { ...iconSet.NAV_ICONS.analytics }, members: iconSet.NAV_ICONS.members.intent, settings: iconSet.NAV_ICONS.settings.intent },
    { bans: { ...iconSet.ACTION_ICONS.ban }, analytics: { icon: 'bar-chart', intent: 'analytics' }, members: 'members', settings: 'neutral' },
  );

  const read = file => fs.readFileSync(new URL(`../../frontend/${file}`, import.meta.url), 'utf8');
  for (const page of ['app.js', 'administration.js']) {
    const raw = read(page);
    assert.match(raw, /^import \{[^}]*\bIcon\b[^}]*\} from "\.\/icons\.js";$/m, page);
    assert.doesNotMatch(raw, /ICON_PATHS|viewBox/, page);
  }

  const glyph = /[\p{Extended_Pictographic}\p{Emoji_Presentation}←-⇿∀-⋿⌀-⏿■-◿☀-➿⬀-⯿\u{1F100}-\u{1F1FF}]/u;
  for (const arrow of ['\u2190', '\u2192', '\u2197', '\u21BB', 'h("span", { "aria-hidden": "true" }, "\u2192")', '"Review protection \u2192"']) assert.ok(glyph.test(arrow), arrow);
  const exclusions = {
    'spam-lists-ui.js': [/^const STOCKS_SPAM_EXAMPLE = .*$/m, /"sample text to test, e\.g\. [^"]*"/],
    'command-model.js': [/^export const REACT_EMOJI = .*$/m],
  };
  const frontendJs = fs.readdirSync(new URL('../../frontend/', import.meta.url)).filter(f => f.endsWith('.js')).sort();
  for (const file of [...frontendJs, 'index.html', 'administration/index.html']) {
    let text = read(file);
    for (const sample of exclusions[file] ?? []) {
      assert.match(text, sample, file);
      text = text.replace(sample, '');
    }
    assert.deepEqual(text.split('\n').map((line, i) => [i + 1, line]).filter(([, line]) => glyph.test(line)), [], file);
  }
});

test('Members, Bans, and Bot actions row actions use colored icons and confirm destructive requests', async () => {
  const copied = [];
  const members = harness(async url => {
    if (url.endsWith('/member-sync')) return response({ status: 'complete' });
    if (url.includes('/members?')) return response({ members: [{ user_id: '7', display_name: 'Seven' }] });
    if (url.includes('/members/7/history')) return response({ entries: [{ kind: 'ban', case_id: 'case-one' }] });
    return response({ cases: [], history: [] });
  });
  Object.defineProperty(members.window.navigator, 'clipboard', { value: { writeText: text => copied.push(text) }, configurable: true });
  const mPanel = memberView(members);
  await flushMembers();
  assertIconAction(iconAction(mPanel, 'Copy user ID 7'), 'copy', 'Copy user ID 7');
  assertIconAction(iconAction(mPanel, 'View history'), 'view', 'View history');
  assert.equal(assertIconRows(mPanel), 2);
  await fire(iconAction(mPanel, 'View history'), 'click', {});
  await flushMembers();
  assertIconAction(iconAction(mPanel, 'Open case case-one'), 'view', 'Open case case-one');
  assert.match(textOf(mPanel), /Case case-one/);

  const data = banRows();
  data.bans[0].user_name = null;
  data.bans[0].user_display_name = null;
  data.bans.reverse();
  const job = { ...queuedAction(), action: { kind: 'unban', user_id: data.bans[2].user_id } };
  const prompts = [];
  const banCalls = [];
  const bans = harness(async (url, opts) => {
    banCalls.push({ url, opts });
    return response(url.endsWith('/unban') ? job : data);
  }, new Map(), new Map(), message => { prompts.push(message); return prompts.length === 2; });
  const bPanel = await bansView(bans);
  const [inactive, named, unnamed] = bPanel.querySelectorAll('tbody tr');
  const unban = iconAction(unnamed, 'Unban user 9007199254740993');
  assertIconAction(unban, 'unban', 'Unban user 9007199254740993');
  assertIconAction(iconAction(unnamed, 'Copy user ID 9007199254740993'), 'copy', 'Copy user ID 9007199254740993');
  assert.deepEqual([inactive.querySelector('[aria-label^="Unban"]'), assertIconRows(bPanel)], [null, 9]);
  banCalls.length = 0;
  await fire(iconAction(named, 'Unban Directory-Name (@directory-user)'), 'click');
  assert.deepEqual(prompts, ['Unban Directory-Name (@directory-user)?']);
  assert.equal(banCalls.length, 0);
  await fire(unban, 'click');
  assert.deepEqual({
    prompts, count: banCalls.length, url: banCalls[0].url, method: banCalls[0].opts.method, userId: JSON.parse(banCalls[0].opts.body).user_id,
  }, {
    prompts: ['Unban Directory-Name (@directory-user)?', 'Unban user 9007199254740993?'], count: 1,
    url: '/api/guilds/987654321098765432/unban', method: 'POST', userId: '9007199254740993',
  });

  const jobs = [
    queuedAction(), { ...queuedAction('claimed'), id: 'claimed' }, { ...queuedAction('running'), id: 'unban-run' },
    { ...queuedAction('running'), id: 'log-run', action: { kind: 'set_log_channel', event: 'member_join', channel_id: '1' } },
    { ...queuedAction('uncertain'), id: 'log-unk', action: { kind: 'set_log_channel', event: 'member_ban', channel_id: null } },
    { ...queuedAction('failed'), id: 'failed', action: { kind: 'set_log_channel', event: 'member_leave', channel_id: '1' } },
  ];
  const actCalls = [];
  let confirms = 0;
  const actions = harness(async (url, opts) => {
    if (url.endsWith('names')) return response({});
    actCalls.push([opts.method, url, opts.headers['x-jmodguard-enrollment']]);
    return response(opts.method === 'DELETE' ? { ok: true } : jobs);
  }, new Map(), new Map(), () => { confirms++; return true; });
  actions.app.state.config = { enrollment_id: 'membership' };
  const aPanel = actions.app.tabActions();
  await settle();
  const path = '/api/guilds/987654321098765432/actions';
  const read = ['POST', path, 'membership'];
  const controls = () => [...aPanel.querySelectorAll('tbody tr')].map(r => r.lastElementChild.querySelector('button'));
  assert.deepEqual({
    calls: actCalls, iconRows: assertIconRows(aPanel),
    labels: controls().map(b => b?.getAttribute('aria-label')),
  }, {
    calls: [read], iconRows: 15,
    labels: ['Cancel', 'Cancel', undefined, 'Force cancel', 'Force cancel', undefined],
  });
  assertMatches(textOf(aPanel.querySelector('.list-notes')), [/Cancel stops requests that haven't started/, /Force-cancel clears a stuck log-channel request/]);
  for (const [index, id, label] of [[0, 'job', 'Cancel'], [1, 'claimed', 'Cancel'], [3, 'log-run', 'Force cancel']]) {
    assertIconAction(controls()[index], 'cancel', label);
    actCalls.length = 0;
    await fire(controls()[index], 'click');
    assert.deepEqual({ confirms, calls: actCalls }, { confirms: label === 'Force cancel' ? 1 : 0, calls: [['DELETE', `${path}/${id}`, 'membership'], read] });
  }
  actCalls.length = 0;
  await fire(button(aPanel, 'Refresh'), 'click');
  assert.deepEqual(actCalls, [read]);
});

test('Config list, command, rule, and template actions use expected icons, confirmations, and footer buttons', async () => {
  const listCfg = () => ({
    rules: [],
    known_spam: [{ id: 1, guild_id: '987654321098765432', kind: 'url', value: 'tinyurl.com/*' }, { id: 2, guild_id: '0', kind: 'sample', value: 'global sample' }],
    badwords: [{ id: 3, guild_id: '987654321098765432', word: 'scam', valid: true }, { id: 4, guild_id: '0', word: 'global', valid: true }],
  });
  const assertRowActions = (panel, expectedCount, expectOwnerOnly) => {
    assert.equal(assertIconRows(panel), expectedCount);
    for (const b of panel.querySelectorAll('tbody button')) assertIconAction(b, 'remove', 'Remove');
    assert.equal(/Owner only/.test(textOf(panel)), expectOwnerOnly);
  };
  for (const owner of [false, true]) {
    const h = harness();
    h.app.state.me.is_bot_owner = owner;
    h.app.state.config = listCfg();
    assertRowActions(h.app.tabKnownSpam(), owner ? 2 : 1, !owner);
    h.app.state.config = listCfg();
    h.app.navigate('badwords');
    assertRowActions(h.nodes.get('#content'), owner ? 2 : 1, !owner);
  }

  const hash = 'ab'.repeat(32);
  const prompts = [];
  let finish;
  const img = harness(async (_url, options) => options.method === 'DELETE'
    ? new Promise(resolve => { finish = () => resolve(response({ ok: true })); })
    : response({ enrollment_id: 'fixture-membership', known_bad_images: [] }),
  new Map(), new Map(), message => { prompts.push(message); return true; });
  img.app.state.config = { enrollment_id: 'fixture-membership', known_bad_images: [{ hash, added_at: '2026-01-01', added_via: 'webui', actor: 'unknown' }] };
  img.app.navigate('known-bad-images');
  const remove = iconAction(img.nodes.get('#content'), 'Remove');
  assertIconAction(remove, 'remove', 'Remove');
  assert.deepEqual([assertIconRows(img.nodes.get('#content')), remove.disabled], [1, false]);
  await fire(remove, 'click', {});
  assert.deepEqual(prompts, [`Remove SHA-256 ${hash}?`]);
  assert.deepEqual({ busy: img.app.isBusy(), disabled: remove.disabled }, { busy: true, disabled: true });
  await resolveSettle(finish);
  assert.equal(img.app.isBusy(), false);

  const tpl = harness();
  tpl.app.state.config = { templates: [{ event: 'member_join', global: 'Hi {user}', guild_override: null, effective: 'Hi {user}' }] };
  const templates = tpl.app.tabTemplates();
  const buttons = [...templates.querySelectorAll('button:not(.template-var-chip)')];
  assert.ok(buttons.length > 0 && buttons.every(b => b.closest('.editor-footer')));
  assert.ok([...templates.querySelectorAll('.template-var-chip')].every(c => c.closest('.template-variables')));

  const cmds = harness();
  cmds.app.state.config = {
    settings: { prefix: '?' },
    commands: [
      { name: 'ping', scope: 'guild', effective: commandFixture('ping', { kind: 'help' }) },
      builtinRecord(commandFixture('stats', { kind: 'stats' }, { aliases: ['status'] }), { system_admin_only: true }),
    ],
  };
  cmds.app.navigate('commands');
  const cPanel = cmds.nodes.get('#content');
  const group = cPanel.querySelector('section[aria-labelledby="system-admin-commands"]');
  assertMatches(textOf(group), [/System admin only/, /\?stats, \?status/]);
  assert.equal(group.querySelector('button, input, a'), null);
  const table = cPanel.querySelector('.commands-table');
  assert.match(textOf(table), /ping/);
  assert.doesNotMatch(textOf(table), /stats|status/);
  assertIconAction(iconAction(table, 'Inspect ping'), 'view', 'Inspect ping');
  assertIconAction(iconAction(table, 'Edit'), 'edit', 'Edit');
  assert.equal(assertIconRows(table), 2);
  const editor = await cmds.app.editCommand(null);
  await fire(button(editor, '+ add step'), 'click', {});
  assertIconAction(iconAction(editor, 'Remove step 2'), 'remove', 'Remove step 2');

  const rules = harness();
  const rule = { name: 'Flood', rule_id: 'flood', description: 'Flood', effective: { enabled: true, params: {}, actions: [{ at: 1, action: 'warn' }] } };
  rules.app.state.config = { rules: [rule] };
  rules.app.navigate('rules');
  assertIconAction(iconAction(rules.nodes.get('#content'), 'Edit'), 'edit', 'Edit');
  assertIconAction(iconAction(await rules.app.editRule(rule), 'Remove action 1'), 'remove', 'Remove action 1');
});

test('sidebar hubs, reachability, navigation items, and rail controls match icons and labels', async () => {
  const labels = {
    analytics: 'Command Center', cases: 'Cases', bans: 'Bans', members: 'Members',
    actions: 'Bot actions', events: 'Audit Log', deletions: 'Deletions', rules: 'Automod Rules', badwords: 'Badwords',
    'known-spam': 'Known spam', 'known-bad-images': 'Known-bad images', settings: 'Settings',
    logchannels: 'Log Channels', commands: 'Commands', templates: 'Templates',
    servers: 'Bot servers', 'system-log-channels': 'System log channels', 'server-admins': 'Server admins',
    resources: 'Bot Resources', usage: 'Database Usage', 'platform-analytics': 'Platform analytics',
    'owner-deletions': 'Deletions (all servers)', 'system-admins': 'System admins',
  };
  const expectedHubs = [
    ['command', 'analytics', 'platform-analytics', 'resources', 'usage'],
    ['config', 'rules', 'badwords', 'known-spam', 'known-bad-images', 'commands', 'templates', 'logchannels', 'settings'],
    ['records', 'events', 'bans', 'members', 'actions', 'cases', 'deletions'],
    ['fleet', 'servers', 'system-log-channels', 'server-admins', 'owner-deletions', 'system-admins'],
  ];
  const owner = ownerHarness(async () => new Promise(() => {}));
  owner.app.state.guilds[0].can_handle_deletions = true;
  owner.app.navigate('analytics');
  assert.deepEqual(collectHubs(owner), expectedHubs);

  const seen = new Set();
  for (const [hubId, ...tabs] of expectedHubs) {
    await fire(owner.document.querySelector(`#hub-nav [data-hub="${hubId}"]`), 'click');
    assert.doesNotMatch((owner.document.querySelector('#tabs') ?? owner.document.querySelector('#hub-nav')).textContent, /[^\x20-\x7E]/);
    for (const tab of tabs) {
      const el = owner.document.querySelector(`#tabs [data-tab="${tab}"]`) ?? owner.document.querySelector(`#hub-nav [data-tab="${tab}"]`);
      seen.add(tab);
      assertNavIcon(el, tab, labels[tab], { checkLabel: Boolean(el.closest('#tabs')) });
      await fire(el, 'click');
      assert.equal(owner.app.state.tab, tab, tab);
    }
  }
  assert.deepEqual([...seen].sort(), Object.keys(labels).sort());
  owner.app.navigate('bans');
  const active = owner.document.querySelector('#tabs [aria-current="page"]');
  assert.deepEqual([active.getAttribute('data-tab'), active.querySelector('svg.nav-icon').getAttribute('data-icon'), active.querySelector('svg.nav-icon').classList.contains('icon-danger')], ['bans', 'hammer', true]);

  const tools = owner.document.querySelector('#server-rail #owner-tools');
  assertNavIcon(findNode(tools, n => n.localName === 'a' && n.getAttribute('href') === '/administration/index.html'), 'administration', 'Administration');
  assertNavIcon(button(tools, 'View as…'), 'view-as', 'View as…');
  assertNavIcon(owner.document.querySelector('#server-rail #logout-btn'), 'sign-out', 'Sign out');

  const preview = harness();
  preview.app.state.me.preview = true;
  preview.app.navigate('analytics');
  assertNavIcon(findNode(preview.document.querySelector('#server-rail #owner-tools'), n => n.localName === 'button'), 'exit-preview', 'Exit preview');
});

// --- Cases: list, filtering, sorting, deep links, case file dialog & history ---

test('Cases row actions, click-to-open, role-gated removal, and confirmation guard', async () => {
  const roleOverrides = (canDelete) => ({
    '/history': () => response({ history: [] }),
    '/evidence': () => response({ evidence: [{ id: 'evidence-1' }] }),
    '/cases': () => response({ cases: [CASE_ID], can_delete: canDelete, summaries: { [CASE_ID]: { action: 'ban' } } }),
    [`/cases/${CASE_ID}`]: (_url, opts) => opts.method === 'DELETE'
      ? response({ removed: true, cleanup_pending: false })
      : response({ id: CASE_ID, case: caseRecord(), can_delete: canDelete, names: caseNames }),
  });

  const allowed = await caseHarness(roleOverrides(true));
  assertIconAction(iconAction(allowed.root, `Open case ${CASE_ID}`), 'view', `Open case ${CASE_ID}`);
  assert.match(textOf(allowed.root), new RegExp(CASE_ID.slice(0, 8)));
  const row = allowed.root.querySelector('tbody tr');
  assert.deepEqual([assertIconRows(allowed.root), row.classList.contains('case-row')], [1, true]);
  await fire(row.querySelectorAll('td')[3], 'click', {});
  assert.ok(allowed.dialog());
  assert.equal(callsEnding(allowed.calls, `/cases/${CASE_ID}`).length, 1);
  const remove = button(allowed.dialog(), 'Remove case record');
  assert.deepEqual([remove.querySelector('svg').getAttribute('data-icon'), remove.querySelector('svg').classList.contains(`icon-${iconSet.ACTION_ICONS.remove.intent}`)], [iconSet.ACTION_ICONS.remove.icon, true]);
  assert.match(remove.getAttribute('title'), /Discord isn't changed/);
  assertIconAction(iconAction(allowed.dialog(), 'Download evidence-1'), 'download', 'Download evidence-1');
  await allowed.close();
  assert.equal(allowed.dialog(), null);
  await fire(findNode(allowed.root, n => n.textContent === 'Removed records / retry cleanup'), 'click');
  assertIconAction(iconAction(allowed.root, 'Retry cleanup'), 'retry', 'Retry cleanup');
  assert.equal(assertIconRows(allowed.root), 1);

  const limited = await caseHarness(roleOverrides(false));
  await limited.open();
  assert.deepEqual([Boolean(limited.dialog()), button(limited.dialog(), 'Remove case record')], [true, null]);

  const prompts = [];
  const promptText = 'Remove this case record? This does not undo the Discord action.';
  let allow = false;
  const guarded = await caseHarness(roleOverrides(true), { confirm: msg => { prompts.push(msg); return allow; } });
  await guarded.open();
  const dlg = guarded.dialog();
  const deletes = () => guarded.calls.filter(c => c.method === 'DELETE').map(c => c.url);
  await fire(button(dlg, 'Remove case record'), 'click');
  assert.deepEqual(deletes(), [], 'declining sends no case removal request');
  assert.deepEqual(prompts, [promptText]);
  assert.equal(guarded.dialog(), dlg, 'declining leaves the case open');
  allow = true;
  await fire(button(dlg, 'Remove case record'), 'click');
  assert.deepEqual(prompts, [promptText, promptText]);
  assert.deepEqual(deletes(), [`/api/guilds/${guarded.h.app.state.guildId}/cases/${CASE_ID}`]);
  assert.deepEqual({ dialog: guarded.dialog(), hasCaseParam: locationQuery(guarded.h).has('case') }, { dialog: null, hasCaseParam: false });
});

test('Case view opens the last row of a full page and renders required reads before evidence names', async () => {
  const ids = Array.from({ length: 50 }, (_, i) => (i + 1).toString(16).padStart(32, '0'));
  const pending = [];
  const h = harness(async (url) => {
    const u = parseUrl(url);
    if (!u.pathname.endsWith('/cases')) return new Promise(resolve => pending.push({ path: u.pathname, resolve }));
    const summary = { action: 'ban', outcome: 'succeeded', subject_id: CASE_SUBJECT, actor_id: null, occurred_at_ms: 1790000000000 };
    return response({ cases: ids, names: caseNames, summaries: Object.fromEntries(ids.map(id => [id, summary])) });
  });
  const root = await casesView(h);
  assert.equal(root.querySelectorAll('tbody tr').length, 50);
  assertMatches(textOf(root.querySelector('tbody tr')), [/Spammy@spammer/, /Not recorded/]);
  const last = ids.at(-1);
  await fire(iconAction(root, `Open case ${last}`), 'click', {});
  assert.deepEqual({
    label: h.document.querySelector('.mantine-Modal-content').getAttribute('aria-label'),
    loading: /Loading case/.test(caseDialog(h).querySelector('[role="status"]').textContent),
    busy: h.app.isBusy(),
    reads: pending.map(p => p.path.replace(`/api/guilds/${h.app.state.guildId}`, '')).filter(p => /cases|server-names/.test(p)).sort(),
  }, {
    label: `Case ${last.slice(0, 8)}`, loading: true, busy: false,
    reads: [`/cases/${last}`, `/cases/${last}/evidence`, `/cases/${last}/history`].sort(),
  });
  for (const p of pending) {
    if (p.path.endsWith('/history')) p.resolve(response({ history: caseHistory, names: { [CASE_MODERATOR]: caseNames[CASE_MODERATOR] } }));
    else p.resolve(response(p.path.endsWith('/evidence') ? { evidence: [] } : p.path.endsWith(`/cases/${last}`) ? { id: last, case: caseRecord(), can_delete: false, names: caseNames } : {}));
  }
  await settle();
  assert.equal(caseDialog(h).querySelector('[role="status"]'), null);
  assert.match(textOf(caseDialog(h)), /in channel 400/);
  await resolveSettle(pending.find(p => p.path.endsWith('/server-names')).resolve, response({ roles: [], channels: [{ id: '400', name: 'general', kind: 'text' }] }));
  const text = textOf(caseDialog(h));
  assert.equal(caseDialog(h).querySelector('[role="status"]'), null);
  assertMatches(text, [
    `Case ${last.slice(0, 8)}`, 'Ban', 'Succeeded', 'First', 'SubjectSpammy@spammer', CASE_SUBJECT,
    'ModeratorKit Mod@kit.mod', CASE_MODERATOR, 'Posted a phishing link', 'Ban recorded', 'By Kit Mod',
    'Discord action succeeded', 'Note added by Kit Mod', 'Checked the link.', 'Record corrected by Kit Mod',
    'Outcome set to Failed.', 'Reason changed to: Phishing', 'Discord refused.', 'Rule matched',
    'Invite links in 4 channels', 'Rule: Invite links in 4 channels', 'Witness', 'in #general', 'free nitro here',
  ]);
  assert.doesNotMatch(text, /[{}]|"note"|"text"/);
  assert.doesNotMatch(text, new RegExp(`author ${CASE_AUTHOR}|channel 400`));
});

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
    const names = {
      ...(actors.has(CASE_MODERATOR) ? { [CASE_MODERATOR]: caseNames[CASE_MODERATOR] } : {}),
      ...(actors.has(HISTORY_ACTOR) ? { [HISTORY_ACTOR]: { display_name: 'Second Mod', username: 'second.mod' } } : {}),
    };
    return response({ history: page, names });
  };
}

test('Case view renders history counts, unrecorded actors, automod attribution, and aborts pending history on close', async () => {
  for (const count of [0, 64]) {
    const c = await caseHarness({ '/history': storedCaseHistory(count) });
    await c.open();
    const seqs = Array.from({ length: count }, (_, i) => i + 1);
    assert.deepEqual({
      titles: Array.from(c.dialog().querySelectorAll('.case-timeline strong'), n => n.textContent),
      notes: Array.from(c.dialog().querySelectorAll('.case-note'), n => n.textContent),
      reads: callsEnding(c.calls, '/history').map(call => parseUrl(call.url).search),
    }, {
      titles: ['Ban recorded', 'Discord action succeeded', ...seqs.map(s => `Note added by ${s % 2 ? 'Kit Mod' : 'Second Mod'}`)],
      notes: seqs.map(s => `entry ${s}.`),
      reads: ['?limit=64&after=0'],
    });
  }

  const unrecorded = caseHistory.slice(0, 2).map(item => ({ ...item, entry: { ...item.entry, actor_id: null } }));
  const u = await caseHarness({ '/history': () => response({ history: unrecorded, names: {} }) });
  await u.open();
  assert.deepEqual(Array.from(u.dialog().querySelectorAll('.case-timeline strong'), n => n.textContent),
    ['Ban recorded', 'Discord action succeeded', 'Note added', 'Record corrected']);

  const pending = [];
  const stored = storedCaseHistory(64);
  const cancel = await caseHarness({ '/history': (url, { signal }) => new Promise(resolve => pending.push({ signal, resolve: () => resolve(stored(url)) })) });
  await fire(iconAction(cancel.root, `Open case ${CASE_ID}`), 'click');
  assert.deepEqual([pending.length, pending[0].signal.aborted], [1, false]);
  await cancel.close();
  assert.equal(pending[0].signal.aborted, true);
  await resolveSettle(pending[0].resolve);
  assert.deepEqual([cancel.dialog(), callsEnding(cancel.calls, '/history').length], [null, 1]);

  const OBSERVED_ID = 'f'.repeat(32);
  const summary = { action: 'ban', outcome: 'succeeded', subject_id: CASE_SUBJECT, actor_id: null, occurred_at_ms: 1790000000000 };
  const auto = await caseHarness({
    '/cases': () => response({
      cases: [CASE_ID, OBSERVED_ID], can_delete: false, names: caseNames,
      summaries: { [CASE_ID]: { ...summary, source_kind: 'application' }, [OBSERVED_ID]: { ...summary, source_kind: 'gateway_observation' } },
    }),
    [`/cases/${CASE_ID}`]: () => response({ id: CASE_ID, case: caseRecord({ actor_id: null }), can_delete: false, names: caseNames }),
    [`/cases/${OBSERVED_ID}`]: () => response({
      id: OBSERVED_ID, case: caseRecord({ actor_id: null, source: { gateway_observation: { observation_id: 'c'.repeat(32) } } }), can_delete: false, names: caseNames,
    }),
  });
  assert.deepEqual(Array.from(auto.root.querySelectorAll('tbody tr'), row => textOf(row.querySelectorAll('td')[4])), ['jModGuard automod', 'Not recorded']);
  for (const [id, expected] of [[CASE_ID, 'jModGuard automod'], [OBSERVED_ID, 'Not recorded']]) {
    await auto.open(id);
    assert.match(textOf(auto.dialog().querySelectorAll('.case-person-card')[1]), new RegExp(`^Moderator${expected}`));
  }
});

test('Case view handles required-read retries, optional channel-name skips/timeouts, stale names, and notes', async () => {
  let fail = true;
  const retry = await caseHarness({
    [`/cases/${CASE_ID}`]: () => fail ? readFailure(503, 'guild store is unavailable') : response({ id: CASE_ID, case: caseRecord(), can_delete: false, names: caseNames }),
    '/server-names': () => Promise.reject(new Error('Names unavailable')),
  });
  await retry.open();
  assert.match(retry.dialog().querySelector('[role="alert"]').textContent, /Could not load this case: guild store is unavailable/);
  assert.equal(callsEnding(retry.calls, '/server-names').length, 0);
  fail = false;
  await fire(button(retry.dialog(), 'Try again'), 'click', {});
  assert.deepEqual([retry.dialog().querySelector('[role="alert"]'), callsEnding(retry.calls, `/cases/${CASE_ID}`).length, callsEnding(retry.calls, '/server-names').length], [null, 2, 1]);
  assertMatches(retry.dialogText(), [/Posted a phishing link/, /in channel 400/]);

  let namesSignal;
  const timed = await caseHarness({
    '/server-names': (_u, { signal }) => {
      namesSignal = signal;
      return new Promise((_resolve, reject) => signal.addEventListener('abort', () => reject(signal.reason), { once: true }));
    },
  });
  await timed.open();
  assert.ok(namesSignal && !namesSignal.aborted);
  await [...timed.h.timers.values()].find(t => t.delay === 30000).fn();
  assert.deepEqual([namesSignal.aborted, timed.dialog().querySelector('[role="alert"]')], [true, null]);
  assertMatches(timed.dialogText(), [/Posted a phishing link/, /in channel 400/]);

  for (const [overrides, opts, expectedText, expectTextarea] of [
    [{ [`/cases/${CASE_ID}`]: () => response({ case: caseRecord({ evidence: { text: [] } }) }), '/evidence': () => response({ evidence: [] }) }, {}, /No private evidence was saved/, true],
    [{}, { access: 'dashboard' }, /in channel 400/, false],
  ]) {
    const c = await caseHarness(overrides, opts);
    await c.open();
    assert.match(c.dialogText(), expectedText);
    assert.deepEqual([callsEnding(c.calls, '/server-names').length, Boolean(findNode(c.dialog(), n => n.localName === 'textarea'))], [0, expectTextarea]);
  }

  const pending = [];
  const attach = await caseHarness({
    [`/cases/${CASE_ID}`]: () => response({ case: caseRecord({ evidence: { text: [] } }) }),
    '/server-names': (_u, { signal }) => new Promise(resolve => pending.push({ signal, resolve })),
  });
  const resolveNames = async (i) => { pending[i].resolve(response({ channels: [{ id: '400', name: 'general' }] })); await settle(); };
  await attach.open();
  assert.match(attach.dialogText(), /Saved attachmentsin channel 400/);
  await resolveNames(0);
  assert.match(attach.dialogText(), /Saved attachmentsin #general/);
  await attach.close();
  await attach.open();
  attach.h.app.state.config = { enrollment_id: 'new-membership' };
  await resolveNames(1);
  assert.match(attach.dialogText(), /in channel 400/);
  assert.doesNotMatch(attach.dialogText(), /in #general/);
  await attach.close();
  await attach.open();
  await attach.close();
  assert.ok(pending[2].signal.aborted);
  await resolveNames(2);
  assert.equal(attach.dialog(), null);

  const addNote = async (c, text, useEvent = true) => {
    const area = findNode(c.dialog(), n => n.localName === 'textarea');
    if (useEvent) await setControl(area, text);
    else area.value = text;
    if (useEvent) assert.equal(c.h.app.isDirty(), true);
    await fire(button(c.dialog(), 'Add note'), 'click', {});
  };

  let history = [];
  const inline = await caseHarness({
    '/history': (_u, options) => {
      if (options.method !== 'POST') return response({ history, names: { [CASE_MODERATOR]: caseNames[CASE_MODERATOR] } });
      const body = JSON.parse(options.body);
      history = [{ id: body.entry_id, sequence: '1', entry: { actor_id: CASE_MODERATOR, recorded_at_ms: 1790000100000, body: { note: { text: body.text } } } }];
      return response({ result: 'created' });
    },
  });
  await inline.open();
  assert.doesNotMatch(inline.dialogText(), /Note added/);
  await addNote(inline, 'Appeal denied.');
  const posts = inline.calls.filter(c => c.method === 'POST' && c.url.endsWith('/history'));
  assert.deepEqual({ posts: posts.length, text: JSON.parse(posts[0].body).text, dirty: inline.h.app.isDirty() }, { posts: 1, text: 'Appeal denied.', dirty: false });
  assertMatches(inline.dialogText(), [/Note added by Kit Mod/, /Appeal denied\./]);

  let posted = false;
  const noteFail = await caseHarness({
    '/history': (_u, options) => options.method === 'POST'
      ? (posted = true, response({ result: 'created' }))
      : posted ? readFailure(503, 'guild store is unavailable') : response({ history: [], names: {} }),
  });
  await noteFail.open();
  await addNote(noteFail, 'Saved anyway.', false);
  assert.match(noteFail.h.toast().textContent, /Note added\. Reopen the case/);
  assert.equal(findNode(noteFail.dialog(), n => n.localName === 'textarea').value, '');
});

test('Cases filters, sort headers, bookmarks, reauthentication, server switch, and member links', async () => {
  const f = await caseHarness({ '/members': () => response({ members: [{ user_id: CASE_MODERATOR, display_name: 'Kit Mod' }], next_cursor: null }) });
  const filters = f.root.querySelector('.list-filters');
  assert.ok(filters.hasAttribute('data-no-draft'));
  const [action, outcome] = filters.querySelectorAll('select');
  await setControl(action, 'ban', 'change');
  assertParams(f.listQueries().at(-1), { action: 'ban', after: null });
  await setControl(outcome, 'failed', 'change');
  assert.equal(f.listQueries().at(-1).get('outcome'), 'failed');
  const [subject, moderator] = filters.querySelectorAll('input[type="text"]');
  await setControl(subject, CASE_SUBJECT);
  await fire(subject, 'keydown', { key: 'Enter' });
  assert.equal(f.listQueries().at(-1).get('subject'), CASE_SUBJECT);
  await setControl(moderator, 'Kit');
  await settleMemberSearch(f.h);
  assert.equal(parseUrl(callsEnding(f.calls, '/members').at(-1).url).searchParams.get('status'), 'all');
  await fire(findNode(filters, n => n.localName === 'button' && /Kit Mod/.test(n.textContent)), 'click', {});
  assert.deepEqual([f.listQueries().at(-1).get('actor'), f.h.app.isDirty()], [CASE_MODERATOR, false]);
  await fire(button(f.root, 'Clear filters'), 'click', {});
  assertParams(f.listQueries().at(-1), { action: null, outcome: null, subject: null, actor: null });
  await fire(findNode(f.root, n => n.textContent === 'Removed records / retry cleanup'), 'click', {});
  assert.deepEqual([f.root.querySelector('.list-filters'), f.listQueries().at(-1).get('removed')], [null, 'true']);

  const s = await caseHarness();
  assertParams(s.listQueries().at(-1), { sort: 'date', dir: 'desc' });
  assert.match(s.root.querySelector('th[aria-sort="descending"]').textContent, /Newest first/);
  for (const [label, sort] of [['Case', 'case'], ['Action', 'action'], ['Outcome', 'outcome'], ['Subject', 'subject'], ['Moderator', 'actor'], ['When', 'date']]) {
    const button = [...s.root.querySelectorAll('thead button')].find(n => n.textContent === label);
    await fire(button, 'click');
    assertParams(s.listQueries().at(-1), { sort, dir: sort === 'date' ? 'desc' : 'asc', after: null });
    await fire(button, 'click');
    assert.equal(s.listQueries().at(-1).get('dir'), sort === 'date' ? 'asc' : 'desc');
  }

  const lastLink = () => parseUrl(callsEnding(linked.calls, '/cases').at(-1).url).searchParams;
  const linked = caseFixture();
  const hLink = harness(linked.fetchImpl, new Map([['jmodguard.list-page-size.cases', '100']]));
  const guild = hLink.app.state.guilds[1].id;
  hLink.location.search = `?list=cases&guild=${guild}&sort=subject&dir=desc&q=review%25&from=2026-01-02&to=2026-01-03&outcome=failed&case=${CASE_ID}`;
  await reauthAndRestore(hLink);
  const linkRoot = await casesView(hLink);
  assert.deepEqual({
    guild: hLink.app.state.guildId, tab: hLink.app.state.tab, dialog: Boolean(caseDialog(hLink)),
    caseReads: callsEnding(linked.calls, `/guilds/${guild}/cases/${CASE_ID}`).length,
    sortHeading: linkRoot.querySelector('th[aria-sort="descending"]').textContent,
    searchValue: linkRoot.querySelector('input[type="search"]').value,
  }, { guild, tab: 'cases', dialog: true, caseReads: 1, sortHeading: 'Subject', searchValue: 'review%' });
  assertParams(lastLink(), { sort: 'subject', dir: 'desc', q: 'review%', from: '2026-01-02', to: '2026-01-03', outcome: 'failed' });
  assertParams(locationQuery(hLink), { page_size: '100', case: CASE_ID });
  const caseLink = hLink.location.search;
  await closeCase(hLink);
  assert.equal(locationQuery(hLink).has('case'), false);
  await fire(linkRoot.querySelector('thead button'), 'click');
  await setControl(linkRoot.querySelector('input[type="date"]'), '2026-01-02', 'change');
  await fire(button(linkRoot, 'Clear filters'), 'click');
  assertParams(locationQuery(hLink), { sort: 'case', from: null, case: null });
  assert.ok(linked.calls.filter(c => c.url.includes('/cases?')).every(c => !parseUrl(c.url).searchParams.has('case')));
  const reopened = harness(linked.fetchImpl);
  reopened.location.search = caseLink;
  reopened.app.restoreWorkspace();
  await casesView(reopened);
  assert.ok(caseDialog(reopened));

  // Pre-debounce search survives reauthentication without issuing a premature request.
  const pendingSearch = await caseHarness({}, { search: `?list=cases&guild=987654321098765432&q=previous&outcome=failed` });
  const searchEl = pendingSearch.root.querySelector('input[type="search"]');
  assert.equal(searchEl.value, 'previous');
  await setControl(searchEl, '  pending review %  ');
  assert.equal(pendingSearch.listQueries().length, 1);
  await reauthAndRestore(pendingSearch.h);
  assert.equal(pendingSearch.listQueries().length, 1);
  assert.equal((await casesView(pendingSearch.h)).querySelector('input[type="search"]').value, 'pending review %');
  assertParams(pendingSearch.listQueries().at(-1), { q: 'pending review %', outcome: 'failed' });

  // Server switch resets filters, sort, case param, and pending debounce.
  const { h: sw, calls: swCalls, railButtons } = await switcherHarness(switcherGuilds);
  const [first, second] = switcherGuilds;
  sw.location.search = `?list=cases&guild=${first.id}&sort=action&dir=asc&q=first&outcome=failed&case=${CASE_ID}`;
  const swRoot = await casesView(sw);
  assert.equal(swRoot.querySelector('input[type="search"]').value, 'first');
  await setControl(swRoot.querySelector('input[type="search"]'), 'pending first');
  assert.ok([...sw.timers.values()].some(t => t.delay === 300));
  await fire(railButtons()[1], 'click');
  assert.equal(sw.app.state.tab, 'analytics');
  await nav(sw, 'cases');
  const req = swCalls.findLast(c => c.startsWith(`POST /api/guilds/${second.id}/cases?`));
  assert.ok(req);
  assertParams(new URLSearchParams(req.split('?')[1]), { sort: 'date', dir: 'desc', q: null, outcome: null });
  assertParams(locationQuery(sw), { list: 'cases', guild: second.id, case: null });
  assert.deepEqual([sw.document.querySelector('#content input[type="search"]').value, [...sw.timers.values()].some(t => t.delay === 300)], ['', false]);

  // Case file cross-links filter to subject/moderator cases and open Members page.
  const links = await caseHarness({ '/members': () => response({ members: [], next_cursor: null }), '/member-sync': () => response({ status: 'complete' }) });
  await links.open();
  await fire(button(links.dialog(), 'Their other cases'), 'click', {});
  assert.deepEqual([links.dialog(), links.listQueries().at(-1).get('subject'), locationQuery(links.h).has('case')], [null, CASE_SUBJECT, false]);
  assert.match(textOf(links.root.querySelector('.list-filters')), /Spammy/);
  await links.open();
  await fire(button(links.dialog(), 'Their other actions'), 'click', {});
  assertParams(links.listQueries().at(-1), { actor: CASE_MODERATOR, subject: null });
  await links.open();
  await fire(button(links.dialog(), 'Member page'), 'click', {});
  assert.deepEqual([links.h.app.state.tab, links.dialog()], ['members', null]);
  assertParams(parseUrl(callsEnding(links.calls, '/members').at(-1).url).searchParams, { q: CASE_SUBJECT, status: 'all' });
});

// --- Shared list controls & Audit Log ---

test('Shared list controls restore, debounce, sort, clear and write the list URL', async () => {
  const el = React.createElement;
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
    return el(React.Fragment, null,
      el(app.ListControls, { controls }),
      el(mantine.Table, null,
        el(mantine.Table.Thead, null, el(mantine.Table.Tr, null, ...config.columns.map(column => el(app.ListSortHeading, { key: column.key, controls, column })))),
        el(mantine.Table.Tbody, null, el(app.ListStateRow, { controls, what: 'entries', empty: 'No entries.', filtered: 'No matching entries.', colSpan: 2 }))),
    );
  });
  await settle();
  assertParams(controls.query(), { outcome: 'active', from: '2026-01-01' });
  const descending = root.querySelector('th[aria-sort="descending"] button');
  assert.deepEqual([root.querySelector('select option').textContent, descending.textContent, root.querySelector('tbody').textContent], ['Any status', 'Reason', 'No matching entries.']);
  assert.match(root.querySelector('label:has(input[type="date"])').textContent, /From \(UTC\)/);
  const down = descending.querySelector('svg path').getAttribute('d');

  const search = root.querySelector('input[type="search"]');
  await setControl(search, 'one');
  await setControl(search, 'one %');
  const pending = [...fixture.timers.values()].filter(t => t.delay === 300);
  assert.deepEqual([changes, pending.length], [0, 1]);
  await pending[0].fn();
  assert.deepEqual([changes, controls.query().get('q')], [1, 'one %']);

  await fire(root.querySelector('th[aria-sort="descending"] button'), 'click');
  const ascending = root.querySelector('th[aria-sort="ascending"] button');
  assert.equal(ascending.textContent, 'Reason');
  assert.notEqual(ascending.querySelector('svg path').getAttribute('d'), down);
  const url = parseUrl(fixture.historyUrls.at(-1));
  assertParams(url.searchParams, { q: 'one %', dir: 'asc' });
  assert.equal(url.hash, '#preview=test');

  await fire(button(root, 'Clear filters'), 'click');
  assert.deepEqual([search.value, controls.query().toString(), root.querySelector('tbody').textContent], ['', 'sort=reason&dir=asc', 'No entries.']);
});

test('Audit Log filters, sorts, bookmarks, and migrates legacy user links', async () => {
  const { h, root, requests, fetchPage } = await pagedListHarness('events', auditLogView, { count: 51 });
  const sort = (label) => findNode(root, n => n.classList.contains('list-sort') && n.firstChild.textContent === label);
  const type = memberLabelled(root, 'Event');
  const user = memberLabelled(root, 'User');
  const actor = memberLabelled(root, 'Actor');
  const search = memberLabelled(root, 'Search');
  const latest = () => requests.at(-1).params;

  assert.deepEqual({
    region: Boolean(root.querySelector('[aria-label="Filter the audit log"]')),
    events: [...type.options].map(o => o.value),
    placeholders: [user.placeholder, actor.placeholder],
    dateInputs: root.querySelectorAll('input[type="date"]').length,
    defaultSort: root.querySelector('th[aria-sort="descending"] button') === sort('Time'),
    detailsSort: sort('Details'),
  }, {
    region: true,
    events: ['', 'member_ban', 'member_kick', 'ban_reason_edit', 'command_enabled', 'server_admin_requested', 'server_admin_approved', 'server_admin_denied', 'server_enrollment_requested', 'server_enrollment_approved', 'server_enrollment_denied', 'server_enrollment_removed'],
    placeholders: ['Name or ID', 'Name or ID'], dateInputs: 2, defaultSort: true, detailsSort: null,
  });

  await fire(button(root, 'Next page'), 'click');
  await fire(sort('Actor'), 'click');
  assertParams(latest(), { after: null, sort: 'actor', dir: 'asc' });
  await fire(sort('Actor'), 'click');
  assert.equal(latest().get('dir'), 'desc');

  await fire(button(root, 'Next page'), 'click');
  const beforeDraft = requests.length;
  await setControl(user, 'spammer');
  assert.equal(requests.length, beforeDraft);
  await triggerDebounce(h);
  assertParams(latest(), { after: null, subject: 'spammer' });
  await setControl(type, 'member_ban', 'change');
  await setControl(actor, '43');
  await triggerDebounce(h);
  await setControl(search, '  phishing  ');
  await triggerDebounce(h);
  await setControl(root.querySelector('input[type="date"]'), '2026-01-02', 'change');
  const expected = { actor: '43', q: 'phishing', from: '2026-01-02', subject: 'spammer', event: 'member_ban' };
  assertParams(latest(), { ...expected, after: null, user: null });
  const link = locationQuery(h);
  assertParams(link, { ...expected, list: 'events', sort: 'actor', dir: 'desc', after: null });

  const bookmarked = harness(fetchPage);
  bookmarked.location.search = `?${link}`;
  bookmarked.app.restoreWorkspace();
  assert.equal(bookmarked.app.state.tab, 'events');
  const reopened = await auditLogView(bookmarked);
  assert.deepEqual(['User', 'Actor', 'Search', 'Event'].map(l => memberLabelled(reopened, l).value), ['spammer', '43', 'phishing', 'member_ban']);
  assertParams(latest(), { sort: 'actor', dir: 'desc' });
  await fire(button(reopened, 'Clear filters'), 'click');
  assertParams(latest(), { event: null, subject: null, user: null, actor: null, q: null, from: null, after: null });

  const old = (guild) => new URLSearchParams({ list: 'events', guild, sort: 'date', dir: 'desc', event: 'member_ban', user: '42' });
  for (const viaSession of [false, true]) {
    const session = new Map();
    const leg = harness(fetchPage, new Map(), session);
    const qs = `?${old(leg.app.state.guildId)}`;
    if (viaSession) session.set('jmodguard.list-before-login', qs); else leg.location.search = qs;
    leg.app.restoreWorkspace();
    assert.equal(leg.app.state.tab, 'events');
    const view = await auditLogView(leg);
    assert.equal(memberLabelled(view, 'User').value, '42');
    assertParams(latest(), { subject: '42', user: null, event: 'member_ban' });
    await setControl(memberLabelled(view, 'Event'), 'member_kick', 'change');
    assertParams(locationQuery(leg), { subject: '42', user: null });
    assert.equal(latest().get('subject'), '42');
  }
});

const SERVER_EVENT_TYPES = [...fs.readFileSync(new URL('../../src/types.rs', import.meta.url), 'utf8').match(/pub const EVENT_TYPES: \[&str; \d+\] = \[([^\]]*)\]/)[1].matchAll(/"([a-z_]+)"/g)].map(m => m[1]);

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

const auditRow = (id, eventType, data, extra = {}) => ({
  id, guild_id: '987654321098765432', event_type: eventType, user_id: '42', actor_id: null,
  data: JSON.stringify(data), created_at: '2026-01-02T00:00:00Z', ...extra,
});

async function auditDetailsView(rows, { owner = false, names = {} } = {}) {
  const requests = [];
  const h = harness(async (url) => {
    const { searchParams, pathname } = parseUrl(url);
    if (!pathname.endsWith('/events')) return response({});
    requests.push(searchParams);
    return response({ events: rows, names, next_cursor: null });
  });
  h.app.state.me.is_bot_owner = owner;
  const rawFormatCount = h.measureJsonPrettyPrints();
  const root = await auditLogView(h, SERVER_EVENT_TYPES);
  return { h, root, details: [...root.querySelectorAll('tbody tr')].map(r => r.querySelector('.audit-details')), requests, rawFormatCount };
}

test('Audit Log Details summarize every event type, hide internal fields, and enforce owner-only Raw JSON', async () => {
  assert.ok(SERVER_EVENT_TYPES.length >= 14);
  const types = [...new Set([...SERVER_EVENT_TYPES, ...Object.keys(AUDIT_SAMPLES)])];
  for (const type of types) assert.ok(Object.hasOwn(AUDIT_SAMPLES, type), `sample for ${type}`);
  const { details } = await auditDetailsView(types.map((t, i) => auditRow(i + 1, t, { ...AUDIT_INTERNAL, ...AUDIT_SAMPLES[t][0] })));
  assert.equal(details.length, types.length);
  types.forEach((type, i) => {
    assert.match(details[i].firstChild.textContent, AUDIT_SAMPLES[type][1], type);
    assert.doesNotMatch(details[i].textContent, /No readable summary/, type);
    assert.equal(details[i].querySelector('details, pre'), null);
    for (const [key, value] of Object.entries(AUDIT_INTERNAL)) {
      assert.equal(details[i].textContent.includes(key), false, `${type} hides ${key}`);
      if (['string', 'number', 'boolean'].includes(typeof value)) assert.equal(details[i].textContent.includes(String(value)), false, `${type} hides ${key} value`);
    }
  });
  const until = new Date(AUDIT_SAMPLES.timeout_add[0].until);
  const shown = details[types.indexOf('timeout_add')].firstChild.textContent.match(/\d+/g).map(Number);
  for (const value of [until.getMonth() + 1, until.getDate(), until.getMinutes()]) assert.ok(shown.includes(value));
  assert.ok(shown.includes(until.getHours()) || shown.includes(until.getHours() % 12 || 12));

  const actionsView = await auditDetailsView([
    auditRow(1, 'automod', { rule: 'spam', action: 'kick', reason: 'spam', evidence: {} }),
    auditRow(2, 'automod', { rule: 'spam', action: 'warn', reason: 'spam', evidence: {} }),
    auditRow(3, 'mod_action', { action: 'timeout', reason: 'appeal approved' }),
  ]);
  const summaries = actionsView.details.map(d => d.firstChild.textContent);
  assert.deepEqual(summaries, ['Automod kick action: spam · Rule: spam', 'Automod warn action: spam · Rule: spam', 'Timeout changed: appeal approved · via command']);
  for (const summary of summaries) assert.doesNotMatch(summary, /kicked|warned|timed out/i, summary);
  assert.equal(assertIconRows(actionsView.root), 3);

  const basic = harness(async () => response([{ id: 1, created_at: '2020-01-01T12:00:00Z', event_type: 'member_ban', user_id: '7', actor_id: '8', data: '{}' }]));
  await auditLogView(basic, ['member_ban']);
  assert.match(textOf(basic.nodes.get('#content')), /member_ban/);
  assert.equal(assertIconRows(basic.nodes.get('#content')), 0);

  const rows = [
    auditRow(1, 'member_ban', { reason: 'Spam', source: 'webui', audit_after_ms: 5 }),
    auditRow(2, 'future_event', { audit_after_ms: 5, detail: 'new' }),
    auditRow(3, 'member_kick', null, { data: 'not json' }),
    ...Array.from({ length: 47 }, (_, i) => auditRow(i + 4, 'future_event', { detail: 'x'.repeat(2000) })),
  ];
  const owner = await auditDetailsView(rows, { owner: true });
  const disclosures = [...owner.root.querySelectorAll('details.audit-raw')];
  const contents = () => [...owner.root.querySelectorAll('.audit-raw pre')].map(p => p.textContent);
  assert.deepEqual({
    summaries: owner.details.slice(0, 3).map(d => d.firstChild.textContent),
    rawCount: disclosures.length,
    allCollapsed: disclosures.every(r => !r.open && r.querySelector('summary').textContent === 'Raw'),
    mounted: contents().length,
    prettyPrints: owner.rawFormatCount(),
  }, {
    summaries: ['Banned: Spam · via the Web UI', 'No readable summary for this event.', 'No readable summary for this event.'],
    rawCount: 50, allCollapsed: true, mounted: 0, prettyPrints: 0,
  });
  const toggle = async (raw, open) => { raw.open = open; await fire(raw, 'toggle'); };
  for (const [idx, open, expected] of [
    [0, true, ['{\n "reason": "Spam",\n "source": "webui",\n "audit_after_ms": 5\n}']],
    [0, false, []],
    [1, true, ['{\n "audit_after_ms": 5,\n "detail": "new"\n}']],
  ]) {
    await toggle(disclosures[idx], open);
    assert.deepEqual(contents(), expected);
  }
  assert.ok(owner.rawFormatCount() > 0);

  rows.splice(0, 2, auditRow(2, 'future_event', { detail: 'updated' }), rows[0]);
  await fire(button(owner.root, 'Refresh'), 'click');
  assert.deepEqual({
    requests: owner.requests.length, firstIsSecond: owner.root.querySelector('tbody tr details.audit-raw') === disclosures[1],
    openStates: [disclosures[1].open, disclosures[0].open], contents: contents(),
  }, { requests: 2, firstIsSecond: true, openStates: [true, false], contents: ['{\n "detail": "updated"\n}'] });
  await toggle(disclosures[1], false);
  await toggle(disclosures[2], true);
  assert.deepEqual(contents(), ['not json']);

  const member = await auditDetailsView(rows);
  assert.deepEqual([member.root.querySelector('details.audit-raw'), member.details[0].textContent], [null, 'No readable summary for this event.']);
  assert.doesNotMatch(member.root.querySelector('tbody').textContent, /audit_after_ms|updated/);

  const banRow = [auditRow(1, 'member_ban', { reason: 'Spam', ban_id: 7 }, { user_id: '9007199254740993', actor_id: '77' })];
  const names = { '9007199254740993': { display_name: 'Spammy', username: 'spammer' } };
  const people = await auditDetailsView(banRow, { names });
  const [, , user, actor] = people.root.querySelectorAll('tbody tr td');
  assert.deepEqual([user.querySelector('.case-avatar').textContent, user.querySelector('.id-chip code').textContent, Boolean(user.querySelector('button[aria-label="Copy user ID 9007199254740993"]')), actor.querySelector('.id-chip code').textContent],
    ['S', '9007199254740993', true, '77']);
  assertMatches(user.textContent, [/Spammy/, /@spammer/]);
  assert.match(actor.textContent, /Unknown user/);
  await fire(user.querySelector('a[aria-label^="Filter by user Spammy"]'), 'click');
  assert.equal(people.requests.at(-1).get('subject'), '9007199254740993');
  await fire(people.root.querySelector('tbody tr td:nth-child(4) a[aria-label^="Filter by actor"]'), 'click');
  assertParams(people.requests.at(-1), { actor: '77', subject: null });

  const bans = [];
  const opened = harness(async (url) => {
    const { searchParams, pathname } = parseUrl(url);
    if (pathname.endsWith('/bans')) bans.push(searchParams);
    return response(pathname.endsWith('/events') ? { events: banRow, names, next_cursor: null } : { bans: [], moderators: [], names: {} });
  });
  const view = await auditLogView(opened);
  await fire(button(view, 'View ban'), 'click');
  assert.deepEqual([opened.app.state.tab, bans.at(-1).get('subject')], ['bans', '9007199254740993']);
  assertParams(locationQuery(opened), { list: 'bans', subject: '9007199254740993', event: null });
});

// --- Cross-list pagination, windowing, and cancellation ---

const allListViews = [['cases', casesView], ['bans', bansView], ['members', memberView], ['events', auditLogView]];
const cachedListViews = [['bans', bansView], ['events', auditLogView]];

for (const [list, view] of allListViews) {
  test(`${list} page size persists across search, sort, filters, paging and navigation`, async () => {
    const storage = new Map();
    const p = await pagedListHarness(list, view, { count: 105, storage });
    const latest = () => p.requests.at(-1).params;
    assert.deepEqual([[...p.size().options].map(o => o.textContent), latest().get('limit')], [['50', '100', '250', '500', '1000', 'All'], '50']);
    await fire(button(p.root, 'Next page'), 'click');
    assert.equal(latest().get('after'), 'cursor:50');
    await setControl(p.size(), '100', 'change');
    assert.deepEqual([latest().get('limit'), latest().get('after'), p.table().tBodies[0].rows.length, locationQuery(p.h).get('page_size')], ['100', null, 100, '100']);
    await fire(button(p.root, 'Next page'), 'click');
    assert.deepEqual([latest().get('after'), p.table().tBodies[0].rows.length, p.size().value], ['cursor:100', 5, '100']);

    await fire(p.table().querySelector('thead button'), 'click');
    assert.equal(latest().get('after'), null);
    await setControl(p.root.querySelector('input[type="date"]'), '2026-01-02', 'change');
    assert.equal(latest().get('from'), '2026-01-02');
    await setControl(p.root.querySelector('input[type="search"]'), 'fixture');
    await triggerDebounce(p.h);
    assert.equal(latest().get('q'), 'fixture');
    await fire(button(p.root, 'Clear filters'), 'click');
    assertParams(latest(), { q: null, limit: '100' });
    assert.deepEqual([locationQuery(p.h).get('page_size'), p.size().value], ['100', '100']);

    const openView = async (target) => { const r = await view(target); await settle(); return r; };
    const restored = harness(p.fetchPage, storage);
    await openView(restored);
    assert.deepEqual({ limit: latest().get('limit'), urlSize: locationQuery(restored).get('page_size') }, { limit: '100', urlSize: '100' });

    const bookmarked = harness(p.fetchPage, storage);
    bookmarked.location.search = `?list=${list}&guild=${bookmarked.app.state.guildId}&page_size=250${list !== 'cases' ? `&case=${CASE_ID}` : ''}`;
    await openView(bookmarked);
    assert.deepEqual({ limit: latest().get('limit'), hasCase: locationQuery(bookmarked).has('case') }, { limit: '250', hasCase: false });
    assert.equal(memberLabelled(await (list === 'bans' ? casesView : bansView)(restored), 'Rows per page').value, '50');
  });

  test(`${list} windows large selections, loads All in bounded cursor pages, and cancels partial loads`, async () => {
    const p = await pagedListHarness(list, view, { count: 1037, search: g => `?list=${list}&guild=${g}&page_size=500` });
    const pairs = () => p.requests.splice(0).map(r => [Number(r.params.get('limit')), r.params.get('after')]);
    const firstRowIndex = () => p.table().tBodies[0].rows[0].getAttribute('aria-rowindex');
    assert.deepEqual({ pairs: pairs(), rowCount: p.table().getAttribute('aria-rowcount'), visible: p.table().tBodies[0].rows.length },
      { pairs: [[250, null], [250, 'cursor:250']], rowCount: '501', visible: 100 });
    for (const [act, expectedPairs, expectedCount] of [
      [() => fire(button(p.root, 'Next page'), 'click'), [[250, 'cursor:500'], [250, 'cursor:750']], '501'],
      [() => setControl(p.size(), '1000', 'change'), [[250, null], [250, 'cursor:250'], [250, 'cursor:500'], [250, 'cursor:750']], '1001'],
      [() => setControl(p.size(), 'all', 'change'), [[250, null], [250, 'cursor:250'], [250, 'cursor:500'], [250, 'cursor:750'], [250, 'cursor:1000']], '1038'],
    ]) {
      await act();
      assert.deepEqual({ pairs: pairs(), rowCount: p.table().getAttribute('aria-rowcount') }, { pairs: expectedPairs, rowCount: expectedCount });
    }
    assert.match(p.root.textContent, /1,037/);
    assert.equal(button(p.root, 'Next page').disabled, true);

    if (list === 'cases') {
      const positions = [...p.table().tBodies[0].rows].map(r => Number(r.getAttribute('aria-rowindex')));
      for (let offset = 100; offset < 1037; offset += 100) {
        await fire(button(p.root, 'Next rows'), 'click');
        positions.push(...[...p.table().tBodies[0].rows].map(r => Number(r.getAttribute('aria-rowindex'))));
      }
      assert.deepEqual({ positions, nextDisabled: button(p.root, 'Next rows').getAttribute('aria-disabled'), lastWindow: p.table().tBodies[0].rows.length },
        { positions: Array.from({ length: 1037 }, (_, i) => i + 2), nextDisabled: 'true', lastWindow: 37 });
      await fire(button(p.root, 'Previous rows'), 'click');
      assert.equal(firstRowIndex(), '902');
    } else {
      assert.equal(firstRowIndex(), '2');
      await fire(button(p.root, 'Next rows'), 'click');
      assert.equal(firstRowIndex(), '102');
      await fire(button(p.root, 'Previous rows'), 'click');
      assert.equal(firstRowIndex(), '2');
    }

    let unblock;
    let pendingSignal;
    const c = await pagedListHarness(list, view, {
      count: 251,
      search: g => `?list=${list}&guild=${g}&page_size=all`,
      onFetch: (params, opts, fixture) => {
        const page = response(fixture(params));
        if (params.has('after') && !unblock) { pendingSignal = opts.signal; return new Promise(resolve => { unblock = () => resolve(page); }); }
        return page;
      },
    });
    assert.match(c.root.textContent, /250 rows loaded/);
    await fire(button(c.root, 'Cancel loading'), 'click');
    assert.equal(pendingSignal.aborted, true);
    assert.match(c.root.textContent, /Loading canceled/);
    await resolveSettle(unblock);
    assert.match(c.root.textContent, /Loading canceled/);
    assert.equal(button(c.root, 'Next page').disabled, true);
    await fire(button(c.root, 'Refresh'), 'click');
    assert.equal(c.table().tBodies[0].rows.length, 251);
  });
}

// --- Display-read cache, revalidation, storage/memory budgets & access isolation ---

function ownerCacheMock({ holdWhen } = {}) {
  const state = { reads: 0, fail: false, release: null };
  return {
    state,
    releaseAndSettle: async () => { state.release(); await settle(); },
    fetchImpl: async (url) => {
      assert.equal(url, '/api/owner-servers');
      state.reads += 1;
      if (holdWhen?.(state.reads)) await new Promise(resolve => { state.release = resolve; });
      if (state.fail) throw new Error('offline');
      return response({ servers: [{ ...directoryServer, name: String(state.reads) }] });
    },
  };
}

test('Bot servers cache revalidates on return, reload, schedule, visibility, and isolates accounts', async () => {
  const assertFresh = (target, name) => {
    assert.equal(directoryName(target), name);
    assert.match(lastUpdated(target), /^Last updated /);
  };
  const session = new Map();
  const mock = ownerCacheMock({ holdWhen: r => r > 1 });
  const h = harness(mock.fetchImpl, new Map(), session);
  await openServerDirectory(h);
  assertFresh(h, '1');
  assert.equal(readCacheKeys(session).length, 1);

  await nav(h, 'rules');
  h.app.navigate('servers');
  assert.equal(directoryName(h), '1');
  await settle();
  assert.deepEqual({ reads: mock.state.reads, status: lastUpdated(h) }, { reads: 2, status: 'Refreshing…' });
  await mock.releaseAndSettle();
  assertFresh(h, '2');

  mock.state.fail = true;
  await fire(button(h.nodes.get('#content'), 'Refresh'), 'click');
  assert.equal(mock.state.reads, 3);
  await mock.releaseAndSettle();
  assertFresh(h, '2');

  mock.state.fail = false;
  const reloaded = harness(mock.fetchImpl, new Map(), session);
  await openServerDirectory(reloaded);
  assert.deepEqual({ reads: mock.state.reads, name: directoryName(reloaded), status: lastUpdated(reloaded) }, { reads: 4, name: '2', status: 'Refreshing…' });
  await mock.releaseAndSettle();
  assert.equal(directoryName(reloaded), '4');

  const other = harness(mock.fetchImpl, new Map(), session);
  other.app.state.me = { user: { id: '223456789012345678' } };
  await openServerDirectory(other);
  assert.equal(directoryName(other), 'Loading the directory…');
  await mock.releaseAndSettle();
  assert.equal(readCacheKeys(session).length, 2);
  other.app.handleAuthLoss(new Error('not authenticated'));
  assert.deepEqual(readCacheKeys(session), []);

  const sched = ownerCacheMock({ holdWhen: r => r === 1 });
  const hSched = harness(sched.fetchImpl);
  await openServerDirectory(hSched);
  hSched.advanceTime(100);
  await sched.releaseAndSettle();
  await runReadRefresh(hSched, 180000);
  assert.equal(sched.state.reads, 2);

  const hidden = harness(sched.fetchImpl, new Map(), hSched.session);
  hidden.document.visibilityState = 'hidden';
  await openServerDirectory(hidden);
  assert.deepEqual({ name: directoryName(hidden), reads: sched.state.reads }, { name: '2', reads: 2 });
  await setVis(hidden, 'visible');
  assert.equal(sched.state.reads, 3);
  await nav(hidden, 'rules');
  assert.equal(readRefreshTimers(hidden).length, 0);

  const prevSession = new Map();
  const owner = harness(async () => response(banRows()), new Map(), prevSession);
  owner.app.state.me.is_bot_owner = true;
  await bansView(owner);
  assert.equal(readCacheKeys(prevSession).length, 1);
  const saved = [...prevSession];
  let prevReads = 0;
  let prevRelease;
  const preview = harness(async () => (++prevReads === 1 ? new Promise(resolve => { prevRelease = () => resolve(response(banRows())); }) : response(banRows())), new Map(), prevSession);
  preview.app.state.me.preview = {};
  const panel = await bansView(preview);
  assert.match(panel.querySelector('tbody').textContent, /Loading/);
  await resolveSettle(prevRelease);
  assert.match(panel.querySelector('tbody').textContent, /Test-User-1/);
  await runReadRefresh(preview, 180000);
  assert.deepEqual({ prevReads, session: [...prevSession] }, { prevReads: 2, session: saved });
});

async function memoryBudgetView() {
  const session = new Map();
  const fixture = { marker: 'Initial', extraSize: 0, hold: false, release: null };
  const h = harness(async (url) => {
    assert.match(url, /\/bans\?/);
    const { marker, extraSize } = fixture;
    if (fixture.hold) await new Promise(resolve => { fixture.release = resolve; });
    const data = banRows();
    data.bans[0].user_display_name = marker;
    return response({ ...data, details: 'x'.repeat(extraSize) });
  }, new Map(), session);
  const panel = await bansView(h);
  return {
    h, panel, session,
    table: () => panel.querySelector('tbody').textContent,
    stored: (marker) => [...session.values()].some(v => v.includes(marker)),
    setNext: (marker, extraSize) => { Object.assign(fixture, { marker, extraSize }); },
    async changeDate(day, marker = 'Test-User-1', extraSize = fixture.extraSize, hold = false) {
      Object.assign(fixture, { marker, extraSize, hold });
      await setControl(panel.querySelector('input[type="date"]'), new Date(Date.UTC(2026, 0, day)).toISOString().slice(0, 10), 'change');
    },
    async finish() { fixture.hold = false; fixture.release(); await settle(); },
  };
}

test('display cache enforces storage/memory budgets, drops unserializable copies, and yields to saves on quota', async () => {
  const assertMissRefetch = async (view, day, nextMarker, forbidden) => {
    await view.changeDate(day, nextMarker, 0, true);
    assert.doesNotMatch(view.table(), forbidden);
    assert.match(view.table(), /Loading/);
    await view.finish();
    assert.match(view.table(), new RegExp(nextMarker));
  };

  // 1. Entry cap (32 keys max across 33 distinct filter queries).
  const cap = await memoryBudgetView();
  for (let day = 1; day <= 33; day++) await cap.changeDate(day, 'Test-User-1', 0);
  assert.equal(readCacheKeys(cap.session).length, 32);

  // 2. Oversized (1.1 MiB) response renders complete, removes its superseded storage key, and is not served from memory.
  const oversized = await memoryBudgetView();
  await oversized.changeDate(1, 'Prior', 0);
  const priorKey = readCacheKeys(oversized.session).at(-1);
  oversized.setNext('Oversized', 1_100_000);
  await fire(button(oversized.panel, 'Refresh'), 'click');
  assert.match(oversized.table(), /Oversized/);
  assert.deepEqual({ priorKeyRemoved: !oversized.session.has(priorKey), stored: oversized.stored('Oversized') }, { priorKeyRemoved: true, stored: false });
  await oversized.changeDate(2, 'Other', 0);
  await assertMissRefetch(oversized, 1, 'Replacement', /Oversized/);

  // 3. Two admissible 600 KB copies exceed the 1 MiB combined budget: older evicted from storage & memory, newer stays warm.
  const evicted = await memoryBudgetView();
  await evicted.changeDate(3, 'First', 600_000);
  await evicted.changeDate(4, 'Second', 600_000);
  assert.deepEqual({ keys: readCacheKeys(evicted.session).length, firstStored: evicted.stored('First') }, { keys: 1, firstStored: false });
  await assertMissRefetch(evicted, 3, 'Refetched', /First/);
  await evicted.changeDate(4, 'Revalidated', 0, true);
  assert.match(evicted.table(), /Second/);
  assert.equal(lastUpdated(evicted.h), 'Refreshing…');
  await evicted.finish();
  assert.match(evicted.table(), /Revalidated/);

  // 4. Unserializable read renders fresh without a refresh error and drops its superseded copy.
  const unserial = await memoryBudgetView();
  await unserial.changeDate(5, 'Cached', 0);
  await unserial.changeDate(6, 'Other', 0);
  assert.equal(unserial.stored('Cached'), true);
  unserial.h.failJsonStringify(v => v?.at !== undefined && v?.data?.bans?.[0]?.user_display_name === 'Unserializable');
  await unserial.changeDate(5, 'Unserializable', 0);
  assert.match(unserial.table(), /Unserializable/);
  assert.doesNotMatch(unserial.h.document.body.textContent, /Refresh failed/);
  assert.equal(unserial.stored('Cached'), false);
  await unserial.changeDate(6, 'Elsewhere', 0);
  await assertMissRefetch(unserial, 5, 'Again', /Cached|Unserializable/);

  // 5. Real sessionStorage QuotaExceededError evicts display copies for config saves while preserving request receipts.
  let saves = 0;
  const quota = harness(async (url, opts) => {
    if (url.includes('/bans?')) return response(banRows());
    assert.match(url, /\/settings$/);
    assert.match(opts.headers['x-jmodguard-save'], /^[a-f0-9]{64}$/);
    assert.equal(opts.headers['x-jmodguard-save-lookup'], '0');
    saves++;
    return response({ ok: true });
  }, new Map(), null);
  await bansView(quota);
  const storage = quota.window.sessionStorage;
  assert.ok(storage.key(0).startsWith('jmodguard.read:'));
  const used = storage.key(0).length + storage.getItem(storage.key(0)).length;
  const receipt = 'unresolved-request-identity';
  storage.setItem(receipt, 'x'.repeat(5_000_000 - used - receipt.length));
  assert.throws(() => storage.setItem('extra', '1'), { name: 'QuotaExceededError' });
  await quota.app.api(`/api/guilds/${quota.app.state.guildId}/settings`, 'POST', { prefix: '!' });
  assert.deepEqual({ saves, remainingKeys: storage.length, remainingKey: storage.key(0) }, { saves: 1, remainingKeys: 1, remainingKey: receipt });
});

for (const [title, view, data, row] of [
  ['Bans', bansView, banRows(), /Test-User-1/],
  ['Audit log', auditLogView, pageSizeFixture('events', 1)(new URLSearchParams({ limit: '50' })), /member_ban/],
  ['Bot servers', (h) => h.app.TabOwnerServers(), { servers: [directoryServer] }, /Alpha/],
]) {
  test(`${title} preserves cached rows on transient refresh errors and drops them on access denial`, async () => {
    let fail = false;
    let release;
    const h = harness(async () => {
      if (fail === 'offline') { await new Promise(resolve => { release = resolve; }); throw new Error('offline'); }
      if (fail === 'denied') {
        const inactive = title === 'Bans';
        return readFailure(inactive ? 409 : 403, 'Access denied', inactive ? 'guild_enrollment_inactive' : undefined);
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
    await clickButton(panel, 'Refresh');
    assert.match(table(), row);
    assert.equal(status(), 'Refreshing…');
    await resolveSettle(release);
    assert.match(table(), row);
    assert.match(panel.querySelector('[role="alert"]').textContent, /Refresh failed: offline/);
    assert.match(status(), /^Last updated /);
    fail = 'denied';
    await clickButton(panel, 'Refresh');
    assert.doesNotMatch(table(), row);
    assert.match(table(), /Access denied/);
    assert.deepEqual({ status: status(), cache: readCacheKeys(h.session) }, { status: undefined, cache: [] });
  });
}

test('sign-out, enrollment changes, guild denials, rate limits, and malformed reads protect cached data', async () => {
  const assertBanCleared = (panel, session, errorRe) => {
    const tbody = panel.querySelector('tbody').textContent;
    assert.match(tbody, errorRe);
    assert.doesNotMatch(tbody, /Test-User-1/);
    if (session) assert.deepEqual(readCacheKeys(session), []);
  };

  let release;
  const hOut = harness(async (url) => url === '/logout'
    ? { json: async () => ({ return_to: '/' }) }
    : new Promise(resolve => { assert.match(url, /\/bans\?/); release = () => resolve(response(banRows())); }));
  await bansView(hOut);
  await hOut.app.logout();
  await resolveSettle(release);
  assert.deepEqual(readCacheKeys(hOut.session), []);

  let releaseLogout;
  let ownerReads = 0;
  const hPend = harness(async url => {
    if (url === '/logout') { await new Promise(resolve => { releaseLogout = resolve; }); return { json: async () => ({ return_to: '/' }) }; }
    assert.match(url, /\/owner-servers$/);
    ownerReads += 1;
    return response({ servers: [directoryServer] });
  });
  await openServerDirectory(hPend);
  assert.equal(readCacheKeys(hPend.session).length, 1);
  await fire(hPend.document.querySelector('#logout-btn'), 'click');
  hPend.advanceTime(180000);
  visibility(hPend, 'hidden');
  await setVis(hPend, 'visible');
  assert.equal(ownerReads, 1);
  await resolveSettle(releaseLogout);
  assert.deepEqual(readCacheKeys(hPend.session), []);

  const enrollSession = new Map();
  const prevEnroll = harness(async () => response(banRows()), new Map(), enrollSession);
  prevEnroll.app.state.config = { enrollment_id: 'previous' };
  await bansView(prevEnroll);
  assert.equal(readCacheKeys(enrollSession).length, 1);
  const nextEnroll = harness(async (url, opts) => {
    assert.match(url, /\/bans\?/);
    assert.equal(opts.headers['x-jmodguard-enrollment'], 'replacement');
    throw new Error('offline');
  }, new Map(), enrollSession);
  nextEnroll.app.state.config = { enrollment_id: 'replacement' };
  const enrollPanel = await bansView(nextEnroll);
  assertBanCleared(enrollPanel, null, /offline/);
  assert.equal(enrollPanel.querySelector('button[aria-label^="Unban"]'), null);

  const denialSession = new Map();
  const withMods = { ...banRows(), moderators: [{ id: '1234', name: 'Cached moderator' }] };
  const prevGuild = harness(async url => response(url.includes('/events?') ? { events: [] } : withMods), new Map(), denialSession);
  await auditLogView(prevGuild);
  await bansView(prevGuild);
  assert.equal(readCacheKeys(denialSession).length, 2);
  let deny;
  const denialPanel = await bansView(harness(async () => new Promise(resolve => { deny = resolve; }), new Map(), denialSession));
  const mod = memberLabelled(denialPanel, 'Moderator');
  assert.match(mod.textContent, /Cached moderator/);
  await resolveSettle(deny, readFailure(400, 'you cannot manage this server (needs MANAGE_GUILD permission)', 'guild_access_denied'));
  assertBanCleared(denialPanel, denialSession, /cannot manage this server/);
  assert.doesNotMatch(mod.textContent, /Cached moderator|1234/);

  let limited = false;
  const rl = harness(async () => limited ? readFailure(429, 'Discord rate limited', 'discord_rate_limited') : response(banRows()));
  const rlPanel = await bansView(rl);
  assert.match(rlPanel.querySelector('tbody').textContent, /Test-User-1/);
  limited = true;
  await fire(button(rlPanel, 'Refresh'), 'click');
  assertBanCleared(rlPanel, rl.session, /Discord rate limited/);

  let malformed = false;
  const hMal = harness(async () => response({ servers: malformed ? 'invalid' : [directoryServer] }));
  await openServerDirectory(hMal);
  const saved = [...hMal.session];
  const stamp = lastUpdated(hMal);
  malformed = true;
  await fire(button(hMal.nodes.get('#content'), 'Refresh'), 'click');
  assert.deepEqual({ name: directoryName(hMal), stamp: lastUpdated(hMal), session: [...hMal.session] }, { name: directoryServer.name, stamp, session: saved });
  assert.match(hMal.nodes.get('#content').querySelector('[role="alert"]').textContent, /invalid display response/);
  const [key] = readCacheKeys(hMal.session);
  hMal.session.set(key, JSON.stringify({ at: fixtureClockEpoch(), data: { servers: 'invalid' } }));
  const restored = harness(async () => { throw new Error('offline'); }, new Map(), hMal.session);
  await openServerDirectory(restored, false);
  assert.equal(directoryName(restored), 'Loading the directory…');
  await settle();
  assert.match(directoryName(restored), /offline/);
});

for (const [list, view] of cachedListViews) {
  test(`${list} scopes cached cursors, survives bad chunks, clamps row windows, and offers Cancel`, async () => {
    let holdFirst = false;
    let releaseFirst;
    const p1 = await pagedListHarness(list, view, {
      count: 105,
      onFetch: async (params, _opts, fixture) => {
        if (holdFirst && !params.has('after')) await new Promise(resolve => { releaseFirst = resolve; });
        return response(fixture(params));
      },
    });
    const rows = () => p1.table().tBodies[0].rows.length;
    for (const [size, expected] of [[null, 50], ['100', 100], ['all', 105]]) {
      if (size) await setControl(p1.size(), size, 'change');
      assert.equal(rows(), expected, `${list} size=${size}`);
    }
    assert.equal(readCacheKeys(p1.h.session).length, 3);
    holdFirst = true;
    await setControl(p1.size(), '50', 'change');
    assert.deepEqual({ rows: rows(), status: lastUpdated(p1.h) }, { rows: 50, status: 'Refreshing…' });
    await fire(button(p1.root, 'Next page'), 'click');
    assert.equal(p1.requests.at(-1).params.get('after'), 'cursor:50');
    await resolveSettle(releaseFirst);
    const firstRow = p1.table().tBodies[0].rows[0];
    assert.equal(list === 'events' ? firstRow.querySelector('code')?.textContent : firstRow.cells[1].textContent, '51');

    let failure;
    const p2 = await pagedListHarness(list, view, { count: 1, onFetch: (params, _opts, fixture) => failure ?? response(fixture(params)) });
    const tableText = () => p2.table().tBodies[0].textContent;
    const original = tableText();
    const saved = [...p2.h.session];
    assert.equal(readCacheKeys(p2.h.session).length, 1);
    for (const [badResponse, message] of [
      [readFailure(400, 'List request timed out. Please try again.', 'list_deadline'), /timed out/],
      [{ ok: true, text: async () => '<!doctype html><title>Web UI</title>' }, /invalid display response/],
      [response({ [list]: {} }), /invalid display response/],
    ]) {
      failure = badResponse;
      await fire(button(p2.root, 'Refresh'), 'click');
      assert.deepEqual({ table: tableText(), session: [...p2.h.session] }, { table: original, session: saved });
      assert.match(p2.root.querySelector('[role="alert"]').textContent, message);
    }

    let count = 600;
    let holdChunk = false;
    let finish;
    let canceledSignal;
    const p3 = await pagedListHarness(list, view, {
      count: 600,
      onFetch: async (params, opts) => {
        if (holdChunk && !params.has('after')) { canceledSignal = opts.signal; await new Promise(resolve => { finish = resolve; }); }
        return response(pageSizeFixture(list, count)(params));
      },
    });
    await setControl(p3.size(), 'all', 'change');
    for (let step = 0; step < 5; step++) await fire(button(p3.root, 'Next rows'), 'click');
    assert.match(p3.root.textContent, /Showing rows 501–600/);
    holdChunk = true;
    count = 500;
    const refreshP3 = () => fire(button(p3.root, 'Refresh'), 'click');
    await refreshP3();
    assert.ok(button(p3.root, 'Cancel loading'));
    await resolveSettle(finish);
    assert.match(p3.root.textContent, /Showing rows 401–500/);
    assert.equal(p3.table().tBodies[0].rows.length, 100);
    await refreshP3();
    await fire(button(p3.root, 'Cancel loading'), 'click');
    assert.equal(canceledSignal.aborted, true);
    await resolveSettle(finish);
    assert.match(p3.root.textContent, /Loading canceled/);
  });
}

// --- Bans background pagination, reason draft preservation & unload guard ---

test('automatic Bans pagination preserves active progress and pauses between hidden chunks', async () => {
  let background = false;
  const pending = [];
  const h = harness(async (url, opts) => {
    const query = parseUrl(url).searchParams;
    const payload = pageSizeFixture('bans', background ? 2551 : 5)(query);
    if (background && query.get('limit') === '250') {
      await new Promise(resolve => pending.push({ resolve, signal: opts.signal, after: query.get('after') }));
    }
    return response(payload);
  });
  const panel = await bansView(h);
  await setControl(memberLabelled(panel, 'Rows per page'), 'all', 'change');
  background = true;
  await runReadRefresh(h, 180000);
  assert.equal(pending.length, 1);
  for (let page = 0; page < 9; page += 1) {
    h.advanceTime(20000);
    await resolveSettle(pending[page].resolve);
    assert.equal(pending.length, page + 2);
  }
  const last = pending[9];
  assert.deepEqual([last.after, readRefreshTimers(h).length], ['cursor:2250', 0]);
  visibility(h, 'hidden');
  await setVis(h, 'visible');
  assert.deepEqual([last.signal.aborted, pending.length], [false, 10]);

  visibility(h, 'hidden');
  await resolveSettle(last.resolve);
  assert.equal(pending.length, 10);
  await setVis(h, 'visible');
  assert.deepEqual([pending.length, pending[10].after], [11, 'cursor:2500']);
  await resolveSettle(pending[10].resolve);
  assert.equal(listTable(panel).getAttribute('aria-rowcount'), '2552');
});

async function bansDraftHarness() {
  const requests = [];
  let count = 501;
  let failure;
  let pauseNext = false;
  let release;
  const h = harness(async (url, opts) => {
    const { pathname, searchParams } = parseUrl(url);
    requests.push({ pathname, method: opts.method, enrollment: opts.headers['x-jmodguard-enrollment'], params: searchParams, signal: opts.signal });
    if (failure) return failure;
    const payload = pageSizeFixture('bans', count)(searchParams);
    if (pauseNext) { pauseNext = false; await new Promise(resolve => { release = resolve; }); }
    return response(payload);
  }, new Map([['jmodguard.list-page-size.bans', 'all']]));
  const panel = await bansView(h);
  const rowCount = () => listTable(panel).getAttribute('aria-rowcount');
  const stamp = () => panel.querySelector('.last-updated')?.textContent;
  return {
    h, panel, requests, rowCount, stamp,
    editor: () => panel.querySelector('textarea[aria-label="jModGuard reason"]'),
    openEditor: () => fire(panel.querySelector('button[aria-label="Edit reason"]'), 'click'),
    setCount: (n) => { count = n; },
    setFailure: (f) => { failure = f; },
    refresh: async () => { await runReadRefresh(h, 180000); await settle(); },
    pauseRefresh: async (nextCount) => {
      requests.length = 0;
      if (nextCount !== undefined) count = nextCount;
      pauseNext = true;
      await runReadRefresh(h, 180000);
      await settle();
      assert.equal(requests.length, 1);
    },
    release: async () => { release(); await settle(); },
    assertSnapshotUnchanged(saved, originalStamp, expectedRows = '502') {
      assert.deepEqual({ rows: rowCount(), stamp: stamp(), session: [...h.session] }, { rows: expectedRows, stamp: originalStamp, session: saved });
    },
  };
}

test('Bans background refreshes preserve open reason drafts, bound scoped rechecks, and guard continuations', async () => {
  let unbanned = false;
  const hKeep = harness(async (url) => {
    const data = banRows();
    if (unbanned) data.bans[0].active = false;
    if (parseUrl(url).searchParams.get('status') === 'active') data.bans = data.bans.filter(r => r.active);
    return response(data);
  });
  const pKeep = await bansView(hKeep);
  await setControl(memberLabelled(pKeep, 'Status'), 'active', 'change');
  await fire(pKeep.querySelector('button[aria-label="Edit reason"]'), 'click');
  const keepEditor = () => pKeep.querySelector('textarea[aria-label="jModGuard reason"]');
  await setControl(keepEditor(), 'Unsaved reason');
  unbanned = true;
  await runReadRefresh(hKeep, 180000);
  assert.deepEqual({ value: keepEditor().value, dirty: hKeep.app.isDirty() }, { value: 'Unsaved reason', dirty: true });

  const b = await bansDraftHarness();
  assert.deepEqual({ initialReads: b.requests.splice(0).length, rows: b.rowCount() }, { initialReads: 3, rows: '502' });
  const saved = [...b.h.session];
  const originalStamp = b.stamp();
  assert.match(originalStamp, /^Last updated /);
  await b.openEditor();
  await setControl(b.editor(), 'Unsaved reason');

  b.setCount(2551);
  b.h.document.visibilityState = 'hidden';
  await b.refresh();
  assert.equal(b.requests.length, 0);
  await setVis(b.h, 'visible');
  const reads = b.requests.splice(0);
  assert.deepEqual({ count: reads.length, pathname: reads[0].pathname, method: reads[0].method, enrollment: reads[0].enrollment },
    { count: 1, pathname: `/api/guilds/${b.h.app.state.guildId}/bans`, method: 'POST', enrollment: 'membership' });
  assertParams(reads[0].params, { limit: '250', after: null });
  b.assertSnapshotUnchanged(saved, originalStamp);
  assert.equal(b.editor().value, 'Unsaved reason');

  b.setFailure(readFailure(503, 'temporarily unavailable'));
  await b.refresh();
  assert.deepEqual({ reads: b.requests.splice(0).length, draft: b.editor().value }, { reads: 1, draft: 'Unsaved reason' });
  b.assertSnapshotUnchanged(saved, originalStamp);
  assert.match(b.panel.querySelector('[role="alert"]').textContent, /Refresh failed: temporarily unavailable/);

  b.setFailure(undefined);
  b.setCount(601);
  await fire(button(b.panel, 'Refresh'), 'click');
  assert.deepEqual({ cursors: b.requests.splice(0).map(r => r.params.get('after')), rows: b.rowCount(), draft: b.editor().value },
    { cursors: [null, 'cursor:250', 'cursor:500'], rows: '602', draft: 'Unsaved reason' });
  assert.notEqual(b.stamp(), originalStamp);

  b.setFailure(readFailure(400, 'you cannot manage this server', 'guild_access_denied'));
  await b.refresh();
  assert.deepEqual({
    reads: b.requests.length, editor: b.editor(), stamp: b.stamp(),
    editBtn: b.panel.querySelector('button[aria-label="Edit reason"]'), cache: readCacheKeys(b.h.session),
  }, { reads: 1, editor: null, stamp: undefined, editBtn: null, cache: [] });
  assert.match(b.panel.querySelector('tbody').textContent, /cannot manage this server/);

  const c = await bansDraftHarness();
  const savedC = [...c.h.session];
  const stampC = c.stamp();
  assert.equal(c.rowCount(), '502');

  await c.pauseRefresh(601);
  visibility(c.h, 'hidden');
  await c.release();
  assert.equal(c.requests.length, 1);
  await c.openEditor();
  await setVis(c.h, 'visible');
  assert.deepEqual({ reads: c.requests.length, hasEditor: Boolean(c.editor()) }, { reads: 1, hasEditor: true });
  c.assertSnapshotUnchanged(savedC, stampC);

  await c.pauseRefresh();
  await fire(button(c.panel.querySelector('.ban-reason-editor'), 'Cancel'), 'click');
  await c.release();
  assert.deepEqual({ cursors: c.requests.map(r => r.params.get('after')), rows: c.rowCount() }, { cursors: [null, 'cursor:250', 'cursor:500'], rows: '602' });
  assert.notEqual(c.stamp(), stampC);

  await c.pauseRefresh(801);
  const old = c.requests[0];
  assert.equal(old.params.get('status'), null);
  await c.openEditor();
  c.setCount(501);
  await setControl(memberLabelled(c.panel, 'Status'), 'active', 'change');
  assert.equal(old.signal.aborted, true);
  await c.release();
  assert.deepEqual({ requests: c.requests.map(r => [r.params.get('status'), r.params.get('after')]), rows: c.rowCount() },
    { requests: [[null, null], ['active', null], ['active', 'cursor:250'], ['active', 'cursor:500']], rows: '502' });
});

test('a dirty template guards tab close and survives declined sign-out', async () => {
  const prompts = [];
  const requests = [];
  let allowSignOut = false;
  const h = harness(async (url, { method }) => {
    requests.push(`${method} ${url}`);
    return { json: async () => ({ return_to: '/signed-out' }) };
  }, new Map(), new Map(), message => { prompts.push(message); return allowSignOut; });
  h.app.state.config = { enrollment_id: 'membership', templates: [{ event: 'member_join', effective: 'Welcome' }] };
  await nav(h, 'templates');

  const fireUnload = () => {
    const event = new h.window.Event('beforeunload', { cancelable: true });
    h.window.dispatchEvent(event);
    return event.defaultPrevented;
  };
  assert.equal(fireUnload(), false);
  const template = () => h.document.querySelector('.template-card textarea');
  await setControl(template(), 'Unsaved welcome');
  assert.equal(fireUnload(), true);

  const guildId = h.app.state.guildId;
  const signOut = () => h.document.querySelector('#logout-btn');
  await fire(signOut(), 'click');
  assert.deepEqual({ requests, prompts, guildId: h.app.state.guildId, dirty: h.app.isDirty(), value: template().value },
    { requests: [], prompts: ['Discard unsaved changes?'], guildId, dirty: true, value: 'Unsaved welcome' });

  allowSignOut = true;
  await fire(signOut(), 'click');
  assert.deepEqual(requests, ['POST /logout']);
  assert.deepEqual({ href: h.location.href, unloadPrevented: fireUnload() }, { href: '/signed-out', unloadPrevented: false });
});
