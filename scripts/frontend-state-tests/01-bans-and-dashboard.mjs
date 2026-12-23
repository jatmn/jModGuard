import { memberTime } from '../../frontend/members-model.js';
import {
  React,
  assertPasswordManagerHints,
  createChartHelpers,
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
  button,
  casesView,
  chooseOption,
  clickButton,
  commandEditorHarness,
  commandFixture,
  configuredDashboard,
  directoryServer,
  iconAction,
  kpi,
  kpiValue,
  memberLabelled,
  memberSearchTimers,
  memberView,
  nav,
  ownerHarness,
  pickerLabelled,
  platformPage,
  platformSnapshot,
  queuedAction,
  readFailure,
  setControl,
  settingsHarness,
  settleMemberSearch,
} from './shared.mjs';
import fs from 'node:fs';

const texts = (root, selector) => [...root.querySelectorAll(selector)].map(node => node.textContent);

const queryOf = url => new URL(url, 'https://fixture.test').searchParams;

// A null value means the parameter is absent.
function assertQuery(query, expected) {
  for (const [key, value] of Object.entries(expected)) assert.equal(query.get(key), value, key);
}

// Each row opens one page and returns the root to check, with the fields that must be rendered there.
for (const [fields, open, ...required] of [
  ['Cases fields', () => casesView(harness(async () => response({ cases: [] }))), 'input[type="search"]', 'input[type="date"]'],
  ['Members fields', async () => {
    const panel = memberView(harness(async () => response({ members: [] })));
    await settle();
    return panel;
  }, 'input[type="search"]'],
  ['Settings fields', async () => {
    const h = settingsHarness();
    await settle();
    return h.document;
  }, 'input'],
  ['Bot servers fields', async () => {
    const panel = ownerHarness(async () => response({ servers: [directoryServer] })).app.TabOwnerServers();
    await settle();
    assert.match(panel.querySelector('tbody').textContent, /Alpha/);
    return panel;
  }],
  ['Platform analytics fields', async () => {
    const h = ownerHarness(async () => response(platformSnapshot()));
    await nav(h, 'platform-analytics');
    return platformPage(h);
  }, 'input[aria-label="Filter servers"]'],
  ['Bans fields and the inline reason editor', async () => {
    const panel = await bansView(harness(async () => response(banRows())));
    await fire(iconAction(panel, 'Edit reason'), 'click');
    return panel;
  }, 'textarea[aria-label="jModGuard reason"]'],
]) {
  test(`${fields} tell password managers to ignore them`, async () => {
    assertPasswordManagerHints(await open(), ...required);
  });
}

test('Commands fields tell password managers to ignore them', async () => {
  const command = commandFixture('help', { kind: 'help' });
  const { h } = commandEditorHarness({ commands: [builtinRecord(command)] });
  h.app.navigate('commands');
  const panel = h.document.querySelector('#content');
  assertPasswordManagerHints(panel, 'input[type="checkbox"]');
  await clickButton(panel, '+ New custom command');
  assertPasswordManagerHints(h.document.querySelector('.mantine-Modal-content'), 'input[placeholder="command name"]', 'textarea');
});

test('Bans cells name people with ID chips, label automod and keep the original reason visible', async () => {
  const data = banRows();
  data.bans.push({ ...data.bans[1], id: 4, moderator_id: '9007199254740995', moderator_name: 'test-mod-1' });
  const root = await bansView(harness(async () => response(data)));
  const rows = [...root.querySelectorAll('tbody tr')];
  assert.equal(rows.length, 4);
  const [edited, automod, unknown, moderated] = rows;
  const [user, id, status, moderator, reason, time] = edited.cells;
  assert.equal(user.querySelector('strong').textContent, 'Test-User-1');
  assert.match(textOf(user), /@test-user-1/);
  const chip = id.querySelector('.id-chip');
  assert.equal(chip.textContent, '9007199254740993', 'the ID is a chip, not inline text');
  assert.ok(iconAction(chip, 'Copy user ID 9007199254740993'));
  assert.doesNotMatch(textOf(edited), /\(test-user-1, 9007199254740993\)/);
  assert.equal(textOf(status), 'Banned');
  assert.ok(status.querySelector('.badge-error'));
  assert.match(textOf(moderator), /test-mod-1/);
  assert.equal(moderator.querySelector('.id-chip').textContent, '9007199254740995');
  // The edited jModGuard reason leads; the original and the editor stay visible.
  assert.equal(reason.querySelector('.ban-reason').textContent, 'Spamming invite links in #general');
  assert.match(textOf(reason), /Edited by test-mod-1/);
  assert.match(textOf(reason), /Original: Spamming invites/);
  assert.ok(time.querySelector('time').title, 'relative time with the full time on hover');
  // Directory names fill rows the bot could not name; automod shows its rule, not an ID.
  assert.equal(automod.cells[0].querySelector('strong').textContent, 'Directory-Name');
  assert.match(textOf(automod.cells[0]), /@directory-user/);
  assert.equal(textOf(automod.cells[3]), 'jModGuard (automod: spam_burst)');
  const clamped = automod.cells[4].querySelector('.ban-reason');
  assert.equal(clamped.textContent, 'Repeated messages');
  assert.equal(textOf(unknown.cells[2]), 'Unbanned');
  assert.equal(textOf(unknown.cells[3]), 'Unknown');
  assert.equal(unknown.cells[4].querySelector('span.muted').textContent, 'No reason given');
  assert.doesNotMatch(textOf(unknown), /Unavailable/);
  // A moderator who acted on an automod rule is shown with that rule.
  assert.equal(moderated.cells[3].querySelector('strong').textContent, 'test-mod-1', 'the moderator who acted stays');
  assert.equal(moderated.cells[3].querySelector('.id-chip').textContent, '9007199254740995');
  assert.match(textOf(moderated.cells[3]), /jModGuard \(automod: spam_burst\)/, 'the rule is not dropped');
  // Long reasons stay clamped until clicked.
  assert.equal(clamped.getAttribute('aria-expanded'), 'false');
  await fire(clamped, 'click');
  assert.equal(clamped.getAttribute('aria-expanded'), 'true');
});

