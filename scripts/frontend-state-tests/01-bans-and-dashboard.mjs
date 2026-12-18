import {
  React,
  assertPasswordManagerHints,
  createChartHelpers,
  findNode,
  fire,
  harness,
  mantine,
  openTooltip,
  renderToStaticMarkup,
  response,
  settle,
  test,
  textOf,
} from '../frontend-state-harness.mjs';
import assert from '../frontend-test-assert.mjs';
import {
  ANALYTICS_CONFIG,
  analyticsDays,
  analyticsSummary,
  assertEnforcementScale,
  banRows,
  bansView,
  builtinRecord,
  casesView,
  commandEditorHarness,
  commandFixture,
  configuredDashboard,
  directoryServer,
  kpi,
  kpiValue,
  memberLabelled,
  memberSearchTimers,
  memberView,
  ownerHarness,
  platformPage,
  platformSnapshot,
  settingsHarness,
  settleMemberSearch,
} from './shared.mjs';
import fs from 'node:fs';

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
  assertPasswordManagerHints(h.document.querySelector('.mantine-Modal-content'), 'input[placeholder="command name"]', 'textarea');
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
  for (const status of [500, 502, 503, 504]) {
    const message = `Members request failed (${status}). Please try again.`;
    search = () => ({ ok: false, status, headers: { get: () => null }, text: async () => JSON.stringify({ error: message }) });
    await type(`member ${status}`);
    assert.equal(results(), `Couldn't search members: ${message} Paste their ID instead.`);
    assert.ok(dialog.querySelector('ul.picker-results [role="alert"]'));
  }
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

test('server setup links only missing steps, protects drafts and clears after a saved command', async () => {
  const command = commandFixture('help', { kind: 'help' }, { enabled: false });
  const config = () => ({ ...configuredDashboard(), enrollment_id: 'membership', commands: [builtinRecord({ ...command })] });
  const h = harness(async (url, options) => {
    if (url.endsWith('/commands/help') && options.method === 'PUT') command.enabled = JSON.parse(options.body).enabled;
    return response(url.endsWith('/config') ? config() : {});
  }, new Map(), new Map(), null);
  h.app.state.guilds[0].enrollment_status = 'set_up';
  h.app.state.config = config();
  h.app.navigate('dashboard');
  const guide = () => h.document.querySelector('#content :is(.getting-started, .setup-guidance)');
  assert.equal(h.document.querySelectorAll('.getting-started, .setup-guidance').length, 1);
  assert.deepEqual([...guide().querySelectorAll('.setup-link strong')].map(b => b.textContent), ['Enable a command']);
  h.app.markDirty();
  await fire(guide().querySelector('button'), 'click');
  await fire(h.nodes.get('[data-confirm-cancel]'), 'click');
  assert.equal(h.app.state.tab, 'dashboard');
  assert.ok(h.app.isDirty());
  await fire(guide().querySelector('button'), 'click');
  await fire(h.nodes.get('[data-confirm-accept]'), 'click');
  assert.equal(h.app.state.tab, 'commands');
  assert.ok(guide().classList.contains('setup-guidance'));
  assert.match(guide().textContent, /Enable a command/);
  await fire(h.nodes.get('input[aria-label="Enable /help"]'), 'change', { target: { checked: true } });
  assert.equal(command.enabled, true);
  assert.equal(guide(), null);
});

test('setup guidance follows the selected server and respects view permissions', async () => {
  const next = Promise.withResolvers();
  const h = harness(async url => url.endsWith('/config') ? next.promise : response({}));
  h.app.state.config = { ...configuredDashboard(), rules: [], log_channels: [{ effective: '0' }] };
  h.app.navigate('dashboard');
  const guide = () => h.document.querySelector('#content :is(.getting-started, .setup-guidance)');
  assert.deepEqual([...guide().querySelectorAll('.setup-link strong')].map(b => b.textContent), ['Enable an automod rule', 'Route a log channel']);
  await fire(h.document.querySelectorAll('.sf-rail-guilds button')[1], 'click');
  assert.equal(guide(), null, 'no stale guide during a server switch');
  next.resolve(response(configuredDashboard()));
  await settle();
  assert.equal(guide(), null, 'complete server');
  h.app.state.config = { ...configuredDashboard(), commands: [] };
  h.app.state.guilds[1].access = 'dashboard';
  h.app.renderTab();
  assert.equal(guide(), null, 'dashboard only');
  h.app.state.guilds[1].access = 'manage';
  h.app.state.me.preview = { profile: 'manage' };
  h.app.renderTab();
  assert.equal(guide(), null, 'preview');
});

