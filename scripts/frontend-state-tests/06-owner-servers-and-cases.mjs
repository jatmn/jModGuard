import {
  React,
  createIconSet,
  findNode,
  fire,
  fixtureClockEpoch,
  harness,
  mantine,
  response,
  settle,
  test,
  textOf,
} from '../frontend-state-harness.mjs';
import assert from '../frontend-test-assert.mjs';
import {
  CASE_AUTHOR,
  CASE_ID,
  CASE_MODERATOR,
  CASE_SUBJECT,
  assertShortHelp,
  banRows,
  bansView,
  builtinRecord,
  caseDialog,
  caseFixture,
  caseHistory,
  caseNames,
  caseRecord,
  casesView,
  commandFixture,
  configuredDashboard,
  directoryServer,
  flushMembers,
  iconAction,
  memberLabelled,
  memberView,
  ownerHarness,
  queuedAction,
  readFailure,
  settleMemberSearch,
  switcherGuilds,
  switcherHarness,
} from './shared.mjs';
import fs from 'node:fs';

async function runDirectoryPoll(h, delay) {
  const pending = [...h.timers].find(([, timer]) => timer.delay === delay);
  assert(pending, 'expected a queued directory receipt poll');
  h.timers.delete(pending[0]);
  h.advanceTime(pending[1].delay);
  await pending[1].fn();
  await settle();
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
    assert.equal(h.document.querySelectorAll('.sf-rail-guilds .sf-srv-btn').length, guilds.length, label);
    assert.equal(h.nodes.get('#workspace-name').textContent, guilds[0]?.name ?? 'Your servers', label);
    assert.equal(h.nodes.get('.workspace-header .server-enrollment-marker'), null, label);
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
  assert.equal(h.nodes.get('.sf-rail-guilds'), null);
  assert.ok(h.nodes.get('#owner-tools a'));
  assert.deepEqual(calls, ['/api/me']);
  h.app.navigate('servers');
  assert.equal(h.nodes.get('#workspace-name').textContent, 'Fleet & Access');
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
  assert.equal(h.document.querySelector('#workspace-name').textContent, guild.name);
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
    assert.equal(h.nodes.get('.sf-rail-guilds .sf-srv-btn').disabled, true);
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
const iconSet = createIconSet({ React, mantine });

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
    const raw = fs.readFileSync(new URL(`../../frontend/${page}`, import.meta.url), 'utf8');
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
  assert.equal(h.document.querySelector('.mantine-Modal-content').getAttribute('aria-label'), `Case ${last.slice(0, 8)}`);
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

for (const count of [0, 64]) test(`Case view shows all ${count} history entries and their actors in order with one history read`, async () => {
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
const SERVER_EVENT_TYPES = [...fs.readFileSync(new URL('../../src/types.rs', import.meta.url), 'utf8').match(/pub const EVENT_TYPES: \[&str; \d+\] = \[([^\]]*)\]/)[1].matchAll(/"([a-z_]+)"/g)].map(match => match[1]);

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
  const { h, calls, railButtons } = await switcherHarness(switcherGuilds);
  const [first, second] = switcherGuilds;
  h.location.search = `?list=cases&guild=${first.id}&sort=action&dir=asc&q=first&outcome=failed&case=${CASE_ID}`;
  const root = await casesView(h);
  const search = root.querySelector('input[type="search"]');
  assert.equal(search.value, 'first');
  search.value = 'pending first';
  await fire(search, 'input');
  assert.ok([...h.timers.values()].some(timer => timer.delay === 300));

  await fire(railButtons()[1], 'click');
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
  const read = file => fs.readFileSync(new URL(`../../frontend/${file}`, import.meta.url), 'utf8');
  // Sample data shown as-is (a pasteable spam example and a bypass-test placeholder) is not UI chrome,
  // nor are the emoji a command's React step can save (#623).
  const exclusions = {
    'spam-lists-ui.js': [/^const STOCKS_SPAM_EXAMPLE = .*$/m, /"sample text to test, e\.g\. [^"]*"/],
    'command-model.js': [/^export const REACT_EMOJI = .*$/m],
  };
  const frontendJs = fs.readdirSync(new URL('../../frontend/', import.meta.url)).filter(file => file.endsWith('.js')).sort();
  for (const file of [...frontendJs, 'index.html', 'administration/index.html']) {
    let text = read(file);
    for (const sample of exclusions[file] ?? []) {
      assert.match(text, sample, `sample exclusion still matches ${file}`);
      text = text.replace(sample, '');
    }
    const lines = text.split('\n').map((line, index) => [index + 1, line]).filter(([, line]) => glyph.test(line));
    assert.deepEqual(lines, [], `${file} uses emoji or glyph icons`);
  }
});

// #653: display reads render this tab's cached copy at once, then revalidate.
const statValue = (h, label) => [...h.nodes.get('#content').querySelectorAll('[data-testid="dashboard-stat"]')]
  .find((tile) => tile.querySelector('[data-testid="dashboard-stat-label"]').textContent.startsWith(label))
  .querySelector('[data-testid="dashboard-stat-value"]').textContent;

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
// shared map, in the color of the page or action it summarizes.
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
  ['01', 'Enable an automod rule', 'Review rules and test them in dry-run.', 'rules', 'shield', 'success'],
  ['02', 'Enable a command', 'Choose commands and moderator permissions.', 'commands', 'terminal', 'info'],
  ['03', 'Route a log channel', 'Connect event reports to Discord channels.', 'logchannels', 'hash', 'neutral'],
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
  const tiles = [...dashboard.querySelectorAll('[data-testid="dashboard-stat"]')];
  assert.equal(tiles.length, DASHBOARD_TILES.length, `${name}: every tile renders`);
  for (const [index, tile] of tiles.entries()) {
    const [label, , icon, intent] = DASHBOARD_TILES[index];
    const title = tile.querySelector('[data-testid="dashboard-stat-label"]');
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
  h.app.state.config = { ...configuredDashboard(), rules: [], commands: [], log_channels: [] };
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
    fresh.app.state.config = { ...configuredDashboard(), rules: [], commands: [], log_channels: [] };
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
    h.app.state.config = { ...configuredDashboard(), rules: [], commands: [], log_channels: [] };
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
  const tools = owner.document.querySelector('#server-rail #owner-tools');
  assertSidebarIcon(findNode(tools, n => n.localName === 'a' && n.getAttribute('href') === '/administration/index.html'), 'administration', 'Administration');
  assertSidebarIcon(findNode(tools, n => n.localName === 'button' && n.textContent === 'View as…'), 'view-as', 'View as…');
  assertSidebarIcon(owner.document.querySelector('#server-rail #logout-btn'), 'sign-out', 'Sign out');

  const preview = harness();
  preview.app.state.me.preview = true;
  preview.app.navigate('dashboard');
  assertSidebarIcon(findNode(preview.document.querySelector('#server-rail #owner-tools'), n => n.localName === 'button'), 'exit-preview', 'Exit preview');
});