test('Bans maps its columns, filters, row people, and paging onto the shared list controls', async () => {
  const requests = [];
  const next = '{"anchor":{"id":2,"value":"reason & %"}}';
  const h = harness(async (path, opts) => {
    if (!path.includes('/bans?')) return response({});
    assert.equal(opts.method, 'POST');
    const query = queryOf(path);
    requests.push(query);
    const moderators = [{ id: '9007199254740995', name: 'test-mod-1' }, { id: '50', name: 'Older moderator' }];
    if (query.has('reason')) return response({ bans: [], moderators, total: 0, next_cursor: null });
    return response({ ...banRows(), moderators, total: 78, next_cursor: query.has('after') ? null : next });
  });
  const originalGuild = h.app.state.guildId;
  const guild = h.app.state.guilds[1].id;
  h.location.search = `?list=bans&guild=${guild}&sort=reason&dir=desc&q=seed`;
  h.app.restoreWorkspace();
  assert.notEqual(h.app.state.guildId, originalGuild);
  assert.equal(h.app.state.tab, 'bans');
  const root = await bansView(h);
  const assertRequest = expected => assertQuery(requests.at(-1), expected);
  const runDebounce = () => memberSearchTimers(h)[0][1].fn();
  assertRequest({ q: 'seed' });
  assert.equal(root.querySelector('th[aria-sort="descending"]').textContent, 'Reason');
  assert.deepEqual(texts(root, 'th button'), ['Banned user', 'ID', 'Status', 'Moderator', 'Reason', 'Time']);
  const [moderator, status] = root.querySelectorAll('[aria-label="Filter bans"] select');
  assert.equal([...moderator.options].find(option => option.value === '50')?.textContent, 'Older moderator (50)');
  assert.match(root.textContent, /78 matching bans/);
  await clickButton(root, 'Next page');
  assertRequest({ after: next, q: 'seed' });
  assert.equal(button(root, 'Next page').disabled, true);
  const requestCount = requests.length;
  await setControl(root.querySelector('input[type="search"]'), '  updated search  ');
  assert.equal(requests.length, requestCount, 'typing waits for the debounce');
  await runDebounce();
  assertRequest({ q: 'updated search', after: null });
  assertQuery(queryOf(h.location.search), { q: 'updated search' });
  await clickButton(root, 'ID');
  assertRequest({ sort: 'id', dir: 'asc', after: null });
  await clickButton(root, 'ID');
  assertRequest({ dir: 'desc' });
  await fire(root.querySelector('a[aria-label^="Filter by user Test-User-1"]'), 'click');
  assertRequest({ subject: '9007199254740993', q: null });
  await fire(root.querySelector('a[aria-label^="Filter by moderator test-mod-1"]'), 'click');
  assertRequest({ actor: '9007199254740995', subject: null });
  assert.equal(moderator.value, '9007199254740995');
  await setControl(status, 'unbanned', 'change');
  assertRequest({ status: 'unbanned' });
  await setControl(root.querySelector('input[placeholder="Name or ID"]'), 'Test-User');
  assertRequest({ subject: null });
  await runDebounce();
  assertRequest({ subject: 'Test-User' });
  const reason = pickerLabelled(root, 'Reason contains');
  await setControl(reason, '  invite %  ');
  await runDebounce();
  assertRequest({ reason: 'invite %', actor: '9007199254740995' });
  assert.equal(root.querySelector('tbody').textContent, 'No bans match these filters.');
  assert.match(root.textContent, /0 matching bans/);
  const location = queryOf(h.historyUrls.at(-1));
  for (const key of ['subject', 'reason', 'actor', 'status', 'sort', 'dir']) assert.equal(location.get(key), requests.at(-1).get(key));
  assertQuery(location, { list: 'bans', guild });
  await clickButton(root, 'Clear filters');
  assertRequest({ subject: null, reason: null, actor: null, status: null, q: null, after: null });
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
    const query = queryOf(path);
    requests.push(query);
    if (expired) return readFailure(401, 'not authenticated');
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
  await clickButton(root, 'Next page');
  assertQuery(requests.at(-1), { after: 'next-page' });

  const requestCount = requests.length;
  await setControl(root.querySelector('input[type="search"]'), '  pending invite %  ');
  assert.ok(memberSearchTimers(h).length > 0);
  assert.equal(requests.length, requestCount);
  assertQuery(queryOf(h.location.search), { q: 'old search' });

  expired = true;
  await clickButton(root, 'Refresh');
  const login = h.document.getElementById('login-link');
  assert.ok(login, 'the Bans request returned 401 and prompted sign-in');
  assertQuery(queryOf(h.location.search), { q: 'pending invite %' });
  assert.equal(memberSearchTimers(h).length, 0);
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
  assertQuery(queryOf(returning.location.search), { ...view, q: 'pending invite %' });
  assert.equal(requests.length, requestCount + 2, 'the restored list loaded once');
  assertQuery(requests.at(-1), { ...controls, q: 'pending invite %', limit: '100', after: null });
});

test('a ban reason locks while it saves, then the list is read again', async () => {
  const calls = [];
  const save = Promise.withResolvers();
  const h = harness(async (url, opts) => {
    calls.push({ url, opts });
    return opts.method === 'PUT' ? save.promise : response(banRows());
  });
  const root = await bansView(h);
  const row = root.querySelectorAll('tbody tr')[1];
  const box = () => row.querySelector('textarea');
  await fire(iconAction(row, 'Edit reason'), 'click');
  assert.equal(box().value, 'Repeated messages', 'the editor starts from the reason shown');
  assert.match(textOf(row), /Discord keeps the original reason/);
  await setControl(box(), 'Raid account');
  assert.equal(box().disabled, false);
  const reads = calls.length;
  await clickButton(row, 'Save reason');
  assert.equal(box().disabled, true, 'no new text can be typed and then dropped');
  const put = calls.find(call => call.opts.method === 'PUT');
  assert.equal(put.url, `/api/guilds/${h.app.state.guildId}/bans/2/reason`);
  assert.deepEqual(JSON.parse(put.opts.body), { reason: 'Raid account' });
  assert.equal(put.opts.headers['x-jmodguard-enrollment'], 'membership');
  save.resolve(response({ changed: true, reason: 'Raid account' }));
  await settle();
  assert.ok(calls.length > reads + 1, 'the list is read again after saving');
  assert.equal(box(), null);
});

test('an unsaved ban reason survives reloads and is never discarded without asking', async () => {
  const prompts = [];
  let discard = false;
  const calls = [];
  const h = harness(async (url) => {
    calls.push(url);
    return response(banRows());
  }, new Map(), new Map(), message => { prompts.push(message); return discard; });
  const root = await bansView(h);
  const row = index => root.querySelectorAll('tbody tr')[index];
  const box = index => row(index).querySelector('textarea');
  const edit = index => fire(iconAction(row(index), 'Edit reason'), 'click');
  const assertDraftKept = () => {
    assert.equal(box(0).value, 'Draft for the first ban');
    assert.equal(h.app.isDirty(), true);
  };
  await edit(0);
  await setControl(box(0), 'Draft for the first ban');
  assert.equal(h.app.isDirty(), true);
  // Opening a second editor asks first; declining keeps the open draft and its protection.
  await edit(1);
  assert.deepEqual(prompts, ['Discard unsaved changes?']);
  assert.equal(box(1), null, 'only one reason editor is open');
  assertDraftKept();
  // Reloading the list, by hand or after a ban, keeps the draft.
  const reads = calls.length;
  await clickButton(root, 'Refresh');
  await settle();
  assert.ok(calls.length > reads, 'the list was read again');
  assertDraftKept();
  // The ban dialog clears the page's unsaved state when it closes, so it asks first too.
  await clickButton(root, 'Ban user');
  assert.equal(prompts.length, 2);
  assert.equal(h.document.querySelector('.ban-dialog'), null);
  assertDraftKept();
  // Accepting discards that draft and opens the other row clean; cancelling it stays clean.
  discard = true;
  await edit(1);
  assert.equal(prompts.length, 3);
  assert.equal(box(0), null);
  assert.equal(box(1).value, 'Repeated messages');
  assert.equal(h.app.isDirty(), false);
  await clickButton(row(1), 'Cancel');
  assert.equal(box(1), null);
  assert.equal(h.app.isDirty(), false);
});

const memberPage = (...members) => response({ members, next_cursor: null, total: null });

const jatmn = { user_id: '9007199254740993', display_name: 'JATMN' };

const banJob = (state, outcome) => response({ ...queuedAction(state), outcome, action: { kind: 'ban', user_id: '4242' } });

const heldSearch = signal => new Promise((_, reject) => {
  signal.addEventListener('abort', () => reject(new DOMException('aborted', 'AbortError')), { once: true });
});

