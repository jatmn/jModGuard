import {
  fire,
  harness,
  openTooltip,
  response,
  settle,
  test,
  textOf,
} from '../frontend-state-harness.mjs';
import assert from '../frontend-test-assert.mjs';
import {
  PLATFORM_IDS,
  RESOURCE_NOW_MS,
  RESOURCE_TO,
  USAGE_NOW,
  button,
  clickButton,
  directoryServer,
  kpi,
  kpiValue,
  nav,
  ownerHarness,
  platformMembersPath,
  platformPage,
  platformSnapshot,
  readFailure,
  resourceCurrent,
  resourceHistory,
  resourcePoints,
  resourceSnapshot,
  setControl,
  switcherGuilds,
  unknownDatabase,
  usageDatabase,
  usageOverview,
  visibility,
} from './shared.mjs';

async function ownerView(tab, read) {
  const h = ownerHarness(read);
  await nav(h, tab);
  return h;
}

// Leaves each read pending until the test answers or refuses it.
function heldReads() {
  const reads = [];
  const hold = (url, options) => {
    const read = { url, options, ...Promise.withResolvers() };
    reads.push(read);
    return read.promise;
  };
  return { reads, hold };
}

async function answer(read, data) {
  read.resolve(response(data));
  await settle();
}

async function refuse(read, message) {
  read.reject(new Error(message));
  await settle();
}

const armedTimers = (h, delay) => [...h.timers].filter(([, timer]) => timer.delay === delay);

// Fires the timer armed for `delay` and moves the fixture clock with it. An interval stays armed.
async function runTimer(h, delay, repeating = false) {
  const armed = armedTimers(h, delay).find(([, timer]) => Boolean(timer.repeating) === repeating);
  assert.ok(armed, `expected an armed ${delay}ms timer`);
  const [id, timer] = armed;
  if (!repeating) h.timers.delete(id);
  h.advanceTime(delay);
  await timer.fn();
  await settle();
}

const usageCards = (h) => [...h.nodes.get('#content').querySelectorAll('.du-card')];

const usageFigures = (card) => [...card.querySelectorAll('.du-figures > *')].map(node => node.textContent);

const usageFacts = (card) => Object.fromEntries([...card.querySelectorAll('.du-facts > div')].map(row => [row.querySelector('dt').textContent, row.querySelector('dd').textContent]));

const metricLabels = (card) => [...card.querySelectorAll('.du-metric-label')].map(node => node.textContent);

test('Database Usage shows size, limit share, next threshold, health and freshness without expanding anything', async () => {
  const calls = [];
  const shared = usageDatabase({ id: 'a'.repeat(32), kind: 'guild', pages: 2351, free: 24 });
  const h = await ownerView('usage', async (url, options) => {
    calls.push([url, options.method]);
    if (url === '/api/database-usage') return response(usageOverview([usageDatabase(), shared, unknownDatabase()]));
    throw new Error(`unexpected fetch ${url}`);
  });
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
  assert.deepEqual(shareWidths(pages), [83.05, 16.95]);
  assert.match(textOf(core.querySelector('.du-metrics')), /98 used20 reusable of 118 × 4,096 B/);
  assert.match(textOf(core.querySelector('.du-metrics')), /No usage history available/, 'an older response has no series');

  assert.equal(guild.querySelector('.du-title').textContent, 'Shared guild database');
  assert.deepEqual(usageFigures(guild), ['9.63 MB allocated', '0.96% of 1,000 MB', '690.37 MB to pressure (700 MB)']);
  assert.deepEqual(metricLabels(guild), ['Pages', 'Snapshots', 'Trend']);
  const snapshots = guild.querySelectorAll('.du-share')[1];
  assert.equal(snapshots.getAttribute('aria-label'), 'Snapshot footprint estimate 0.40 MB of the 400 MB budget.');
  assert.equal(parseFloat(snapshots.querySelector('.du-share-part').style.width), 0.1);
  assert.match(textOf(guild.querySelector('.du-metrics')), /0\.40 MB of 400 MB budget \(0\.10%; conservative logical estimate\)/);

  for (const card of [core, guild, unknown]) {
    const details = card.querySelectorAll('details');
    assert.equal(details.length, 1);
    assert.equal(details[0].open, false);
    assert.equal(details[0].querySelector('summary').textContent, 'Details');
    assert.ok(details[0].contains(card.querySelector('.du-facts')));
    assert.doesNotMatch(textOf(details[0]), /Not measured or unknown|guard|sqlite_|Measurement source|Measurement capability|Probe status/);
  }
  assert.deepEqual(usageFacts(core), {
    'Operating state': 'Allocation is below the cleanup threshold',
    'Headroom to hard limit': '999.52 MB',
    'Reusable pages': '0.08 MB',
  });
  const guildFacts = usageFacts(guild);
  assert.equal(guildFacts.Capture, 'Active');
  assert.equal(guildFacts['Bot heartbeat age at check'], '4 s');
  assert.equal(guildFacts.Cleanup, 'Ran recently');
  assert.equal(guildFacts['Retained snapshots'], '12');
  assert.equal(guildFacts['Lost / expired / evicted'], '0 / 5 / 0');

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
  assert.equal(usageFacts(unknown).Measurement, 'Timed out');
});

