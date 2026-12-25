import {
  React, fire, fixtureClockEpoch, harness, response, settle, test, textOf,
} from '../frontend-state-harness.mjs';
import assert from '../frontend-test-assert.mjs';
import {
  CASE_AUTHOR, CASE_MODERATOR, CASE_SUBJECT, banRows, bansView, builtinRecord,
  button, caseDialog, caseHistory, caseNames, caseRecord, casesView, commandFixture,
  directoryServer, iconAction, memberLabelled, nav, queuedAction,
  readFailure, visibility,
} from './shared.mjs';

const BASE_URL = 'https://fixture.test';

const parseUrl = (url) => new URL(url, BASE_URL);
const callsEnding = (calls, suffix) => calls.filter(c => parseUrl(c.url ?? c).pathname.endsWith(suffix));
const hubIds = (h) => [...h.document.querySelectorAll('#hub-nav [data-hub]')].map(n => n.dataset.hub);
const tabIds = (h) => [...h.document.querySelectorAll('#tabs [data-tab]')].map(n => n.dataset.tab);
const readCacheKeys = (session) => [...session.keys()].filter(key => key.startsWith('jmodguard.read:'));
const directoryName = (h) => h.nodes.get('#content tbody tr :is(.ban-person-name, td[colspan])').textContent;
const lastUpdated = (h) => h.nodes.get('#content').querySelector('.last-updated')?.textContent ?? null;
const setVis = async (h, state) => { visibility(h, state); await settle(); };
const resolveSettle = async (fn, ...args) => { fn(...args); await settle(); };
const initSettle = async (h) => { await h.app.init(); await settle(); };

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

function collectHubs(h) {
  return hubIds(h).map(id => {
    const hubBtn = h.document.querySelector(`#hub-nav [data-hub="${id}"]`);
    if (hubBtn.dataset.tab) return [id, hubBtn.dataset.tab];
    h.app.navigate({ command: 'analytics', config: 'rules', records: 'events', fleet: 'servers' }[id]);
    return [id, ...tabIds(h)];
  });
}

async function auditLogView(h, eventTypes = ['member_ban', 'member_kick']) {
  h.app.state.config = { enrollment_id: 'membership', event_types: eventTypes };
  await nav(h, 'events');
  return h.document.querySelector('#content');
}

// --- Owner Fleet pages: Bot servers & Server admins ---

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

// --- Cases: list, filtering, sorting, deep links, case file dialog & history ---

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
  const root = await auditLogView(h, ['member_ban', 'future_event']);
  return { h, root, details: [...root.querySelectorAll('tbody tr')].map(r => r.querySelector('.audit-details')), requests, rawFormatCount };
}

test('Audit Log Raw is only for the owner and stays unformatted until opened', async () => {
  const rows = [
    auditRow(1, 'member_ban', { reason: 'Spam', source: 'webui', audit_after_ms: 5 }),
    ...Array.from({ length: 49 }, (_, i) => auditRow(i + 2, 'future_event', { detail: 'x'.repeat(2000) })),
  ];
  const owner = await auditDetailsView(rows, { owner: true });
  const disclosures = [...owner.root.querySelectorAll('details.audit-raw')];
  const contents = () => [...owner.root.querySelectorAll('.audit-raw pre')].map(p => p.textContent);
  assert.deepEqual([disclosures.length, disclosures.some(raw => raw.open), contents().length, owner.rawFormatCount()], [50, false, 0, 0]);
  disclosures[0].open = true;
  await fire(disclosures[0], 'toggle');
  assert.deepEqual(contents(), ['{\n "reason": "Spam",\n "source": "webui",\n "audit_after_ms": 5\n}']);
  assert.ok(owner.rawFormatCount() > 0);

  const member = await auditDetailsView(rows);
  assert.equal(member.details.length, 50);
  assert.equal(member.root.querySelector('details.audit-raw'), null);
  assert.doesNotMatch(member.root.querySelector('tbody').textContent, /audit_after_ms/);
});

// --- Display-read cache, revalidation, storage/memory budgets & access isolation ---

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