// Opens the Bans page and its Ban user dialog. `members` answers directory searches and `ban` answers the ban request.
async function banDialog({ members, ban, confirm } = {}) {
  const calls = [];
  const h = harness(async (url, opts) => {
    calls.push({ url, ...opts });
    if (url.includes('/members?')) return members(opts.signal);
    if (url.endsWith('/ban')) return ban();
    return response({ bans: [], names: {} });
  }, new Map(), new Map(), confirm);
  const root = await bansView(h);
  const open = () => clickButton(root, 'Ban user');
  await open();
  const dialog = () => h.document.querySelector('.ban-dialog');
  const idBox = () => dialog().querySelector('input[placeholder="Search members by name, or paste an ID"]');
  return {
    h,
    open,
    dialog,
    type: value => setControl(idBox(), value),
    enter: (extra = {}) => fire(idBox(), 'keydown', { key: 'Enter', ...extra }),
    submit: () => clickButton(dialog(), 'Ban user'),
    results: () => dialog().querySelector('ul.picker-results')?.textContent,
    chips: () => texts(dialog(), 'ul.picker-chips .picker-chip-text'),
    reason: () => dialog().querySelector('input[placeholder="Shown in Discord\'s audit log"]'),
    days: () => dialog().querySelector('select'),
    duration: () => dialog().querySelector('input[placeholder="Leave empty for a permanent ban"]'),
    searches: () => calls.filter(call => call.url.includes('/members?')),
    bans: () => calls.filter(call => call.url.endsWith('/ban')),
  };
}

test('the ban dialog queues a real ban with its options and shows the refusal', async () => {
  const confirms = [];
  const page = await banDialog({
    ban: () => banJob('failed', 'target_role_not_below_moderator'),
    confirm: message => { confirms.push(message); return true; },
  });
  assert.ok(page.dialog(), 'Ban user opens the dialog');
  await page.type('4242');
  await page.enter();
  await setControl(page.reason(), 'Raid account');
  await setControl(page.days(), '1', 'change');
  await page.submit();
  await settle();
  assert.deepEqual(confirms, ['Ban user 4242 from this server? This runs in Discord.']);
  const [post] = page.bans();
  assert.equal(post.method, 'POST');
  assert.equal(post.headers['x-jmodguard-enrollment'], 'membership');
  const { request_id, ...ban } = JSON.parse(post.body);
  assert.match(request_id, /^\d+_/);
  assert.deepEqual(ban, { user_id: '4242', reason: 'Raid account', delete_message_days: 1 },
    'snowflakes stay strings and an empty duration is a permanent ban');
  assert.match(textOf(page.dialog().querySelector('.ban-receipt')), /Refused: this member's highest role is not below yours\./);
});

test('the ban dialog finds current members by name and says when the search failed', async () => {
  let members = () => memberPage(jatmn);
  const page = await banDialog({
    members: signal => members(signal),
    ban: () => banJob('failed', 'target_role_not_below_moderator'),
  });
  const { h, results } = page;
  const search = async value => {
    await page.type(value);
    await settleMemberSearch(h);
  };
  await search('jatmn');
  const [read] = page.searches();
  assert.equal(read.url, `/api/guilds/${h.app.state.guildId}/members?q=jatmn&limit=8&status=current`);
  assert.equal(read.method, 'POST');
  assert.equal(read.headers['x-jmodguard-enrollment'], 'membership');
  assert.equal(results(), 'JATMN9007199254740993');
  members = () => memberPage();
  await search('nobody');
  assert.equal(results(), 'No matching members.');
  for (const status of [500, 502, 503, 504]) {
    const message = `Members request failed (${status}). Please try again.`;
    members = () => readFailure(status, message);
    await search(`member ${status}`);
    assert.equal(results(), `Couldn't search members: ${message} Paste their ID instead.`);
    assert.ok(page.dialog().querySelector('ul.picker-results [role="alert"]'));
  }
  members = () => { throw new TypeError('Failed to fetch'); };
  await search('j');
  assert.equal(results(), "Couldn't search members: Failed to fetch. Paste their ID instead.");

  members = heldSearch;
  await search('jatmn');
  const { signal } = page.searches().at(-1);
  assert.equal(signal.aborted, false);
  await page.type('');
  assert.equal(signal.aborted, true);

  const retry = Promise.withResolvers();
  members = () => retry.promise;
  await search('jatmn');
  assert.equal(results(), undefined, 'a cancelled search should leave no results while the same query is retried');
  retry.resolve(memberPage(jatmn));
  await settle();
  await fire(page.dialog().querySelector('ul.picker-results button'), 'click');
  assert.deepEqual(page.chips(), ['JATMN']);
  await page.submit();
  await settle();
  assert.equal(JSON.parse(page.bans()[0].body).user_id, '9007199254740993');
});

// #871: a name typed into the shared member picker sends one directory read once typing settles.
test('the member picker waits for typing to settle and drops searches on close or a server change', async () => {
  let members = () => memberPage(jatmn);
  const page = await banDialog({ members: signal => members(signal) });
  const { h, type, enter, chips } = page;
  const idError = () => page.dialog().querySelector('.id-picker p.err');
  const cancel = () => clickButton(page.dialog(), 'Cancel');
  // `waiting` counts searches held until typing settles; `sent` lists every name searched so far.
  const assertSearches = (waiting, sent, message) => {
    assert.equal(memberSearchTimers(h).length, waiting, message);
    assert.deepEqual(page.searches().map(call => queryOf(call.url).get('q')), sent, message);
  };

  let previous = null;
  for (const value of ['j', 'ja', 'jat', 'jatm', 'jatmn']) {
    await type(value);
    assertSearches(1, [], 'each edit replaces the pending search and no directory read starts while typing');
    const [[pending]] = memberSearchTimers(h);
    assert.notEqual(pending, previous, 'the wait restarts from the latest edit');
    assert.equal(h.timers.has(previous), false, 'the earlier wait is cancelled');
    previous = pending;
  }
  await settleMemberSearch(h);
  assertSearches(0, ['jatmn'], 'only the final text is searched');
  members = () => memberPage();
  await type('j');
  await settleMemberSearch(h);
  assertSearches(0, ['jatmn', 'j'], 'a single settled character still searches');
  assert.equal(page.results(), 'No matching members.');

  // Enter while a name waits for typing to settle searches it at once instead of rejecting it as an ID.
  members = () => memberPage({ user_id: '4545', display_name: 'Kit' });
  await type('kit');
  await enter({ isComposing: true });
  assertSearches(1, ['jatmn', 'j'], 'Enter that confirms an input method candidate leaves the wait alone');
  assert.equal(idError(), null);
  await enter();
  const sent = ['jatmn', 'j', 'kit'];
  assertSearches(0, sent, 'Enter starts the waiting search');
  assert.equal(idError(), null, 'a waiting name is not rejected as an ID');
  assert.equal(page.results(), 'Kit4545');

  // Clearing the box, pasting an ID or selecting typed IDs cancels the pending search.
  await type('jat');
  await type('');
  assertSearches(0, sent, 'clearing the box cancels the pending search');
  await type('jat');
  await type('4242');
  assertSearches(0, sent, 'a pasted ID cancels the pending search');
  await enter();
  assert.deepEqual(chips(), ['User 4242'], 'a pasted ID is selected at once');
  await type('4242,4343');
  assertSearches(1, sent);
  await enter();
  assert.deepEqual(chips(), ['User 4343']);
  assertSearches(0, sent, 'selecting cancels the pending search');

  // Closing the dialog before the delay sends nothing.
  await type('jat');
  await cancel();
  assert.equal(page.dialog(), null);
  assertSearches(0, sent, 'closing the picker cancels its pending search');

  // A server change before the delay sends nothing to either server.
  await page.open();
  await type('jatmn');
  h.app.state.guildId = h.app.state.guilds[1].id;
  await settleMemberSearch(h);
  assertSearches(0, sent, 'a search typed for one server is not sent after a server change');
  h.app.state.guildId = h.app.state.guilds[0].id;
  await cancel();

  // Closing the dialog aborts a search already sent.
  await page.open();
  members = heldSearch;
  await type('jatmn');
  await settleMemberSearch(h);
  assertSearches(0, [...sent, 'jatmn']);
  const { signal } = page.searches().at(-1);
  assert.equal(signal.aborted, false);
  await cancel();
  assert.equal(signal.aborted, true, 'closing the picker aborts its search');
  assertSearches(0, [...sent, 'jatmn']);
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
    const answer = Promise.withResolvers();
    const page = await banDialog({ ban: () => answer.promise });
    const { app } = page.h;
    const dialog = page.dialog();
    await page.type('4242');
    await page.enter();
    const options = [[page.reason(), 'Submitted reason'], [page.days(), '3'], [page.duration(), '30']];
    for (const [control, value] of options) {
      assert.equal(control.disabled, false);
      await setControl(control, value, control === page.days() ? 'change' : 'input');
    }
    await page.submit();
    assert.equal(app.isBusy(), true);
    assert.equal(app.isDirty(), true);
    for (const [control, value] of options) {
      assert.equal(control.disabled, true, 'submitted options cannot accept unsent edits');
      assert.equal(control.value, value);
    }
    assert.equal(page.bans().length, 1);
    const { request_id, ...ban } = JSON.parse(page.bans()[0].body);
    assert.ok(request_id);
    assert.deepEqual(ban, { user_id: '4242', reason: 'Submitted reason', delete_message_days: 3, duration_minutes: 30 });
    answer.resolve(acknowledged ? banJob('pending', null) : readFailure(400, 'Ban request rejected'));
    await settle();
    assert.equal(app.isBusy(), false);
    if (acknowledged) {
      assert.equal(dialog.querySelector('.ban-form'), null);
      assert.match(textOf(dialog.querySelector('.ban-receipt')), /Queued\. Waiting for the bot/);
      assert.equal(app.isDirty(), false);
    } else {
      assert.equal(dialog.querySelector('.ban-receipt'), null);
      assert.equal(app.isDirty(), true, 'a failed request keeps its draft');
      for (const [control, value] of options) {
        assert.equal(control.disabled, false, 'options can be corrected after failure');
        assert.equal(control.value, value);
      }
    }
  });
});