test('Database Usage keeps the selected breakdown through two polls and charts each database separately', async () => {
  let polls = 0, detailReads = 0;
  const h = await ownerView('usage', async (url) => {
    if (url === '/api/database-usage/core') {
      detailReads++;
      const detail = usageDatabase();
      Object.assign(detail.usage, {
        breakdown_quality: 'measured', category_sampled_at: detail.usage.sampled_at,
        categories: { index_bytes: 40960 },
      });
      return response(detail);
    }
    assert.equal(url, '/api/database-usage');
    const databases = [usageDatabase({ pages: 118 + polls * 100 }), usageDatabase({ id: 'a'.repeat(32), kind: 'guild', pages: 800 - polls * 50 })];
    for (const db of databases) {
      const sampled = USAGE_NOW - 120 + polls * 60;
      db.usage.sampled_at = db.measurement.sampled_at = db.measurement.last_success_at = sampled;
      db.allocation_history = [
        { sampled_at: sampled - 60, allocated_bytes: db.usage.allocated_bytes + (db.kind === 'core' ? -100 : 50) * 4096 },
        { sampled_at: sampled, allocated_bytes: db.usage.allocated_bytes },
      ];
    }
    polls++;
    return response(usageOverview(databases));
  });
  const [core, guild] = usageCards(h);
  for (const card of [core, guild]) await fire(card.querySelector('summary'), 'click');
  await fire(core.querySelector('details button'), 'click');
  assert.match(usageFacts(core).Indexes, /^0\.04 MB/);
  for (let minute = 1; minute <= 2; minute++) {
    await runTimer(h, 60000);
    const [current, shared] = usageCards(h);
    assert.ok(current.querySelector('details').open && shared.querySelector('details').open);
    assert.match(usageFacts(current).Indexes, /^0\.04 MB \(8\.47%/, 'category percentages use their own measurement');
    assert.equal(usageFacts(shared).Indexes, undefined);
  }
  assert.equal(polls, 3);
  assert.equal(detailReads, 1);
  assert.equal(usageFigures(core)[0], '1.30 MB allocated');
  assert.match(usageFacts(core).Breakdown, /0\.48 MB.*4 min ago/);
  for (const [card, expected] of [[core, '0.89 MB to 1.30 MB'], [guild, '3.07 MB to 2.87 MB']]) {
    const trend = card.querySelector('.du-metric:last-child');
    assert.equal(trend.querySelector('svg polyline').getAttribute('points').split(' ').length, 2);
    assert.ok(trend.textContent.includes(expected));
    assert.match(trend.textContent, /1 min/);
  }
});

const platformHistory = ({ members, ...history }) => history;

const platformReply = (url, snapshot) => response(url === platformMembersPath ? snapshot.members : platformHistory(snapshot));

const platformPanel = (h, title) => [...platformPage(h).querySelectorAll('.an-panel')].find((panel) => panel.querySelector('.an-panel-title').textContent === title);

const platformServers = (h) => [...platformPanel(h, 'Servers').querySelectorAll('tbody tr')].map((row) => row.querySelector('.pa-server-name')?.textContent ?? row.textContent);

test('Platform analytics shows history while directory totals are delayed and refreshes totals only on request', async () => {
  const { reads: memberReads, hold: readDirectory } = heldReads();
  const historyReads = [];
  const snapshot = platformSnapshot();
  const h = await ownerView('platform-analytics', async (url, options) => {
    assert.equal(options.method, 'POST');
    if (url === platformMembersPath) return readDirectory();

    const query = new URL(url, 'https://ui.example.test').searchParams;
    const days = Number(query.get('days'));
    historyReads.push(days);
    // The legacy response cannot return its history until the directory read ends.
    if (query.get('include_members') !== 'false') return readDirectory();
    return response(platformHistory(platformSnapshot(days)));
  });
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
  await answer(memberReads[0], snapshot.members);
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
  await answer(memberReads[1], { status: 'unavailable' });
  assert.equal(kpiValue(page, 'Warnings'), '5');
  assert.equal(kpiValue(page, 'Members'), '—');
  assert.match(page.querySelector('#platform-members-status').textContent, /Member totals are unavailable/);

  await fire(refresh, 'click');
  assert.equal(memberReads.length, 3);
  await answer(memberReads[2], { ...snapshot.members, status: 'complete', current: 51, guilds_unavailable: 0, guilds_incomplete: 0 });
  assert.equal(kpiValue(page, 'Members'), '51');
  assert.equal(page.querySelector('#platform-members-status'), null);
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
  const h = await ownerView('platform-analytics', async (url) => {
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

test('Platform analytics retains totals, charts and rows through refresh failures and recovers', async () => {
  const { reads: pending, hold } = heldReads();
  const snapshot = platformSnapshot();
  const h = await ownerView('platform-analytics', async (url, options) => url === platformMembersPath
    ? platformReply(url, snapshot)
    : hold(url, options));
  await answer(pending[0], platformHistory(snapshot));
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
  await refuse(pending[1], 'offline');
  assertRetained();
  assert.match(h.nodes.get('#platform-analytics-status').textContent, /refresh failed: offline.*stale/i);
  assert.match(h.nodes.get('#platform-members-status').textContent, /1 counted server has incomplete member-directory coverage/);
  await fire(h.nodes.get('#refresh-platform-analytics'), 'click');
  assertRetained();
  assert.match(h.nodes.get('#platform-analytics-status').textContent, /refresh failed: offline.*stale/i, 'retained figures remain stale while retrying');
  assert.ok(h.nodes.get('#platform-analytics-status').classList.contains('alert-warning'));
  await runTimer(h, 30000);
  assert.equal(pending[2].options.signal.aborted, true);
  await refuse(pending[2], 'aborted');
  assertRetained();
  assert.match(h.nodes.get('#platform-analytics-status').textContent, /timed out.*stale/i);
  await fire(h.nodes.get('#refresh-platform-analytics'), 'click');
  assertRetained();
  assert.match(h.nodes.get('#platform-analytics-status').textContent, /timed out.*stale/i, 'a timeout warning also survives the pending retry');
  await answer(pending[3], platformHistory({ ...snapshot, servers: 4 }));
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
  const h = await ownerView('platform-analytics', async url => {
    if (fail) throw new Error('offline');
    return platformReply(url, { servers: 0, series: [], guilds: [], members: { status: 'complete', servers: 0, current: 0, known: 0, by_guild: {} } });
  });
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

test('Database Usage polls only while visible, coalesces refreshes, ages retained samples and cleans up on exit', async () => {
  const { reads, hold } = heldReads();
  const h = await ownerView('usage', async (url) => url === '/api/database-usage' ? hold() : response({ servers: [] }));
  const card = () => usageCards(h)[0];
  const poll = () => armedTimers(h, 60000);
  await fire(h.nodes.get('#refresh-usage'), 'click');
  assert.equal(reads.length, 1, 'an overlapping refresh shares the read in flight');
  await answer(reads[0], usageOverview([usageDatabase()]));
  assert.equal(usageFigures(card())[0], '0.48 MB allocated');
  assert.equal(card().dataset.usageStale, undefined);
  assert.equal(poll().length, 1, 'one poll follows the completed overview');
  await runTimer(h, 60000);
  assert.equal(reads.length, 2, 'the visible page refreshes after one minute');
  await fire(h.nodes.get('#refresh-usage'), 'click');
  assert.equal(reads.length, 2, 'manual refresh shares the pending poll');
  assert.equal(poll().length, 0, 'no next poll while a read is pending');
  await refuse(reads[1], 'offline');
  assert.match(card().querySelector('.du-chip').textContent, /Measured 3 min ago/);
  assert.equal(card().dataset.usageStale, '1');
  assert.equal(poll().length, 1, 'a failed poll schedules a bounded retry');
  visibility(h, 'hidden');
  await settle();
  assert.equal(poll().length, 0, 'hiding the page clears the timer');
  h.advanceTime(600000);
  visibility(h, 'visible');
  await settle();
  assert.equal(reads.length, 3, 'visibility restoration immediately refreshes');
  assert.match(card().querySelector('.du-chip').textContent, /Measured 13 min ago/, 'age advances even while the new read is pending');
  await answer(reads[2], usageOverview([usageDatabase()]));
  assert.equal(card().dataset.usageStale, undefined);
  assert.equal(poll().length, 1);
  const pendingTimer = poll()[0][1];
  // Bot servers revalidates its own cached list while visible; leave for a page that does not.
  await nav(h, 'resources');
  assert.equal(poll().length, 0);
  assert.equal(h.documentListeners.has('visibilitychange'), false);
  await pendingTimer.fn();
  assert.equal(reads.length, 3, 'an already queued callback cannot read after unmount');
});

for (const retained of [false, true]) test(`Database Usage ignores a hidden overview completion with ${retained ? 'retained stale figures' : 'no previous sample'}`, async () => {
  const { reads, hold } = heldReads();
  const h = await ownerView('usage', (url, options) => {
    assert.equal(url, '/api/database-usage');
    assert.equal(options.method, 'POST');
    return hold();
  });
  if (retained) {
    await answer(reads.shift(), usageOverview([usageDatabase()]));
    await fire(h.nodes.get('#refresh-usage'), 'click');
    await refuse(reads.shift(), 'usage unavailable');
    const [card] = usageCards(h);
    assert.equal(card.dataset.usageStale, '1');
    assert.match(textOf(card), /Stale: the latest usage refresh failed/);
    assert.equal(usageFigures(card)[0], '0.48 MB allocated', 'the last successful figures remain');
    assert.match(h.nodes.get('#usage-status').textContent,
      /Usage refresh failed: usage unavailable\. The figures below are from the last successful response\./);
    await fire(h.nodes.get('#refresh-usage'), 'click');
  }
  const previousCards = h.nodes.get('#usage-cards').textContent;
  const previousError = h.nodes.get('#usage-status')?.textContent;
  visibility(h, 'hidden');
  await answer(reads.shift(), usageOverview([usageDatabase({ pages: 200 })]));
  assert.equal(h.nodes.get('#usage-cards').textContent, previousCards, 'a hidden completion must not paint or replace cards');
  assert.equal(h.nodes.get('#usage-status')?.textContent, previousError, 'a hidden completion must not clear a retained error');
  assert.equal(armedTimers(h, 60000).length, 0, 'no polling while hidden');
  visibility(h, 'visible');
  await settle();
  assert.equal(reads.length, 1, 'returning to the page starts a new overview read');
  await answer(reads.shift(), usageOverview([usageDatabase({ pages: 300 })]));
  assert.equal(usageFigures(usageCards(h)[0])[0], '1.23 MB allocated', 'only the new visible response is applied');
  assert.equal(usageCards(h)[0].dataset.usageStale, undefined);
  assert.equal(h.nodes.get('#usage-status'), null);
  assert.equal(armedTimers(h, 60000).length, 1, 'visible polling resumes');
});

const resourceCards = (h) => [...h.nodes.get('#content').querySelectorAll('.br-card')];

const resourceMetricValue = (card, label) => [...card.querySelectorAll('.br-metric')]
  .find((metric) => metric.querySelector('.du-metric-label').textContent === label).querySelector('.br-value').textContent;

const resourceFact = (card, label) => [...card.querySelectorAll('.du-facts > div')]
  .find((row) => row.querySelector('dt').textContent === label)?.querySelector('dd').textContent;

const resourceTileValue = (h, label) => [...h.nodes.get('#content').querySelectorAll('.br-kpi')]
  .find((tile) => tile.querySelector('.an-kpi-label').textContent === label).querySelector('.an-kpi-value').textContent;

// Every request serves the latest `snapshot()`, so a test can change what Refresh returns.
const resourcesView = (snapshot) => ownerView('resources', async () => response(snapshot()));

const refreshResources = (h) => fire(h.nodes.get('#refresh-resources'), 'click');

const bunnyProvider = (fields) => ({ status: 'configured', month: '2026-11', ...fields });

const bunnyCosts = (h) => h.nodes.get('#content').querySelector('[aria-labelledby="resources-bunny-costs"]');

const shareWidths = (bar) => [...bar.querySelectorAll('.du-share-part')].map(part => parseFloat(part.style.width));

const ownerResourcePath = '/api/owner/resources?range=24h';

const workspaceConfigPath = guild => `/api/guilds/${guild.id}/config`;

const workspaceAnalyticsPath = guild => `/api/guilds/${guild.id}/analytics?days=30`;

// Signs in, serves `reads` by path and records every other request as a write. A write
// handler can change what the next read returns; without one, a write is unexpected.
async function signedInView({ me, reads, write, confirm }) {
  const writes = [];
  const h = harness(async (url, options) => {
    const read = { '/api/me': () => response(me()), ...reads }[url];
    if (read) {
      assert.equal(options.method, 'POST', url);
      return read();
    }
    assert.ok(write, `unexpected request ${url}`);
    writes.push([options.method, url, options.body && JSON.parse(options.body)]);
    return write(url) ?? response({ changed: true });
  }, new Map(), new Map(), confirm);
  await h.app.init();
  await settle();
  return { h, content: h.nodes.get('#content'), writes };
}

const applicant = (fields = {}) => ({ user: { id: '42' }, guilds: [], can_request_server_enrollment: true, ...fields });

const enrollmentView = ({ enrollments, ...options }) => signedInView({
  me: applicant,
  reads: { '/api/server-enrollments': enrollments },
  ...options,
});

test('Server approvals disables server approval until the matching admin request is approved', async () => {
  const user = '42', guild = '9007199254740995';
  const application = { user_id: user, request_id: 'admin-request' };
  const server = { user_id: user, guild_id: guild, guild_name: 'Starting community', request_id: 'server-request' };
  let adminApproved = false;
  const { content, writes } = await signedInView({
    me: () => ({ user: { id: '99' }, guilds: [], is_system_admin: true, can_request_server_enrollment: true }),
    reads: {
      '/api/server-enrollments/pending': () => response({
        admin_requests: adminApproved ? [] : [application],
        requests: [{ ...server, needs_admin_approval: !adminApproved }],
      }),
    },
    write: (url) => { adminApproved ||= url.endsWith('/approve'); },
  });
  const approvals = () => [...content.querySelectorAll('button')].filter(btn => btn.textContent === 'Approve');
  assert.deepEqual(approvals().map(button => button.disabled), [false, true]);
  assert.match(content.textContent, /Approve the server admin request first/);
  await fire(approvals()[0], 'click');
  await settle();
  assert.deepEqual(approvals().map(button => button.disabled), [false]);
  await clickButton(content, 'Deny');
  assert.deepEqual(writes, [
    ['POST', `/api/server-admin-requests/${user}/approve`, { request_id: application.request_id }],
    ['POST', `/api/server-enrollments/${guild}/deny`, { request_id: server.request_id }],
  ]);
});

test('Your servers search preserves the selected order across locale and rank ties', async () => {
  const servers = ['école Nord', 'Ecole Nord', 'École Sud', 'Atelier Nord', 'ATELIER nord', '東京'].map((name, i) => ({
    id: String([70, 20, 50, 80, 10, 60][i]), name,
    status: i % 2 ? 'pending' : 'not_enrolled', can_request: i % 2 === 0,
    member_count: [null, 12, 0, 12, null, 0][i],
  }));
  const { h, content: page } = await enrollmentView({ enrollments: () => response({ managed_servers: servers, requests: [] }) });
  const rankings = h.measureManagedServerRankings();
  const select = page.querySelector('select[aria-label="Sort servers"]');
  const search = page.querySelector('input[aria-label="Search servers by name"]');
  for (const mode of ['name', 'actionable', 'status', 'members']) {
    await setControl(select, mode, 'change');
    const rankingsBeforeTyping = rankings();
    assert.ok(rankingsBeforeTyping > 0);
    for (const text of ['nord', ' ÉCOLE ', '東京', 'absent', '']) {
      await setControl(search, text);
      const expected = servers.filter(row => row.name.toLowerCase().includes(text.trim().toLowerCase()));
      const rank = row => {
        if (mode === 'members') return row.member_count === null ? Infinity : -row.member_count;
        if (mode === 'status') return Number(row.status !== 'pending');
        if (mode === 'actionable') return Number(!row.can_request);
        return 0;
      };
      expected.sort((a, b) => rank(a) - rank(b)
        || a.name.localeCompare(b.name, undefined, { sensitivity: 'base' })
        || a.id.localeCompare(b.id));
      const names = [...page.querySelectorAll('.sf-enrollment-name')].map(node => node.textContent);
      assert.deepEqual(names, expected.map(row => row.name), mode + ' ' + text);
      assert.equal(rankings(), rankingsBeforeTyping, 'typing only filters the current ranking');
    }
  }
});

test('a system admin without a server admin grant can add a bot server', async () => {
  const installUrl = 'https://discord.com/oauth2/authorize?client_id=123456789012345678';
  let granted = true;
  let observed = false;
  let directoryUnavailable = false;
  let revokedReads = 0;
  let overlappingProfileReads = 0;
  const earlierProfile = Promise.withResolvers();
  const pendingProfile = Promise.withResolvers();
  const firstDenial = Promise.withResolvers();
  const pendingDirectory = Promise.withResolvers();
  const profile = () => response({
    user: { id: '42' }, guilds: [], is_bot_owner: false, is_system_admin: granted,
    can_enroll_server: !granted, can_request_server_enrollment: true, install_url: granted ? installUrl : null,
    role_discovery_incomplete: granted,
  });
  const previouslyGranted = profile();
  const denied = readFailure(403, 'bot owner or system admin required');
  const h = harness(async (url, options) => {
    assert.equal(options.method, 'POST');
    if (url === '/api/me') {
      if (granted) return profile();
      overlappingProfileReads++;
      return overlappingProfileReads === 1 ? earlierProfile.promise : pendingProfile.promise;
    }
    if (url === '/api/server-enrollments/pending') return response({ requests: [] });
    if (url === '/api/server-enrollments') return response({ requests: [], guilds: [] });
    if (url === '/api/owner-servers') {
      if (granted && directoryUnavailable) return readFailure(503, 'directory unavailable');
      if (granted) return response({ servers: observed ? [directoryServer] : [] });
      revokedReads++;
      return revokedReads === 1 ? firstDenial.promise : pendingDirectory.promise;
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
  await clickButton(content, 'Refresh');
  assert.match(content.textContent, /Alpha/);
  assert.doesNotMatch(content.textContent, /Actions|Manage server access/);
  assert.equal(content.querySelector('button[aria-label="Remove"]'), null);

  directoryUnavailable = true;
  await clickButton(content, 'Refresh');
  assert.match(content.textContent, /directory unavailable/);
  assert.equal(content.querySelector('a[aria-label^="Add server"]')?.getAttribute('href'), installUrl,
    'directory data failure leaves the current system admin able to install');

  granted = false;
  try {
    await clickButton(content, 'Refresh');
    await clickButton(h.document, 'Retry server discovery');
    assert.equal(overlappingProfileReads, 1);
    firstDenial.resolve(denied);
    await settle();
    assert.equal(overlappingProfileReads, 2);
    assert.equal(content.querySelector('a[aria-label^="Add server"]'), null);
    earlierProfile.resolve(previouslyGranted);
    await settle();
    await clickButton(content, 'Refresh');
    assert.equal(revokedReads, 2);
    assert.equal(content.querySelector('a[aria-label^="Add server"]'), null,
      'a pending directory read cannot restore the link before authorization is confirmed');
  } finally {
    firstDenial.resolve(denied);
    earlierProfile.resolve(previouslyGranted);
    pendingDirectory.resolve(denied);
    pendingProfile.resolve(profile());
    await settle();
  }
  assert.equal(botServersTab(), null);
  assert.equal(content.querySelector('a[aria-label^="Add server"]'), null);
});

function restoreResourcesFixture(guilds, configRead, preview = false, identity = {}) {
  const calls = [];
  const user = { id: '123456789012345678' };
  const h = harness(async (url, options) => {
    calls.push({ url, method: options.method, headers: options.headers });
    if (url === '/api/me') return response({ user, guilds, is_bot_owner: true, preview, ...identity });
    if (url === ownerResourcePath) return response(resourceSnapshot());
    if (url.endsWith('/config')) return configRead(url);
    if (url.endsWith('/analytics?days=30')) return response({});
    throw new Error(`unexpected request ${url}`);
  });
  if (preview) h.session.set('jmodguard_preview', 'fixture-preview');
  h.storage.set(h.app.workspaceKey(), JSON.stringify({ guildId: guilds[0]?.id, tab: 'resources' }));
  return { h, calls, urls: () => calls.map(({ url }) => url) };
}

// Startup restores Bot Resources from the owner read alone, whatever the server configuration does.
async function openRestoredResources(guilds, configRead) {
  const fixture = restoreResourcesFixture(guilds, configRead);
  const startup = fixture.h.app.init();
  await settle();
  assert.deepEqual(fixture.urls(), ['/api/me', ownerResourcePath]);
  await startup;
  assert.equal(fixture.h.nodes.get('#content h2')?.textContent, 'Bot Resources');
  return fixture;
}

// An access list whose next read can fail, or stay pending until the test answers it.
function accessList(rows) {
  const list = { rows, failure: null, held: null };
  list.read = () => {
    if (list.failure) return readFailure(503, list.failure);
    const { held } = list;
    list.held = null;
    return held?.promise ?? response(rows());
  };
  return list;
}

// A scheduled read that returns the same rows leaves the keyboard on the reviewed action.
async function assertReadKeepsFocus(h, list, action, startRead) {
  action.focus();
  const held = Promise.withResolvers();
  list.held = held;
  await startRead();
  assert.equal(list.held, null, 'the page started its scheduled read');
  assert.ok(h.document.activeElement === action, 'a pending read preserves focus');
  await answer(held, list.rows());
  assert.ok(h.document.activeElement === action, 'refreshing the same row preserves focus');
}

test('a system admin can grant and approve enrollment without an owner workspace', async () => {
  const userId = '9007199254740997';
  const guildId = '9007199254740999';
  const requestId = 'a'.repeat(32);
  const request = { guild_id: guildId, user_id: userId, guild_name: 'Enrolling server', request_id: requestId };
  let pending = false;
  const queue = accessList(() => ({ requests: pending ? [request] : [] }));
  const { h, content, writes } = await signedInView({
    me: () => ({ user: { id: '42' }, guilds: [], is_bot_owner: false, is_system_admin: true }),
    reads: { '/api/server-enrollments/pending': queue.read },
    write: (url) => {
      if (!url.endsWith('/approve')) return;
      pending = false;
      queue.failure = 'Approval queue temporarily unavailable';
    },
  });
  assert.equal(content.querySelector('h2').textContent, 'Server approvals');
  assert.match(content.textContent, /No requests awaiting approval/);
  const returnAfterInterval = async () => {
    visibility(h, 'hidden');
    h.advanceTime(180000);
    visibility(h, 'visible');
    await settle();
  };
  pending = true;
  await returnAfterInterval();
  assert.match(content.textContent, /Enrolling server/, 'returning after the refresh interval reads new requests');
  for (const ownerTab of ['server-admins', 'system-admins']) {
    assert.equal(h.nodes.get(`#tabs [data-tab="${ownerTab}"]`), null);
  }
  assert.equal(h.document.querySelector('a[href="/administration/index.html"]'), null);
  await setControl(content.querySelector('input'), userId);
  await clickButton(content, 'Grant access');
  const grant = ['POST', '/api/server-admins/grant', { user_id: userId }];
  assert.deepEqual(writes, [grant], 'the grant is sent before any approval');
  const approve = button(content, 'Approve');
  await assertReadKeepsFocus(h, queue, approve, returnAfterInterval);
  await fire(approve, 'click');
  assert.deepEqual(writes, [grant, ['POST', `/api/server-enrollments/${guildId}/approve`, { request_id: requestId }]]);
  assert.match(content.querySelector('[role="alert"]')?.textContent ?? '', /Approval queue temporarily unavailable/);
  assert.equal(button(content, 'Approve'), null, 'a failed refresh leaves no stale approval action');
  queue.failure = null;
  await clickButton(content, 'Refresh');
  assert.match(content.textContent, /No requests awaiting approval/);
});

test('restored Bot Resources defers a slow guild configuration until Command Center opens', async () => {
  const [guild] = switcherGuilds;
  const config = Promise.withResolvers();
  const { h, calls, urls } = await openRestoredResources([guild], () => config.promise);

  await fire(h.nodes.get('#hub-nav [data-hub="command"]'), 'click');
  assert.deepEqual(urls(), ['/api/me', ownerResourcePath, workspaceConfigPath(guild)]);
  assert.match(h.nodes.get('#content').textContent, /Loading your workspace/);
  await answer(config, { enrollment_id: 'guild-membership' });
  const analytics = calls.filter(({ url }) => url === workspaceAnalyticsPath(guild));
  assert.equal(analytics.length, 1);
  assert.equal(analytics[0].method, 'POST');
  assert.equal(analytics[0].headers['x-jmodguard-enrollment'], 'guild-membership');
});

for (const switchServer of [false, true]) {
  test(`Bot Resources stays mounted when delayed guild config arrives ${switchServer ? 'after a server switch' : 'for the same server'}`, async () => {
    const [first, second] = switcherGuilds;
    const pending = Promise.withResolvers();
    const { h, calls, urls } = await openRestoredResources([first, second], url => url === workspaceConfigPath(first)
      ? pending.promise : response({ enrollment_id: 'second-membership' }));

    await fire(h.nodes.get('#hub-nav [data-hub="command"]'), 'click');
    assert.equal(urls().at(-1), workspaceConfigPath(first));
    await fire(h.nodes.get('#tabs [data-tab="resources"]'), 'click');
    assert.equal(h.nodes.get('#content h2')?.textContent, 'Bot Resources');
    const ownerCalls = urls().slice();
    if (switchServer) {
      await fire(h.document.querySelectorAll('.sf-rail-guilds .sf-srv-btn')[1], 'click');
      assert.equal(h.app.state.guildId, second.id);
      assert.equal(h.nodes.get('#workspace-name').textContent, second.name);
      assert.equal(h.nodes.get('#content h2').textContent, 'Command Center');
      await fire(h.nodes.get('#tabs [data-tab="resources"]'), 'click');
    }
    const beforeResponse = urls().slice();
    const mountedHeader = h.nodes.get('#content h2');
    await answer(pending, { enrollment_id: 'first-membership' });
    assert.deepEqual(urls(), beforeResponse);
    assert.equal(mountedHeader.textContent, 'Bot Resources');
    assert.equal(h.nodes.get('#content h2'), mountedHeader);

    await fire(h.nodes.get('#hub-nav [data-hub="command"]'), 'click');
    const targetGuild = switchServer ? second : first;
    const afterUrls = urls().slice(ownerCalls.length);
    if (switchServer) assert.equal(afterUrls[0], workspaceConfigPath(second));
    assert.ok(afterUrls.includes(workspaceAnalyticsPath(targetGuild)));
    const analyticsCall = calls.slice(ownerCalls.length).find(({ url }) => url === workspaceAnalyticsPath(targetGuild));
    assert.equal(analyticsCall.headers['x-jmodguard-enrollment'], switchServer ? 'second-membership' : 'first-membership');
  });
}

test('retrying server discovery on Bot Resources defers a fresh enrollment until Command Center opens', async () => {
  const [guild] = switcherGuilds;
  const identity = { role_discovery_incomplete: true };
  let enrollment = 'old-membership';
  const { h, calls, urls } = restoreResourcesFixture(
    [guild], () => response({ enrollment_id: enrollment }), false, identity,
  );
  await h.app.init();
  await fire(h.nodes.get('#hub-nav [data-hub="command"]'), 'click');
  await settle();
  const firstSummary = calls.find(({ url }) => url === workspaceAnalyticsPath(guild));
  assert.equal(firstSummary.headers['x-jmodguard-enrollment'], 'old-membership');
  await fire(h.nodes.get('#tabs [data-tab="resources"]'), 'click');

  enrollment = 'replacement-membership';
  identity.role_discovery_incomplete = false;
  const beforeRetry = calls.length;
  await clickButton(h.document, 'Retry server discovery');
  await settle();
  const discoveryCalls = urls().slice(beforeRetry).filter(url => url === '/api/me' || url === workspaceConfigPath(guild));
  assert.deepEqual(discoveryCalls, ['/api/me']);

  const beforeCommandCenter = calls.length;
  await fire(h.nodes.get('#hub-nav [data-hub="command"]'), 'click');
  await settle();
  const afterCalls = calls.slice(beforeCommandCenter);
  assert.equal(afterCalls[0].url, workspaceConfigPath(guild));
  const freshSummary = afterCalls.find(({ url }) => url === workspaceAnalyticsPath(guild));
  assert.ok(freshSummary);
  assert.equal(freshSummary.headers['x-jmodguard-enrollment'], 'replacement-membership');
});

test('restored Bot Resources honors preview permissions and owner sessions without servers', async () => {
  const [guild] = switcherGuilds;
  const preview = restoreResourcesFixture([{ ...guild, access: 'dashboard' }], () => response({ enrollment_id: 'preview-membership' }), true);
  await preview.h.app.init();
  await settle();
  assert.ok(preview.urls().includes('/api/me'));
  assert.ok(preview.urls().includes(workspaceConfigPath(guild)));
  assert.ok(preview.urls().includes(workspaceAnalyticsPath(guild)));
  assert.ok(!preview.urls().some(url => /owner|database-usage|platform/.test(url)));
  assert.ok(preview.calls.every(({ headers }) => headers['x-jmodguard-preview'] === 'fixture-preview'));
  assert.equal(preview.h.nodes.get('#tabs [data-tab="resources"]'), null);
  assert.ok(preview.h.nodes.get('#preview-banner'));

  const owner = await openRestoredResources([], () => { throw new Error('no selected server'); });
  assert.equal(owner.h.nodes.get('#workspace-name').textContent, 'Your servers');
});

test('Bot Resources shows both processes on the status CPU basis with activity and cost drivers', async () => {
  const calls = [];
  const snapshot = resourceSnapshot();
  snapshot.processes.api.history.per_minute.db_ops = 2;
  snapshot.processes.bot.history.totals.db_primary_begin_timeouts = 31;
  snapshot.processes.bot.history.breakdowns.db_primary_begin_ms = [['>5s', 9], ['<=1s', 8], ['<=5s', 7], ['<=50ms', 6], ['<=250ms', 5], ['<=10ms', 4]];
  snapshot.processes.api.history.breakdowns.db_primary_begin_ms = [['<=5s', 4], ['<=250ms', 3]];
  const h = await ownerView('resources', async (url, options) => {
    calls.push([url, options.method]);
    return response(snapshot);
  });
  assert.deepEqual(calls, [['/api/owner/resources?range=24h', 'POST']], 'one owner read');
  const page = h.nodes.get('#content');
  assert.equal(page.querySelector('.page-header h2').textContent, 'Bot Resources');
  assert.equal(page.querySelector('[aria-label="Last 24 hours"]').getAttribute('aria-pressed'), 'true');
  const [bot, api] = resourceCards(h);
  assert.equal(bot.querySelector('.du-title').textContent, 'Bot');
  assert.equal(api.querySelector('.du-title').textContent, 'API');
  assert.equal(bot.querySelector('.du-health').textContent, 'Ready');
  assert.equal(resourceMetricValue(bot, 'CPU'), '12.5% of one CPU');
  assert.match(textOf(bot.querySelector('.br-metric')), /2 schedulable CPUs/);
  assert.equal(resourceMetricValue(api, 'Memory'), '244.14 MiB of 488.28 MiB (50.0%)');
  assert.match(textOf(api), /Excludes reclaimable cache/);
  assert.match(textOf(api), /peak 286\.1 MiB in last 24 hours/);
  assert.equal(resourceFact(bot, 'Commit'), '0123456789ab');
  assert.equal(resourceFact(bot, 'Pod'), 'pod-7');
  assert.equal(resourceFact(bot, 'Uptime'), '3 h 0 min');
  assert.equal(resourceFact(bot, 'Restarts in last 24 hours'), '1');
  assert.doesNotMatch(textOf(bot), /Container filesystem|Not measured/);
  assert.equal(resourceFact(bot, 'Temporary files'), '4.1 KB of 64.0 MB in /tmp');
  assert.ok(button(bot, 'Database Usage'), 'links to Database Usage for database size');
  assert.equal(resourceTileValue(h, 'Gateway/min'), '12.0');
  assert.equal(resourceTileValue(h, 'Discord 429s'), '2');
  assert.equal(resourceTileValue(h, 'Shard latency'), '45 ms');
  assert.equal(resourceTileValue(h, 'Lease gen.'), '9');
  assert.equal(resourceTileValue(h, 'Guilds'), '3');
  assert.equal(resourceTileValue(h, 'Capture queue'), '2 · 2.0 KB');
  assert.equal(resourceTileValue(h, 'Requests/min'), '4.00');
  assert.equal(resourceTileValue(h, 'p50 latency'), '<= 25 ms');
  assert.equal(resourceTileValue(h, 'p95 latency'), '<= 100 ms');
  assert.equal(resourceTileValue(h, 'Active sessions'), '1');
  assert.equal(resourceTileValue(h, 'OAuth 429s'), '1');
  const ranks = (label, section = page) => [...section.querySelector(`ol[aria-label="${label}"]`).querySelectorAll('li')]
    .map((row) => [row.querySelector('.an-rank-label').textContent, row.querySelector('.an-rank-count').textContent]);
  assert.deepEqual(ranks('Discord requests by route'), [['/users/@me/guilds', '40'], ['/users/@me', '20']]);
  assert.deepEqual(ranks('Discord 429s by route'), [['/users/@me/guilds', '2']]);
  const costs = page.querySelector('[aria-labelledby="resources-costs"]');
  assert.equal(costs.querySelector('table'), null);
  assert.doesNotMatch(textOf(costs), /rows read/i);
  const botCosts = costs.querySelector('.an-kpis[aria-label="Bot cost drivers"]');
  const apiCosts = costs.querySelector('.an-kpis[aria-label="API cost drivers"]');
  assert.equal(kpiValue(botCosts, 'DB trips/min'), '20.0');
  assert.equal(kpiValue(apiCosts, 'DB trips/min'), '2.00');
  assert.equal(kpiValue(botCosts, 'BEGIN timeouts'), '31');
  assert.equal(kpiValue(apiCosts, 'BEGIN timeouts'), '0');
  assert.equal(kpi(botCosts, 'Response bytes'), undefined);
  assert.equal(kpiValue(apiCosts, 'Response bytes'), '200.0 KB/min');
  const details = costs.querySelector('details');
  const summary = details.querySelector('summary');
  assert.match(summary.textContent, /code path.*BEGIN latency/);
  assert.equal(details.open, false);
  await fire(summary, 'click');
  assert.equal(details.open, true);
  assert.deepEqual(ranks('Bot primary BEGIN latency', details), [['<=10ms', '4'], ['<=50ms', '6'], ['<=250ms', '5'], ['<=1s', '8'], ['<=5s', '7'], ['>5s', '9']]);
  assert.deepEqual(ranks('API primary BEGIN latency', details), [['<=250ms', '3'], ['<=5s', '4']]);
  await fire(summary, 'click');
  assert.equal(details.open, false);
  assert.doesNotMatch(textOf(page), /Local memory block estimate|Hosting cost estimate|cgroup/i);
  // A bucket without samples breaks the line; it is not drawn at zero.
  const cpuChart = bot.querySelector('.br-metric svg');
  assert.equal(cpuChart.querySelectorAll('polyline.br-tone-avg').length, 1, 'the two samples before the gap');
  assert.equal(cpuChart.querySelectorAll('circle.br-tone-avg').length, 1, 'the lone sample after the gap');
  assert.equal(page.querySelector('.br-chart svg').getAttribute('aria-label').includes('CPU'), true);
});

test('Bot Resources shows idle API samples, gaps and latency upper bounds separately', async () => {
  const idle = { minutes: 240, rates: {}, p95_ms: null };
  const active = p95_ms => ({ minutes: 240, rates: { api_requests: 1 / 240 }, p95_ms });
  const history = resourceHistory({
    points: [active(2500), idle, idle, { minutes: 0 }, active(1000)], minutes: 960,
    totals: { api_requests: 2 }, per_minute: { api_requests: 2 / 960 },
    p50_ms: 1000, p95_ms: 2500, latency_requests: 2,
  });
  const month = resourceSnapshot({ range: '30d', from_secs: RESOURCE_TO - 30 * 86400, span_secs: 3600, bucket_secs: 14400, api: { history } });
  const h = await ownerView('resources', async url => response(url.endsWith('range=30d') ? month : resourceSnapshot()));
  await fire(h.nodes.get('#content').querySelector('[aria-label="Last 30 days"]'), 'click');
  const panel = h.nodes.get('#content').querySelector('[aria-labelledby="resources-api-activity"]');
  assert.match(textOf(panel), /Idle periods show zero requests and no latency/);
  for (const [label, value] of [['p50 latency', '<= 1,000 ms'], ['p95 latency', '<= 2,500 ms']]) {
    assert.equal(resourceTileValue(h, label), value);
    const tile = panel.querySelector(`[aria-label^="${label}"]`);
    assert.ok(tile.getAttribute('aria-label').endsWith(value));
    assert.equal(tile.querySelector('.an-kpi-value').title, value);
  }
  const [requests, latency] = panel.querySelectorAll('svg');
  assert.equal(resourceTileValue(h, 'Requests/min'), '<0.01');
  assert.match(requests.getAttribute('aria-label'), /latest <0\.01, peak <0\.01/);
  assert.equal(requests.querySelector('.an-gridline text').textContent, '0.0046', 'the scale stays numeric above a sparse peak');
  assert.equal(requests.querySelector('polyline').getAttribute('points').split(' ').length, 3, 'idle samples form a line');
  assert.equal(requests.querySelectorAll('circle').length, 1, 'the gap isolates the active sample');
  assert.equal(latency.querySelectorAll('polyline').length, 0);
  assert.equal(latency.querySelectorAll('circle').length, 2, 'only active samples have latency');
  assert.ok(metricLabels(panel).includes('p95 latency (upper bound)'));
  assert.match(latency.getAttribute('aria-label'), /upper bound.*latest <= 1,000 ms, peak <= 2,500 ms/);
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
    const h = await resourcesView(() => snapshot);
    assert.equal(h.nodes.get('#resources-status').textContent, cached
      ? 'History could not be prepared. Trends are from the last successful read (stale).'
      : 'History could not be prepared. Current API values are live.');
    assert.notEqual(resourceMetricValue(resourceCards(h)[1], 'CPU'), 'Unavailable');
  }
});

test('Bot Resources marks unknown Bunny costs in history bars and explains collector failures', async () => {
  let provider = bunnyProvider({
    magic_containers: { configured_resources: 1 },
    database: { configured_resources: 1 },
    history: [
      { month: '2026-07', magic_containers: { usd: 2 }, database: { usd: 0 } },
      { month: '2026-08', magic_containers: { usd: null, egress_rate_unknown: true }, database: { usd: 1 } },
      { month: '2026-09', magic_containers: { usd: null, egress_rate_unknown: true }, database: null },
      { month: '2026-10', magic_containers: { usd: 0 }, database: { usd: 0 } },
    ],
  });
  const h = await resourcesView(() => resourceSnapshot({ provider }));
  const bars = [...bunnyCosts(h).querySelectorAll('.du-share')];
  assert.deepEqual(bars.map(bar => bar.classList.contains('du-share-unknown')), [false, true, true, false]);
  assert.deepEqual(bars.map(shareWidths), [[100], [50], [], []]);
  assert.match(bars[1].getAttribute('aria-label'), /Magic Containers Unknown egress rate, Database \$1\.00/);
  assert.match(textOf(bars[2].closest('td')), /Not available/);
  assert.match(textOf(bars[3].closest('td')), /\$0\.00/);

  for (const [reason, message] of [
    ['invalid_collector_configuration', /Check the scoped statistics keys and resource IDs/],
    ['collector_start_failed', /could not start. Check the API logs/],
  ]) {
    provider = { status: 'unavailable', reason };
    await refreshResources(h);
    assert.match(textOf(bunnyCosts(h)), message);
    assert.equal(bunnyCosts(h).querySelector('table'), null);
  }
});

test('Bot Resources keeps individual readings and hides local estimates even with rates configured', async () => {
  const snapshot = resourceSnapshot({
    memory_billing: { block_mib: 64, rates: { memory_usd_per_block_hour: 0.001, cpu_usd_per_core_hour: 0.02 } },
    cgroup_relation: { memory: 'unverified', cpu: 'unverified' },
    bot: { current: resourceCurrent({
      memory: { program_bytes: 50 * 2 ** 20, source: 'CgroupUsage' },
      disk: [{ kind: 'tmp', bytes: null, reason: 'unreadable' }, { kind: 'logs', bytes: 0, complete: true }],
    }) },
    api: { current: resourceCurrent({ memory: { program_bytes: 60 * 2 ** 20 } }) },
  });
  const h = await resourcesView(() => snapshot);
  const page = h.nodes.get('#content');
  assert.doesNotMatch(textOf(page), /Local memory block estimate|Hosting cost estimate|cgroup|hosting_estimate/i);
  const [bot, api] = resourceCards(h);
  assert.equal(resourceMetricValue(bot, 'Memory'), '50 MiB');
  assert.equal(resourceMetricValue(api, 'Memory'), '60 MiB');
  assert.match(textOf(bot), /Includes page cache/);
  assert.match(textOf(bot), /Unavailable: Temporary files\./);
  assert.equal(resourceFact(bot, 'Log files'), '0 B');
  const tip = await openTooltip(page.querySelector('.page-header .tooltip-trigger'));
  assert.doesNotMatch(tip.textContent, /cgroup|hosting_estimate/i);
});

test('Bot Resources marks retained history stale after a failed refresh', async () => {
  let snapshot = resourceSnapshot();
  const h = await resourcesView(() => snapshot);
  assert.equal(h.nodes.get('#resources-status'), null);

  snapshot = { ...snapshot, generated_at_ms: RESOURCE_NOW_MS + 180_000, history_status: 'stale' };
  await refreshResources(h);
  assert.match(h.nodes.get('#resources-status').textContent, /History could not be refreshed; trends are from the last successful read \(stale\)/);
});

test('Bot Resources marks an old status stale and re-reads on range change and Refresh', async () => {
  const calls = [];
  const current = resourceCurrent({ interval_ms: 60000, stale_after_ms: 125000, age_ms: 300000, cpu_tenths: 56,
    info: { ...resourceCurrent().info, cpu_limit: { Millicores: 8000 } } });
  const h = await ownerView('resources', async (url) => {
    calls.push(url);
    const range = url.endsWith('7d') ? { range: '7d', from_secs: RESOURCE_TO - 7 * 86400 } : {};
    const sample = calls.length < 3 ? current : { ...current, info: { ...current.info, cpu_limit: { Millicores: 1000 } } };
    const history = calls.length < 4 ? resourceHistory() : resourceHistory({ points: resourcePoints([10, 20, null, 0]) });
    return response(resourceSnapshot({ ...range, bot: { current: sample, history } }));
  });
  const [bot, api] = resourceCards(h);
  assert.equal(bot.querySelector('.du-health').textContent, 'Stale');
  assert.match(bot.querySelector('.du-stale').textContent, /^Stale: older than 2 min 5 s/);
  assert.equal(bot.getAttribute('data-freshness'), 'stale');
  assert.equal(api.querySelector('.du-health').textContent, 'Ready');
  const cpuPlot = () => resourceCards(h)[0].querySelector('.br-metric svg');
  const originalLabel = cpuPlot().getAttribute('aria-label');
  assert.equal(resourceMetricValue(bot, 'CPU'), '5.6% of one CPU');
  assert.match(textOf(bot.querySelector('.br-metric')), /8 CPU limit/);
  assert.match(originalLabel, /Average latest 30\.0%/);
  const topTick = () => cpuPlot().querySelector('.an-gridline text').textContent;
  assert.equal(topTick(), '66.0%');
  await fire(h.nodes.get('#content').querySelector('[aria-label="Last 7 days"]'), 'click');
  assert.notEqual(cpuPlot().getAttribute('aria-label'), originalLabel, 'the range updates the plotted times');
  await refreshResources(h);
  assert.match(cpuPlot().getAttribute('aria-label'), /Average latest 30\.0%/, 'quota changes do not rescale history');
  assert.equal(topTick(), '66.0%');
  await refreshResources(h);
  assert.equal(topTick(), '4.40%', 'a quieter range uses a lower axis maximum');
  assert.match(cpuPlot().getAttribute('aria-label'), /Average latest 0%/, 'a measured zero is present');
  assert.equal(cpuPlot().querySelector('polyline.br-tone-avg').getAttribute('points').split(' ').length, 2, 'the unsampled bucket breaks the line');
  assert.ok(cpuPlot().querySelector('circle.br-tone-avg'), 'the zero after the gap is drawn');
  assert.deepEqual(calls, ['/api/owner/resources?range=24h', ...Array(3).fill('/api/owner/resources?range=7d')]);
});

test('Bot Resources uses one freshness window without rerendering history on idle ticks', async () => {
  const snapshot = resourceSnapshot({
    bot: { current: resourceCurrent({ age_ms: 20000, stale_after_ms: 125000, interval_ms: 60000 }) },
    api: { current: resourceCurrent({ age_ms: 20000, stale: true, stale_after_ms: 15000, interval_ms: 5000 }) },
    generated_at_ms: RESOURCE_NOW_MS - 59000,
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
  await nav(h, 'resources');
  const [bot, api] = resourceCards(h);
  const plot = bot.querySelector('.br-metric svg');
  const linePoints = () => plot.querySelector('polyline.br-tone-avg').getAttribute('points');
  for (const card of [bot, api]) {
    assert.equal(card.getAttribute('data-freshness'), 'fresh');
    assert.equal(card.querySelector('.du-health').textContent, 'Ready');
    assert.equal(card.querySelector('.du-chip').textContent, 'Sampled 1 min 19 s ago');
  }
  const mountedRenders = renders();
  assert.equal(mountedRenders, 8);
  await runTimer(h, 5000, true);
  assert.match(bot.querySelector('.du-chip').textContent, /Sampled 1 min 24 s ago/);
  assert.equal(renders() - mountedRenders, 0, 'idle freshness tick renders zero history charts');

  const previousPoints = linePoints();
  Object.defineProperty(plot, 'clientWidth', { value: 320 });
  plot.style.fontSize = '16px';
  resize.get(plot)();
  await settle();
  assert.equal(renders() - mountedRenders, 1, 'the resized chart redraws');
  assert.notEqual(linePoints(), previousPoints);

  h.advanceTime(36_000);
  await runTimer(h, 5000, true);
  for (const card of [bot, api]) {
    assert.equal(card.querySelector('.du-chip').textContent, 'Sampled 2 min 5 s ago');
    assert.equal(card.getAttribute('data-freshness'), 'fresh');
  }
  await runTimer(h, 5000, true);
  for (const card of [bot, api]) {
    assert.equal(card.getAttribute('data-freshness'), 'stale');
    assert.equal(card.querySelector('.du-chip').textContent, 'Sampled 2 min 10 s ago');
    assert.equal(card.querySelector('.du-health').textContent, 'Stale');
    assert.doesNotMatch(textOf(card), /Ready/);
  }
  assert.equal(renders() - mountedRenders, 1, 'the stale transition leaves history untouched');
  assert.equal(reads, 1, 'clock and layout changes make no requests');
});
