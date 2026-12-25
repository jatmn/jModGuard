import {
  React,
  assertPasswordManagerHints,
  fire,
  harness,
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

// Renders the Command Center panel for the selected server. `read` answers its requests.
async function analyticsView({ summary = analyticsSummary(), read = async () => response(summary) } = {}) {
  const h = harness(read);
  h.app.state.config = ANALYTICS_CONFIG;
  const panel = h.app.tabAnalytics();
  await settle();
  return { ...h, panel };
}

const kpiDelta = (panel, label) => kpi(panel, label).querySelector('.an-delta')?.textContent ?? null;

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