test('Bot actions names requests and people and explains results', async () => {
  const revoked = 'Refused: you no longer have permission for this action.';
  const ban = user_id => ({ kind: 'ban', user_id, reason: 'x', delete_message_days: 0 });
  const requests = [
    ['Ban', 'SSpam Bot4242', 'failed', 'bot_missing_permissions', ban('4242'), 'FailedDiscord refused: jModGuard lacks Ban Members or its role is too low.'],
    ['Ban', '?Unknown user4343', 'succeeded', 'banned', ban('4343'), 'SucceededBanned in Discord.'],
    ['Log channel', 'Member ban#mod-log5555', 'failed', 'permission_revoked', { kind: 'set_log_channel', event: 'member_ban', channel_id: '5555' }, `Failed${revoked}`],
    ['Log channel', 'Member joinClear the channel', 'pending', null, { kind: 'set_log_channel', event: 'member_join', channel_id: null }, 'QueuedNo result yet.'],
    ['Log channel', 'Member joinClear the channel', 'cancelled', 'cancelled_before_execution', { kind: 'set_log_channel', event: 'member_join', channel_id: null }, 'CancelledCancelled on request.'],
    ['Member import', 'Resume', 'uncertain', 'worker_outcome_unknown', { kind: 'member_sync', operation: 'resume' }, 'Outcome unknownThe bot stopped before it saved a result. Check Discord.'],
    ['Unban', '?Unknown user4343', 'failed', 'new_outcome_code', { kind: 'unban', user_id: '4343', reason: 'x' }, 'FailedNew outcome code'],
  ];
  const lookups = [];
  const h = harness(async (url, options) => {
    if (url.endsWith('/members/names')) lookups.push(JSON.parse(options.body).user_ids);
    return response(url.endsWith('/members/names') ? { 4242: 'Spam Bot', '123456789012345678': 'Kit Mod' }
      : url.endsWith('/server-names') ? { channels: [{ id: '5555', name: 'mod-log', kind: 'text' }] }
        : requests.map(([, , state, outcome, action], index) => ({ ...queuedAction(state), id: `job-${index}`, created_at: 1790000000, outcome, action })));
  });
  h.app.state.config = { enrollment_id: 'membership' };
  const panel = h.app.tabActions();
  await settle();
  const rows = [...panel.querySelectorAll('tbody tr')];
  assert.equal(rows.length, requests.length);
  for (const [index, [name, target, , , , result]] of requests.entries()) {
    const [time, ...cells] = rows[index].cells;
    assert.deepEqual(cells.slice(0, 4).map(textOf), [name, target, 'KKit Mod123456789012345678', result]);
    assert.match(time.firstElementChild.textContent, / ago$/);
    assert.equal(time.querySelector('.time-exact').textContent, memberTime(1790000000000), 'the exact time needs no hover');
  }
  assert.deepEqual(lookups, [['4242', '123456789012345678', '4343']], 'one read names everyone');
});

const setupGuide = h => h.document.querySelector('#content .setup-guidance');

const setupSteps = h => texts(setupGuide(h), 'button');

test('server setup links only missing steps, protects drafts and clears after a saved command', async () => {
  const command = commandFixture('help', { kind: 'help' }, { enabled: false });
  const config = () => ({ ...configuredDashboard(), enrollment_id: 'membership', commands: [builtinRecord({ ...command })] });
  const h = harness(async (url, options) => {
    if (url.endsWith('/commands/help') && options.method === 'PUT') command.enabled = JSON.parse(options.body).enabled;
    return response(url.endsWith('/config') ? config() : {});
  }, new Map(), new Map(), null);
  const leave = async answer => {
    await clickButton(setupGuide(h), 'Enable a command');
    await fire(h.nodes.get(answer), 'click');
  };
  h.app.state.guilds[0].enrollment_status = 'set_up';
  h.app.state.config = config();
  h.app.navigate('analytics');
  assert.equal(h.document.querySelectorAll('.setup-guidance').length, 1);
  assert.deepEqual(setupSteps(h), ['Enable a command']);
  h.app.markDirty();
  await leave('[data-confirm-cancel]');
  assert.equal(h.app.state.tab, 'analytics');
  assert.ok(h.app.isDirty());
  await leave('[data-confirm-accept]');
  assert.equal(h.app.state.tab, 'commands');
  assert.match(setupGuide(h).textContent, /Enable a command/);
  await fire(h.nodes.get('input[aria-label="Enable /help"]'), 'change', { target: { checked: true } });
  assert.equal(command.enabled, true);
  assert.equal(setupGuide(h), null);
});