const gettingStarted = (root) => findNode(root, n => String(n.className).split(/\s+/).includes('getting-started'));

test('dashboard hides Getting started only once every setup step has data', async () => {
  const cases = [
    ['configured server', configuredDashboard(), []],
    ['zero rules', { ...configuredDashboard(), rules: [] }, ['Enable an automod rule']],
    ['only disabled rules', { ...configuredDashboard(), rules: [{ rule_id: 'x', effective: { enabled: false, dry_run: false } }] }, ['Enable an automod rule']],
    ['no enabled command', { ...configuredDashboard(), commands: [{ name: 'ban', effective: { enabled: false } }] }, ['Enable a command']],
    ['only cleared log channels', { ...configuredDashboard(), log_channels: [{ event: 'message_delete', effective: '0' }, { event: 'member_join', effective: null }] }, ['Route a log channel']],
    ['missing collections', { settings: { prefix: '!', bot_name: '' } }, ['Enable an automod rule', 'Enable a command', 'Route a log channel']],
    ['partial records', { ...configuredDashboard(), rules: [{ rule_id: 'x' }], commands: [{ name: 'ban', effective: null }] }, ['Enable an automod rule', 'Enable a command']],
  ];
  for (const [name, config, steps] of cases) {
    const { app } = harness(async () => response({ events: 1, warns: 0, bans: 0, cases: 0 }));
    app.state.config = config;
    const dashboard = app.tabDashboard();
    await settle();
    assert.equal(Boolean(gettingStarted(dashboard)), steps.length > 0, name);
    assert.deepEqual([...dashboard.querySelectorAll('.setup-link strong')].map(link => link.textContent), steps, name);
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
  assert.equal(h.document.querySelector('.getting-started, .setup-guidance'), null, 'no setup guide while loading');
});

test('dashboard shows the configured and measured stats in one compact grid', async () => {
  const { app } = harness(async () => response({ events: 7, warns: 2, bans: 1, cases: 4 }));
  app.state.config = configuredDashboard();
  const dashboard = app.tabDashboard();
  await settle();
  const grids = Array.from(dashboard.querySelectorAll('[data-testid="dashboard-stats"]'));
  assert.equal(grids.length, 1, 'one stat grid');
  const tiles = Array.from(grids[0].querySelectorAll('[data-testid="dashboard-stat"]'));
  const value = (label) => tiles
    .find((n) => n.querySelector('[data-testid="dashboard-stat-label"]').textContent.startsWith(label))
    ?.querySelector('[data-testid="dashboard-stat-value"]').textContent;
  const expected = [
    ['Rules enabled', '1 / 2'], ['Rules in dry-run', '1'], ['Commands enabled', '1 / 2'], ['Log channels', '1'],
    ['Moderation records', '7'], ['Warns', '2'], ['Bans', '1'], ['Cases', '4'],
    ['Prefix', '!'], ['Bot nickname', 'Guard'], ['Badword patterns', '3'],
  ];
  assert.equal(value('Routine chat collection'), undefined);
  assert.equal(tiles.length, expected.length, 'no stat dropped or duplicated');
  for (const [label, shown] of expected) assert.equal(value(label), shown, label);
  const header = dashboard.querySelector('.page-header');
  assert.ok(Boolean(header), 'expected a page header');
  assert.equal(header.querySelectorAll('h2').length, 1);
  assert.equal(header.querySelector('h2').textContent, 'Command Center');
  assert.equal(Boolean(header.querySelector('p')), false, 'the header carries no paragraph copy');
  assert.match(header.querySelector('.page-header-detail').textContent, /First/);
  assert.deepEqual(Array.from(header.querySelectorAll('button')).map((b) => b.textContent), ['Review protection', 'View audit log']);
  for (const button of header.querySelectorAll('button')) {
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
    const tile = [...dashboard.querySelectorAll('[data-testid="dashboard-stat"]')]
      .find((stat) => stat.querySelector('[data-testid="dashboard-stat-label"]').textContent === 'Bot nickname');
    assert.ok(tile, 'dashboard includes the bot nickname tile');
    assert.equal(tile.querySelector('[data-testid="dashboard-stat-value"]').textContent, expected);
  }
});

test('dashboard count explainer is an accessible, keyboard-reachable tooltip', async () => {
  const { app, document } = harness(async () => response({ events: 7, warns: 2, bans: 1, cases: 4 }));
  app.state.config = configuredDashboard();
  const dashboard = app.tabDashboard();
  await settle();
  const trigger = dashboard.querySelector('button[aria-label="About these counts"]');
  assert.ok(Boolean(trigger), 'expected an info tooltip trigger');
  assert.equal(trigger.tagName, 'BUTTON');
  assert.equal(trigger.getAttribute('type'), 'button');
  assert.notEqual(trigger.tabIndex, -1, 'keyboard focusable');
  assert.equal(trigger.getAttribute('aria-label'), 'About these counts');
  // The trigger sits with the stat it explains.
  assert.match(trigger.closest('[data-testid="dashboard-stat"]').querySelector('[data-testid="dashboard-stat-label"]').textContent, /^Moderation records/);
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
  const trigger = dashboard.querySelector('button[aria-label="About these counts"]');
  const outside = trigger.closest('[data-testid="dashboard-stat"]').querySelector('[data-testid="dashboard-stat-value"]');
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
  const css = fs.readFileSync(new URL('../../frontend/style.css', import.meta.url), 'utf8');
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
  const css = fs.readFileSync(new URL('../../frontend/style.css', import.meta.url), 'utf8');
  const controlsCss = fs.readFileSync(new URL('../../frontend/controls.css', import.meta.url), 'utf8');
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

function chartHelpers() {
  return createChartHelpers({ React, mantine });
}

test('analytics opens with a one-line header, range selector and info tip, then fills every panel progressively', async () => {
  const pending = [];
  const { app } = harness((url, options) => new Promise(resolve => pending.push({ url, options, resolve })));
  app.state.config = ANALYTICS_CONFIG;
  const panel = app.tabAnalytics();
  await settle();
  const header = panel.querySelector('.page-header');
  assert.equal(header.querySelector('h2').textContent, 'Analytics');
  assert.equal(Boolean(header.querySelector('p')), false, 'the header carries no paragraph copy');
  assert.match(header.querySelector('.page-header-detail').textContent, /First · last 30 days \(UTC\)/);
  // The explanation lives in the collapsible info tip, not a paragraph on the page.
  const tip = header.querySelector('button[aria-label="About these trends"]');
  assert.ok(Boolean(tip), 'expected an About these trends tooltip trigger');
  const tipBody = await openTooltip(tip);
  assert.match(tipBody.textContent, /never added up/);
  // Unverified Members may be recovering on its own, so the tip defers to the Members page instead of demanding Reconcile.
  assert.match(tipBody.textContent, /Open Members to see recovery progress, retry timing, and available controls/);
  await fire(tip, 'keydown', { key: 'Escape' });
  assert.doesNotMatch(textOf(panel), /About these trends/, 'explanation stays inside the tooltip');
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
  for (const days of [1, 2, 6, 7, 29, 30]) {
    const h = harness(async () => response(analyticsSummary(30, {
      series: analyticsDays(days, (i) => i % 2 === 0 ? { warns: 2, joins: 1 } : {}),
    })));
    h.app.state.config = ANALYTICS_CONFIG;
    const trend = h.app.tabAnalytics();
    await settle();
    const [enforcement, membership] = trend.querySelectorAll('svg[role="img"]');
    for (const chart of [enforcement, membership]) {
      assert.equal(chart.querySelectorAll('.an-hit').length, days);
    }
    assert.equal(enforcement.querySelectorAll('.an-bar').length, Math.ceil(days / 2));
    if (days === 1) {
      assert.equal(membership.querySelector('polyline'), null);
      assert.equal(membership.querySelectorAll('circle').length, 1);
    } else {
      assert.ok(membership.querySelector('polyline'));
    }
    assert.doesNotMatch(trend.innerHTML, /NaN|Infinity|undefined/);
  }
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
  const golden = JSON.parse(fs.readFileSync(new URL('../../crates/api/src/web/template_preview_cases.json', import.meta.url), 'utf8'));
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
  const docs = fs.readFileSync(new URL('../../docs/LOGGING-DATA.md', import.meta.url), 'utf8');
  const bot = fs.readFileSync(new URL('../../crates/bot/src/logging/cleanup_incident.rs', import.meta.url), 'utf8');
  const summary = bot.slice(bot.indexOf('fn summary_vars('), bot.indexOf('pub(crate) async fn flush('));
  const keys = [...new Set([...summary.matchAll(/"(cleanup_[a-z_]+)"/g)].map(([, name]) => name))].sort();
  const documented = [...new Set([...docs.matchAll(/\{(cleanup_[a-z_]+)\}/g)].map(([, name]) => name))].sort();
  assert.ok(keys.length > 0, 'the bot summary exposes grouped variables');
  assert.deepEqual(documented, keys, 'documentation matches the bot summary');
  const shared = fs.readFileSync(new URL('../../src/templates.rs', import.meta.url), 'utf8');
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