test('setup guidance follows the selected server and respects view permissions', async () => {
  const next = Promise.withResolvers();
  const h = harness(async url => url.endsWith('/config') ? next.promise : response({}));
  h.app.state.config = { ...configuredDashboard(), rules: [], log_channels: [{ effective: '0' }] };
  h.app.navigate('analytics');
  assert.deepEqual(setupSteps(h), ['Enable an automod rule', 'Route a log channel']);
  await fire(h.document.querySelectorAll('.sf-rail-guilds button')[1], 'click');
  assert.equal(setupGuide(h), null, 'no stale guide during a server switch');
  next.resolve(response(configuredDashboard()));
  await settle();
  assert.equal(setupGuide(h), null, 'complete server');
  h.app.state.config = { ...configuredDashboard(), commands: [] };
  h.app.state.guilds[1].access = 'dashboard';
  h.app.renderTab();
  assert.equal(setupGuide(h), null, 'dashboard only');
  h.app.state.guilds[1].access = 'manage';
  h.app.state.me.preview = { profile: 'manage' };
  h.app.renderTab();
  assert.equal(setupGuide(h), null, 'preview');
});

test('Command Center lists only the missing setup steps', async () => {
  const [rule, enabledCommand, route] = ['Enable an automod rule', 'Enable a command', 'Route a log channel'];
  for (const [name, config, steps] of [
    ['configured server', configuredDashboard(), []],
    ['zero rules', { ...configuredDashboard(), rules: [] }, [rule]],
    ['only disabled rules', { ...configuredDashboard(), rules: [{ rule_id: 'x', effective: { enabled: false, dry_run: false } }] }, [rule]],
    ['no enabled command', { ...configuredDashboard(), commands: [{ name: 'ban', effective: { enabled: false } }] }, [enabledCommand]],
    ['only cleared log channels', { ...configuredDashboard(), log_channels: [{ event: 'message_delete', effective: '0' }, { event: 'member_join', effective: null }] }, [route]],
    ['missing collections', { settings: { prefix: '!', bot_name: '' } }, [rule, enabledCommand, route]],
    ['partial records', { ...configuredDashboard(), rules: [{ rule_id: 'x' }], commands: [{ name: 'ban', effective: null }] }, [rule, enabledCommand]],
  ]) {
    const h = harness(async () => response(analyticsSummary()));
    h.app.state.config = config;
    await nav(h, 'analytics');
    assert.equal(Boolean(h.document.querySelector('.setup-guidance')), steps.length > 0, name);
    assert.deepEqual(texts(h.document, '.setup-guidance button'), steps, name);
  }
});

test('Command Center opens on launch and restores both legacy destinations for the selected server', async () => {
  for (const [source, tab] of [
    ['default'], ['saved'], ['saved', 'dashboard'], ['saved', 'analytics'],
    ['link', 'dashboard'], ['link', 'analytics'], ['link', 'unknown'],
  ]) {
    const calls = [];
    const h = harness(async url => {
      calls.push(url);
      if (url === '/api/me') return response({ ...h.app.state.me, guilds: h.app.state.guilds });
      if (url.endsWith('/config')) return response(ANALYTICS_CONFIG);
      return response(analyticsSummary());
    });
    const [first, second] = h.app.state.guilds;
    if (source === 'saved') h.storage.set(h.app.workspaceKey(), JSON.stringify({ guildId: second.id, tab }));
    if (source === 'link') h.location.search = `?tab=${tab}&guild=${second.id}`;
    const guild = source === 'default' || tab === 'unknown' ? first : second;
    await h.app.init();
    await settle();
    assert.equal(h.location.search, `?tab=analytics&guild=${guild.id}`, `${source} ${tab}`);
    assert.deepEqual([...h.document.querySelectorAll('#hub-nav button')].map(button => button.textContent),
      ['Command Center', 'Configuration', 'Records']);
    assert.equal(h.nodes.get('#content h2').textContent, 'Command Center');
    assert.equal(kpiValue(h.nodes.get('#content'), 'Members'), '4,321');
    assert.deepEqual(calls, ['/api/me', `/api/guilds/${guild.id}/config`, `/api/guilds/${guild.id}/analytics?days=30`]);
  }
});

test('Command Center waits for the selected server configuration', async () => {
  const h = harness(() => new Promise(() => {}));
  h.app.state.config = null;
  h.app.state.configRead = { activity: 'loading', error: null };
  h.app.renderTab();
  await settle();
  assert.match(textOf(h.nodes.get('#content')), /Loading your workspace/);
  assert.equal(h.document.querySelector('.setup-guidance'), null, 'no setup guide while loading');
  assert.equal(h.document.querySelector('#content .an-kpis'), null);
});

// Renders the Command Center panel for the selected server. `read` answers its requests.
async function analyticsView({ summary = analyticsSummary(), read = async () => response(summary) } = {}) {
  const h = harness(read);
  h.app.state.config = ANALYTICS_CONFIG;
  const panel = h.app.tabAnalytics();
  await settle();
  return { ...h, panel };
}

const kpiDelta = (panel, label) => kpi(panel, label).querySelector('.an-delta')?.textContent ?? null;

const aboutTrends = root => root.querySelector('button.tooltip-trigger[aria-label="About these trends"]');

const describedBy = trigger => trigger.ownerDocument.getElementById(trigger.getAttribute('aria-describedby'));

test('Command Center trend explainer opens on focus or hover, closes on Escape wherever focus is, and drops its listener', async () => {
  const { document, documentListeners, panel } = await analyticsView();
  const trigger = aboutTrends(panel);
  assert.ok(Boolean(trigger), 'expected an info tooltip trigger');
  assert.equal(trigger.tagName, 'BUTTON');
  assert.equal(trigger.getAttribute('type'), 'button');
  assert.notEqual(trigger.tabIndex, -1, 'keyboard focusable');
  const assertClosed = message => {
    assert.equal(trigger.getAttribute('aria-describedby'), null, message);
    assert.equal(document.querySelector('[role="tooltip"]'), null, message);
    assert.equal(documentListeners.has('keydown'), false, `${message}: no document listener while closed`);
  };
  assertClosed('hidden until hover or focus');
  const tip = await openTooltip(trigger);
  assert.equal(tip.getAttribute('role'), 'tooltip');
  assert.match(tip.textContent, /Counts come from what the bot recorded/);
  await fire(trigger, 'keydown', { key: 'Escape' });
  assertClosed('Escape dismisses the explainer');
  await fire(trigger, 'mouseenter');
  const hovered = describedBy(trigger);
  assert.ok(Boolean(hovered), 'hover shows the explainer');
  assert.equal(hovered.getAttribute('role'), 'tooltip');
  await fire(trigger, 'mouseleave');
  assertClosed('leaving hides the explainer');

  await fire(trigger, 'mouseenter');
  const reopened = describedBy(trigger);
  assert.ok(Boolean(reopened));
  assert.notEqual(document.activeElement, trigger, 'focus stays elsewhere');
  await fire(document.body, 'keydown', { key: 'a' });
  assert.equal(reopened.isConnected, true, 'other keys leave it open');
  await fire(document.body, 'keydown', { key: 'Escape' });
  assertClosed('Escape dismisses hover-opened text');
});

test('trend tooltip stays open while the pointer moves from the trigger onto its text', async () => {
  const { document, panel } = await analyticsView();
  const trigger = aboutTrends(panel);
  const outside = panel.querySelector('h2');
  trigger.getBoundingClientRect = () => ({ left: 100, top: 200, right: 124, bottom: 224, width: 24, height: 24, x: 100, y: 200 });
  await fire(trigger, 'mouseenter', { relatedTarget: outside, clientX: 112, clientY: 212 });
  const tip = describedBy(trigger);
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

  // Shows one toast in the host and checks its text, tone and the single autoClose timer.
  const showToast = async (text, kind, color, delay) => {
    h.app.toast(text, kind);
    await settle();
    const toast = h.toast();
    assert.ok(toast, `${kind}: Mantine notification renders`);
    assert.ok(liveRegion.contains(toast), `${kind}: notification renders inside the persistent live region`);
    assert.equal(toast.getAttribute('role'), 'group', `${kind}: overrides Mantine default role="alert" so polite host controls priority`);
    assert.equal(toast.textContent, text);
    assert.equal(toast.getAttribute('data-toast-kind'), kind);
    assert.equal(toast.style.getPropertyValue('--notification-color'), color, kind);
    assert.deepEqual([...h.timers.values()].map(timer => timer.delay), [delay], kind);
    return toast;
  };
  const closeButton = toast => toast.querySelector('.mantine-Notification-closeButton');

  const ok = await showToast('Saved settings', 'success', 'var(--good)', 2600);
  assert.ok(closeButton(ok), 'non-modal toast includes dismiss button');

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

  const err = await showToast('Write failed', 'error', 'var(--bad)', 5000);
  assert.equal(modalLive.textContent, 'Write failed', 'modal live region inside aria-modal announces editor validation error');
  const firstAnnouncementNode = modalLive.firstElementChild;
  assert.ok(firstAnnouncementNode, 'modal announcement renders as keyed child node');
  assert.equal(closeButton(err), null, 'modal error toast omits unreachable dismiss button outside focus trap');

  // Consecutive identical validation errors replace the child node inside the same mounted live region.
  await showToast('Write failed', 'error', 'var(--bad)', 5000);
  assert.equal(modalLive.isConnected, true, 'persistent modal live region stays mounted');
  assert.equal(modalLive.textContent, 'Write failed');
  assert.notEqual(modalLive.firstElementChild, firstAnnouncementNode, 'repeated error replaces announcement child node for screen readers');

  await showToast('Heads up', 'info', 'var(--accent)', 2600);
  assert.equal(modalLive.textContent, 'Heads up');
  await [...h.timers.values()][0].fn();
  assert.equal(h.toast(), null, 'autoClose hides the notification');
  assert.equal(modalLive.textContent, '', 'autoClose clears the modal live region');
});

test('analytics opens with a one-line header, range selector and info tip, then fills every panel progressively', async () => {
  const pending = [];
  const { app, panel } = await analyticsView({
    read: (url, options) => new Promise(resolve => pending.push({ url, options, resolve })),
  });
  const header = panel.querySelector('.page-header');
  assert.equal(header.querySelector('h2').textContent, 'Command Center');
  assert.equal(Boolean(header.querySelector('p')), false, 'the header carries no paragraph copy');
  assert.match(header.querySelector('.page-header-detail').textContent, /First · last 30 days \(UTC\)/);
  // The explanation lives in the collapsible info tip, not a paragraph on the page.
  const tip = aboutTrends(header);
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
  assert.deepEqual(texts(panel, '.an-kpi .an-kpi-label'),
    ['Members', 'Net growth', 'Joins', 'Leaves', 'Warnings', 'Bans', 'Spam hits', 'Mod actions', 'Timeouts']);
  assert([...panel.querySelectorAll('.an-kpi')].every((t) => t.getAttribute('aria-busy') === 'true' && t.querySelector('.an-kpi-value').textContent === '…'));
  assert.deepEqual(texts(panel, '.an-panel-title'),
    ['Enforcement per day', 'Membership per day', 'Top automod rules', 'Mod actions by type', 'Mod actions by moderator', 'Activity by weekday and hour (UTC)']);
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
  assert.equal(kpiValue(panel, 'Net growth'), '5');
  for (const [label, delta] of [['Warnings', '+1'], ['Spam hits', '−2'], ['Bans', '±0'], ['Net growth', '+5']]) {
    assert.equal(kpiDelta(panel, label), delta, label);
  }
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
  assert.deepEqual(texts(ranks[0], '.an-rank-label'), ['Spam filter', 'attachment_flood']);
  assert.deepEqual(texts(ranks[1], '.an-rank-label'), ['Ban']);
  assert.deepEqual(texts(ranks[2], '.an-rank-label'), ['Moderator One', 'User 9007199254740993']);
  const metric = panel.querySelector('select[aria-label="Enforcement metric"]');
  await setControl(metric, 'bans', 'change');
  assert.match(charts[0].getAttribute('aria-label'), /^Daily enforcement from .+: Bans 1\. Use arrow keys/);
  assert.equal(pending.length, 1, 'changing visible metrics needs no API request');
  await setControl(metric, 'all', 'change');
  assert.match(charts[0].getAttribute('aria-label'), /Warnings 3, Bans 1/);
});

test('analytics range switching fetches each range once and reuses loaded ranges until they expire', async () => {
  const pending = [];
  const h = await analyticsView({ read: url => new Promise(resolve => pending.push({ url, resolve })) });
  const { app, panel } = h;
  const answer = async (days, overrides) => {
    pending.shift().resolve(response(analyticsSummary(days, overrides)));
    await settle();
  };
  const rangeButton = label => panel.querySelector(`[aria-label="${label}"]`);
  const choose = label => fire(rangeButton(label), 'click');
  await answer(30);
  for (const [label, days] of [['Last 7 days', 7], ['Last 90 days', 90]]) {
    await choose(label);
    assert.equal(rangeButton(label).getAttribute('aria-pressed'), 'true');
    assert.equal(pending.length, 1, label);
    assert.equal(pending[0].url, `/api/guilds/${app.state.guilds[0].id}/analytics?days=${days}`);
    // Layout stays while the new range loads.
    assert.equal(kpiValue(panel, 'Warnings'), '…');
    await answer(days, { members: { current: days, banned: 0, known: days, coverage: 'complete' } });
    assert.equal(kpiValue(panel, 'Members'), String(days));
    assert.match(panel.querySelector('.page-header-detail').textContent, new RegExp(`last ${days} days`));
  }
  // Already-loaded ranges switch back with no request.
  for (const [label, members] of [['Last 30 days', '4,321'], ['Last 7 days', '7'], ['Last 90 days', '90']]) {
    await choose(label);
    assert.equal(pending.length, 0, `${label} is served from the loaded range`);
    assert.equal(kpiValue(panel, 'Members'), members);
  }
  // Returning to the tab also reuses it; after the short client TTL it refetches.
  const again = app.tabAnalytics();
  await settle();
  assert.equal(pending.length, 0);
  assert.equal(kpiValue(again, 'Members'), '4,321');
  h.advanceTime(61000);
  await choose('Last 7 days');
  assert.equal(pending.length, 1, 'an expired range refetches');
  // Signing out drops loaded summaries.
  await answer(7);
  const guildId = app.state.guildId;
  app.handleAuthLoss(Object.assign(new Error('signed out'), { status: 401 }));
  app.state.guildId = guildId;
  app.tabAnalytics();
  await settle();
  assert.equal(pending.length, 1, 'no summary survives the session');
});

test('analytics tooltips show exact per-day values on hover and from the keyboard', async () => {
  const series = analyticsDays(7, (i) => ({ warns: i === 6 ? 1234567 : i, joins: i, leaves: i === 2 ? 3 : 0 }));
  const { panel } = await analyticsView({ summary: analyticsSummary(30, { series }) });
  const [enforcement, membership] = panel.querySelectorAll('svg[role="img"]');
  assertEnforcementScale(enforcement);
  const readout = panel.querySelector('#an-enforcement-readout');
  assert.equal(readout.getAttribute('aria-live'), 'polite');
  assert.equal(enforcement.getAttribute('aria-describedby'), 'an-enforcement-readout');
  assert.match(readout.textContent, /arrow keys/);
  for (const [key, text] of [['End', /Warnings 1,234,567/], ['ArrowLeft', /Warnings 5Bans 0/], ['Escape', /arrow keys/]]) {
    await fire(enforcement, 'keydown', { key });
    assert.match(readout.textContent, text, key);
  }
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
  assert.deepEqual(texts(membership, '.an-gridline text'), ['0', '2', '2', '4', '4', '6', '6']);
});

test('analytics shows member coverage as a badge, never as wrapped inline text', async () => {
  const gapAt = Date.UTC(2026, 10, 23, 12);
  for (const [coverage, badge, title, details] of [
    ['not_started', 'not imported'],
    ['importing', 'partial'],
    ['stalled', 'stalled', /No import progress.*Next attempt:/,
      { status_reason: 'No import progress', next_attempt_at: gapAt }],
    ['reconciling', 'reconciling', /reconnected at .+Discord reported the server as unavailable/,
      { reconciliation_reason: 'guild gateway unavailable', gap_at: gapAt }],
    ['uncertain', 'unverified', /reconnected at .+Discord connection was interrupted.*rate_limited/,
      { reconciliation_reason: 'gateway continuity interrupted', gap_at: gapAt, status_reason: 'rate_limited' }],
    ['complete', null],
  ]) {
    const members = { current: 10417, banned: 0, known: 10417, coverage, ...details };
    const { app, panel } = await analyticsView({ summary: analyticsSummary(30, { members }) });
    const tile = kpi(panel, 'Members');
    assert.equal(kpiValue(panel, 'Members'), '10.4k', coverage);
    assert.equal(tile.querySelector('.an-kpi-value').getAttribute('title'), '10,417');
    const badgeNode = tile.querySelector('.an-badge');
    assert.equal(badgeNode?.textContent ?? null, badge, coverage);
    if (title) assert.match(badgeNode.getAttribute('title'), title);
    if (coverage === 'not_started') {
      assert.equal(tile.querySelector('a').textContent, 'Import');
      assert.equal(tile.querySelector('a').getAttribute('href'), `?list=members&guild=${app.state.guildId}`);
    }
    assert.doesNotMatch(tile.querySelector('.an-kpi-body').textContent, /\(/);
  }
});

test('analytics shows unavailable instead of zeros when the read fails', async () => {
  const { panel } = await analyticsView({ read: async () => { throw new Error('offline'); } });
  assert.match(textOf(panel), /Trends unavailable/);
  for (const label of ['Members', 'Warnings', 'Leaves']) assert.equal(kpiValue(panel, label), '—', label);
  assert.equal(texts(panel, '.an-panel .an-empty').filter(text => text === 'Unavailable').length, 6);
});

test('analytics distinguishes missing daily data from observed zeros and single days', async () => {
  const { panel: missing } = await analyticsView({ summary: analyticsSummary(30, { series: [] }) });
  for (const id of ['an-enforcement', 'an-membership']) {
    const section = missing.querySelector(`[aria-labelledby="${id}"]`);
    assert.equal(section.querySelector('svg[role="img"]'), null, id);
    assert.match(section.querySelector('.an-empty').textContent, /No trend data in this range\./);
  }
  const { panel } = await analyticsView({ summary: analyticsSummary(30, {
    series: analyticsDays(30),
    previous: { warns: 0, bans: 0, automod: 0, mod_actions: 0, timeouts: 0, joins: null, leaves: null },
    top_rules: [], mod_action_kinds: [], moderators: [], heatmap: [], members: null,
  }) });
  assert.equal(kpiValue(panel, 'Members'), '—', 'missing directory is not zero');
  assert.equal(kpiValue(panel, 'Warnings'), '0');
  assert.equal(kpiDelta(panel, 'Joins'), null, 'no comparison without a recorded previous window');
  assert.equal(panel.querySelectorAll('svg .an-bar').length, 0);
  for (const id of ['an-enforcement', 'an-membership']) {
    assert.equal(panel.querySelectorAll(`[aria-labelledby="${id}"] .an-hit`).length, 30, 'zero-valued days remain charted');
  }
  assert.deepEqual(texts(panel, '.an-panel .an-empty'),
    ['No automod enforcement in this range.', 'No mod actions in this range.', 'No attributed mod actions in this range.']);
  assert.match(panel.querySelector('#an-heatmap-readout').textContent, /No enforcement actions in this range\./);
  for (const days of [1, 2, 6, 7, 29, 30]) {
    const series = analyticsDays(days, (i) => i % 2 === 0 ? { warns: 2, joins: 1 } : {});
    const { panel: trend } = await analyticsView({ summary: analyticsSummary(30, { series }) });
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

const chartHelpers = () => createChartHelpers({ React, mantine });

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

test('saved workspaces restore their server and tab in a fresh JS context', () => {
  for (const [tab, guildId, save] of [
    ['settings', '987654321098765433', ({ app }) => {
      Object.assign(app.state, { guildId: app.state.guilds[1].id, tab: 'settings' });
      app.persistWorkspace();
    }],
    ['cases', '987654321098765432', ({ app }) => {
      app.state.config = null;
      app.navigate('cases');
      assert.equal(app.state.tab, 'cases');
      app.persistWorkspace();
    }],
    ['members', '987654321098765433', ({ app, storage }) => {
      storage.set(app.workspaceKey(), JSON.stringify({ guildId: app.state.guilds[1].id, tab: 'members' }));
    }],
  ]) {
    const first = harness();
    save(first);
    const second = harness(undefined, first.storage);
    second.app.restoreWorkspace();
    assert.equal(second.app.state.guildId, guildId, tab);
    assert.equal(second.app.state.tab, tab);
  }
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

function templatesPanel(templates = []) {
  const h = harness();
  h.app.state.config = { templates };
  return h.app.tabTemplates();
}

// Opens one saved template in the workspace. `saved()` and `scope()` describe its last save.
function templateEditor(event, original, extra = {}) {
  let saved, scope;
  const config = () => ({ enrollment_id: 'e', templates: [{ event, effective: saved ?? original, ...extra }] });
  const h = harness(async (url, options) => {
    if (options.method === 'PUT' && url.endsWith(`/templates/${event}`)) ({ template: saved, scope } = JSON.parse(options.body));
    return response(url.endsWith('/config') ? config() : {});
  });
  h.app.state.config = config();
  h.app.navigate('templates');
  const card = () => h.document.querySelector('.template-card');
  return {
    h,
    card,
    input: () => card().querySelector('textarea'),
    preview: () => h.document.querySelector('.log-embed-description').textContent,
    save: () => clickButton(card(), 'Save'),
    saved: () => saved,
    scope: () => scope,
  };
}

test('template help describes bounded delete snippets without claiming history', () => {
  const panel = templatesPanel();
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
  const reference = templatesPanel().querySelector('.reference-panel');
  assert.deepEqual(texts(reference, '.template-variable-group h3'),
    ['Who, where and when', 'Messages', 'Moderation', 'Automod cleanup', 'Roles', 'Threads', 'Member details']);
  const rows = new Map([...reference.querySelectorAll('.template-variable-group tbody tr')]
    .map(tr => texts(tr, 'td'))
    .map(([name, meaning, example]) => [name, { meaning, example }]));
  assert.deepEqual(rows.get('{account_age}'), { meaning: 'How old the account is', example: '1w 1d' });
  assert.deepEqual(rows.get('{time}'), { meaning: 'When it happened, in UTC', example: 'Nov 09, 2026 • 22:35:54 UTC' });
  for (const name of ['user', 'guild', 'channel', 'time', 'message_url', 'after', 'attachments', 'content', 'mention', 'user_id', 'actor', 'reason', 'rule', 'action', 'count', 'duration', 'added', 'removed', 'role', 'role_id', 'role_name', 'detail', 'before_global', 'after_global', 'thread', 'thread_id', 'thread_name', 'notice', 'archived', 'locked', 'auto_archive', 'invitable', 'message_id']) {
    const row = rows.get(`{${name}}`);
    assert.ok(row?.meaning && row.example, `{${name}} has a meaning and an example`);
  }
  const firstGroup = textOf(reference.querySelector('.template-variable-group'));
  for (const name of ['{user}', '{guild}', '{channel}', '{time}']) assert.ok(firstGroup.includes(name), `first group lists ${name}`);
  assert.match(textOf(reference), /A variable marked \? isn't always filled in; point at it to see what shows instead\./);
});

test('template keystrokes update the edited field and its preview without rendering unrelated fields or the sidebar', async () => {
  const { app, document, measureDraftRenders } = harness();
  const counts = measureDraftRenders();
  app.state.config = { templates: [
    { event: 'member_join', effective: 'Saved join' },
    { event: 'member_leave', effective: 'Saved leave' },
  ] };
  app.state.me.is_bot_owner = true;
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
  const panel = templatesPanel(shipped.map(([event, text]) => ({ event, effective: text, shipped: text })));
  const cards = [...panel.querySelectorAll('.template-card')];
  assert.equal(cards.length, shipped.length);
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
  const cardFor = new Map(shipped.map(([event], index) => [event, cards[index]]));
  for (const [event, text] of shipped) {
    const chips = [...cardFor.get(event).querySelectorAll('.template-var-chip')];
    const names = chips.map(chip => chip.textContent.replace(/\?$/, ''));
    for (const used of new Set(text.match(/\{[a-z_]+\}/g))) assert.ok(names.includes(used), `${event} offers ${used}`);
    for (const universal of ['{guild}', '{time}', '{emoji}']) assert.ok(names.includes(universal), `${event} offers ${universal}`);
    const optional = chips.filter(chip => chip.classList.contains('template-var-optional'));
    for (const chip of optional) {
      assert.match(chip.title, /Not always filled in: \S/, `${event} ${chip.textContent} says what shows instead`);
    }
    assert.deepEqual(optional.map(chip => chip.textContent.replace(/^\{(.*)\}\?$/, '$1')).sort(), [...(conditional[event] || [])].sort(),
      `${event} marks exactly its conditional variables`);
  }
  const chipFor = (event, name) => [...cardFor.get(event).querySelectorAll('.template-var-chip')]
    .find(chip => chip.textContent.replace(/\?$/, '') === name);
  assert.ok(chipFor('member_join', '{account_age}'));
  for (const other of ['{message_url}', '{content}', '{actor}', '{thread}', '{role}']) {
    assert.equal(chipFor('member_join', other), undefined, `member_join does not offer ${other}`);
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
  const source = path => fs.readFileSync(new URL(`../../${path}`, import.meta.url), 'utf8');
  const cleanupNames = (text, pattern) => [...text.matchAll(pattern)].map(([, name]) => name);
  const bot = source('crates/bot/src/logging/cleanup_incident.rs');
  const summary = bot.slice(bot.indexOf('fn summary_vars('), bot.indexOf('pub(crate) async fn flush('));
  const keys = [...new Set(cleanupNames(summary, /"(cleanup_[a-z_]+)"/g))].sort();
  const documented = [...new Set(cleanupNames(source('docs/LOGGING-DATA.md'), /\{(cleanup_[a-z_]+)\}/g))].sort();
  assert.ok(keys.length > 0, 'the bot summary exposes grouped variables');
  assert.deepEqual(documented, keys, 'documentation matches the bot summary');
  const definition = source('src/templates.rs').split('pub const AUTOMOD_CLEANUP_VARIABLES')[1].split('];')[0];
  const optIn = cleanupNames(definition, /"(cleanup_[a-z_]+)"/g);
  assert.deepEqual([...optIn].sort(), keys, 'the shared opt-in list matches the bot summary');

  const template = [...keys.map(name => `{${name}}`), '{message_url}'].join(' · ');
  const panel = templatesPanel([
    { event: 'automod_delete', effective: template, cleanup_variables: optIn },
    { event: 'message_delete', effective: '{message_url}' },
  ]);
  const [automod, ordinary] = panel.querySelectorAll('.template-card');
  const groupedChips = (card) => texts(card, '.template-var-chip')
    .map(text => text.match(/^\{(cleanup_[a-z_]+)\}/)?.[1]).filter(Boolean).sort();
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
  const input = automod.querySelector('textarea');
  input.setSelectionRange(0, 0);
  await clickButton(automod, '{cleanup_total}');
  assert.equal(input.value, '{cleanup_total}' + template);
});

test('a cleanup sample chip preserves custom wording in preview and saves without a total chip', async () => {
  const original = 'I removed {message_url}. Sample: ';
  const { card, input, preview, save, saved } = templateEditor('automod_delete', original, { cleanup_variables: ['cleanup_sample'] });
  assert.doesNotMatch(preview(), /unavailable for grouped cleanup/);
  input().setSelectionRange(original.length, original.length);
  await clickButton(card(), '{cleanup_sample}');
  assert.equal(input().value, original + '{cleanup_sample}');
  assert.match(card().querySelector('.template-preview').textContent, /Grouped cleanup preview/);
  assert.equal(preview(), 'I removed unavailable for grouped cleanup. Sample: Repeated image caption');
  await save();
  assert.equal(saved(), original + '{cleanup_sample}');
  assert.match(preview(), /I removed unavailable for grouped cleanup/);
});

test('a variable chip inserts at the cursor as an unsaved edit that previews and saves', async () => {
  const { h, card, input, preview, save, saved } = templateEditor('member_join', 'Hi {user}!');
  const insert = async (name, expected, caret) => {
    await clickButton(card(), name);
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
  assert.equal(preview(), 'Hi 1w 1d123456789012345678Alice!');
  await save();
  assert.equal(saved(), 'Hi {account_age}{user_id}{user}!');
});

test('only the bot owner picks where a template is saved; anyone else saves for this server', async () => {
  const { h, card, save, scope } = templateEditor('member_join', 'Hi', { guild_override: 'Hi' });
  const viewAs = me => { Object.assign(h.app.state.me, me); h.app.renderTab(); };
  const picker = () => pickerLabelled(card(), 'Save to');
  viewAs({ is_bot_owner: true });
  const admin = picker().closest('section');
  assert.equal(admin?.getAttribute('aria-label'), 'Administrator');
  assert.match(textOf(admin), /This server has its own, which stays in use/);
  await chooseOption(picker(), 'Global');
  await save();
  assert.deepEqual([scope(), picker().value], ['global', 'guild']);
  for (const me of [{ preview: { profile: 'manage' } }, { preview: null, is_bot_owner: false }]) {
    viewAs(me);
    assert.doesNotMatch(textOf(card()), /Administrator|Save to/);
  }
  await save();
  assert.equal(scope(), 'guild');
});

test('workspace validates membership, tab, user identity and malformed storage', () => {
  const { app, storage } = harness();
  storage.set(app.workspaceKey(), JSON.stringify({ guildId: '0', tab: 'bogus' }));
  app.restoreWorkspace();
  assert.equal(app.state.guildId, app.state.guilds[0].id);
  assert.equal(app.state.tab, 'analytics');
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
