import {
  findNode,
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
  analyticsDays,
  assertEnforcementScale,
  directoryServer,
  iconUrl,
  kpi,
  kpiValue,
  ownerHarness,
  platformGuild,
  platformMembersPath,
  platformPage,
  platformPrevious,
  platformSnapshot,
  readFailure,
  resourceCurrent,
  resourceHistory,
  resourcePoints,
  resourceSnapshot,
  switcherGuilds,
  unknownDatabase,
  usageDatabase,
  usageOverview,
  visibility,
} from './shared.mjs';
import fs from 'node:fs';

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
    ['stale', 100, 'Stale', 'badge', 'du-tone-muted', '600.00 MB to pressure (700 MB)'],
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

const platformHistoryPath = (days) => `/api/platform/analytics?days=${days}&include_members=false`;

function platformReply(url, snapshot) {
  const { members, ...history } = snapshot;
  return response(url === platformMembersPath ? members : history);
}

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
  assert.equal(page.querySelector('[data-testid="dashboard-stat"]'), null);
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

test('Platform analytics resolves fifth-place ties by name and then guild ID', async () => {
  const guilds = ['Alpha', 'Bravo', 'Charlie', 'Delta', 'Foxtrot', 'Echo', 'Echo'].map((name, i) =>
    platformGuild(0, { name, guild_id: String(900000000000000007n - BigInt(i)), mod_actions: 1 }));
  const h = ownerHarness(async url => platformReply(url, platformSnapshot(30, { guilds })));
  h.app.navigate('platform-analytics');
  await settle();
  const leaders = platformPanel(h, 'Most active servers').querySelectorAll('.an-rank-row');
  assert.deepEqual([...leaders].map(row => row.getAttribute('title')),
    [0, 1, 2, 3, 6].map(i => `${guilds[i].name} (${guilds[i].guild_id}): 1`));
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

test('Your servers renders Sentinel cards, roles, member counts, search, and sorting', async () => {
  const servers = [
    { id: '10', name: 'Zulu Active', status: 'set_up', role: 'owner', member_count: 250, can_request: false, removal: { enrollment_id: 'e10', request_id: 'r10' } },
    { id: '20', name: 'Bravo Pending', status: 'pending', role: 'administrator', member_count: null, can_request: false },
    { id: '30', name: 'Charlie Uninvited', status: 'bot_not_invited', role: 'manage_server', member_count: null, can_request: true },
    { id: '40', name: 'Alpha Unenrolled', status: 'not_enrolled', role: 'administrator', member_count: 1200, can_request: true },
    { id: '50', name: 'Delta Approved', status: 'pending', role: 'owner', member_count: 42, can_request: false },
  ];
  const h = harness(async (url) => {
    if (url === '/api/me') return response({
      user: { id: '42' }, guilds: [], can_request_server_enrollment: true,
    });
    if (url === '/api/server-enrollments') return response({
      grant: { grant_id: 'g1' },
      managed_servers: servers,
      requests: [
        { guild_id: '20', request_id: 'req-20', status: 'pending' },
        { guild_id: '50', request_id: 'req-50', status: 'approved', needs_install: true },
      ],
    });
    assert.fail(`unexpected request ${url}`);
  });
  await h.app.init();
  await settle();
  const content = h.nodes.get('#content');
  assert.ok(content.querySelector('.page-header h2'), 'uses Sentinel pageHeader');
  assert.equal(content.querySelector('.list, .list-row, .list-col-grow'), null, 'retires legacy daisy list markup');
  const rows = () => [...content.querySelectorAll('.sf-enrollment-row')];
  const rowNames = () => rows().map((item) => item.querySelector('.sf-enrollment-name').textContent);

  // Default sort: actionable rows first (approved -> requestable not_enrolled -> requestable bot_not_invited -> removable set_up -> non-actionable pending).
  assert.deepEqual(rowNames(), [
    'Delta Approved',
    'Alpha Unenrolled',
    'Charlie Uninvited',
    'Zulu Active',
    'Bravo Pending',
  ]);

  // Rich metadata: status badges, Discord roles, member counts (omitted when null), and larger icons.
  const zulu = rows().find((item) => item.textContent.includes('Zulu Active'));
  assert.ok(zulu.querySelector('.badge.badge-success'), 'set_up uses success badge');
  assert.match(zulu.textContent, /Owner/);
  assert.match(zulu.textContent, /250 members/);
  const charlie = rows().find((item) => item.textContent.includes('Charlie Uninvited'));
  assert.ok(charlie.querySelector('.badge.badge-info'), 'bot_not_invited uses info badge');
  assert.match(charlie.textContent, /Manage Server/);
  assert.doesNotMatch(charlie.textContent, /member/i, 'omits member count when unavailable');
  const bravo = rows().find((item) => item.textContent.includes('Bravo Pending'));
  assert.ok(bravo.querySelector('.badge.badge-warning'), 'pending uses warning badge');
  assert.match(bravo.textContent, /Administrator/);
  assert.doesNotMatch(bravo.textContent, /member/i, 'omits member count when null');

  // Sort by Name (A-Z).
  const sortSelect = content.querySelector('select[aria-label="Sort servers"]');
  assert.ok(sortSelect.querySelector('option[value="members"]'), 'Most members sort shown when counts exist');
  sortSelect.value = 'name';
  await fire(sortSelect, 'change');
  assert.deepEqual(rowNames(), [
    'Alpha Unenrolled',
    'Bravo Pending',
    'Charlie Uninvited',
    'Delta Approved',
    'Zulu Active',
  ]);

  // Sort by Status (set_up -> pending -> not_enrolled -> bot_not_invited).
  sortSelect.value = 'status';
  await fire(sortSelect, 'change');
  assert.deepEqual(rowNames(), [
    'Zulu Active',
    'Bravo Pending',
    'Alpha Unenrolled',
    'Charlie Uninvited',
    'Delta Approved',
  ]);

  // Sort by Most members (descending, null member counts last).
  sortSelect.value = 'members';
  await fire(sortSelect, 'change');
  assert.deepEqual(rowNames(), [
    'Alpha Unenrolled',
    'Zulu Active',
    'Delta Approved',
    'Bravo Pending',
    'Charlie Uninvited',
  ]);

  // Search filtering, filtered-empty state, Clear search, and no false unsaved-draft dirtying.
  const search = content.querySelector('input[aria-label="Search servers by name"]');
  search.value = 'alpha';
  await fire(search, 'input');
  assert.deepEqual(rowNames(), ['Alpha Unenrolled']);
  assert.match(content.querySelector('.sf-enrollment-count').textContent, /1 of 5 servers/);
  assert.equal(h.app.state.dirty, undefined);

  search.value = 'no-such-server';
  await fire(search, 'input');
  assert.equal(rows().length, 0);
  const filteredEmpty = content.querySelector('.sf-enrollment-filtered-empty');
  assert.ok(filteredEmpty, 'renders filtered-empty state distinct from true empty state');
  assert.match(filteredEmpty.textContent, /No servers match/);
  await fire([...filteredEmpty.querySelectorAll('button')].find((btn) => btn.textContent === 'Clear search'), 'click');
  assert.equal(rows().length, 5);
  assert.equal(h.document.activeElement, search, 'Clear search returns keyboard focus to the search input');
});

test('Your servers search preserves the selected order across locale and rank ties', async () => {
  const servers = ['école Nord', 'Ecole Nord', 'École Sud', 'Atelier Nord', 'ATELIER nord', '東京'].map((name, i) => ({
    id: String([70, 20, 50, 80, 10, 60][i]), name,
    status: i % 2 ? 'pending' : 'not_enrolled', can_request: i % 2 === 0,
    member_count: [null, 12, 0, 12, null, 0][i],
  }));
  const h = harness(async url => {
    if (url === '/api/me') return response({ user: { id: '42' }, guilds: [], can_request_server_enrollment: true });
    if (url === '/api/server-enrollments') return response({ managed_servers: servers, requests: [] });
    assert.fail(url);
  });
  const rankings = h.measureManagedServerRankings();
  await h.app.init();
  await settle();
  const page = h.nodes.get('#content');
  const select = page.querySelector('select[aria-label="Sort servers"]');
  const search = page.querySelector('input[aria-label="Search servers by name"]');
  for (const mode of ['name', 'actionable', 'status', 'members']) {
    select.value = mode;
    await fire(select, 'change');
    const rankingsBeforeTyping = rankings();
    assert.ok(rankingsBeforeTyping > 0);
    for (const text of ['nord', ' ÉCOLE ', '東京', 'absent', '']) {
      search.value = text;
      await fire(search, 'input');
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

test('Your servers default sort agrees with the available actions across grants and reservations', async () => {
  const servers = [
    { id: '10', name: 'Alpha Unenrolled', status: 'not_enrolled', role: 'owner', can_request: true },
    { id: '20', name: 'Bravo Uninvited', status: 'bot_not_invited', role: 'administrator', can_request: true },
    { id: '30', name: 'Charlie Pending', status: 'pending', role: 'owner', can_request: false },
    { id: '40', name: 'Zulu Removable', status: 'set_up', role: 'owner', can_request: false, removal: { enrollment_id: 'e40', request_id: 'r40' } },
    { id: '50', name: 'Omega Active', status: 'set_up', role: 'manage_server', can_request: false },
  ];
  for (const grant of [null, { grant_id: 'grant' }]) {
    for (const reservation of ['none', 'pending', 'ended', 'denied', 'hidden']) {
      const requests = ['none', 'hidden'].includes(reservation) ? []
        : [{ guild_id: '30', request_id: 'req-30', status: reservation }];
      const h = harness(async url => {
        if (url === '/api/me') return response({
          user: { id: '42' }, guilds: [], can_request_server_enrollment: true,
        });
        if (url === '/api/server-enrollments') return response({
          grant, managed_servers: servers, requests, unavailable_reservations: Number(reservation === 'hidden'),
        });
        assert.fail(url);
      });
      await h.app.init();
      await settle();
      const rows = [...h.nodes.get('#content').querySelectorAll('.sf-enrollment-row')];
      const requestable = grant !== null || ['none', 'ended', 'denied'].includes(reservation);
      const names = requestable
        ? ['Alpha Unenrolled', 'Bravo Uninvited', 'Zulu Removable', 'Charlie Pending', 'Omega Active']
        : ['Zulu Removable', 'Charlie Pending', 'Alpha Unenrolled', 'Bravo Uninvited', 'Omega Active'];
      const buttons = requestable
        ? [['Request enrollment'], ['Request enrollment'], ['Remove from system'], [], []]
        : [['Remove from system'], [], [], [], []];
      assert.deepEqual(rows.map(row => row.querySelector('.sf-enrollment-name').textContent), names);
      assert.deepEqual(rows.map(row => [...row.querySelectorAll('button')].map(btn => btn.textContent)), buttons);
    }
  }
});

test('Your servers omits Most members sort when no server provides member_count and renders designed loading, empty, error, and denied states', async () => {
  let resolveEnrollments;
  let mode = 'loading';
  const h = harness(async (url) => {
    if (url === '/api/me') return response({
      user: { id: '42' }, guilds: [], can_request_server_enrollment: true,
    });
    if (url === '/api/server-enrollments') {
      if (mode === 'loading') {
        return new Promise((resolve) => { resolveEnrollments = resolve; });
      }
      if (mode === 'empty') return response({ grant: null, admin_request: { denied: true }, managed_servers: [], requests: [] });
      if (mode === 'error') {
        return { ok: false, status: 500, headers: { get: () => null }, text: async () => JSON.stringify({ error: 'Discord temporarily unavailable' }) };
      }
      return response({
        grant: null,
        managed_servers: [{ id: '10', name: 'No Count Server', status: 'bot_not_invited', role: 'owner', member_count: null, can_request: true }],
        requests: [],
      });
    }
    assert.fail(`unexpected request ${url}`);
  });
  const initPromise = h.app.init();
  await settle();
  const content = h.nodes.get('#content');
  assert.ok(content.querySelector('.sf-enrollment-state[role="status"]'), 'renders designed loading state');
  assert.match(content.textContent, /Loading your servers/);

  // Resolve to empty list + denied admin notice.
  mode = 'empty';
  resolveEnrollments(response({ grant: null, admin_request: { denied: true }, managed_servers: [], requests: [] }));
  await initPromise;
  await settle();
  assert.ok(content.querySelector('.sf-empty-panel'), 'renders designed empty panel');
  assert.match(content.textContent, /No manageable Discord servers found/);
  const deniedNotice = content.querySelector('.sf-enrollment-notice.alert-error[role="status"]');
  assert.ok(deniedNotice, 'renders denied admin notice with status role and error callout');
  assert.match(deniedNotice.textContent, /Your server admin request was denied/);

  // Switch to error state.
  mode = 'error';
  await fire([...content.querySelectorAll('button')].find((btn) => btn.textContent === 'Refresh'), 'click');
  const alert = content.querySelector('.sf-enrollment-notice[role="alert"]');
  assert.ok(alert, 'renders designed error alert');
  assert.match(alert.textContent, /Could not load your servers/);
  assert.match(alert.textContent, /Discord temporarily unavailable/);

  // Recover via Try again into a list without member_count.
  mode = 'no-counts';
  await fire([...alert.querySelectorAll('button')].find((btn) => btn.textContent === 'Try again'), 'click');
  const sortSelect = content.querySelector('select[aria-label="Sort servers"]');
  assert.equal(sortSelect.querySelector('option[value="members"]'), null, 'hides Most members sort when no member_count is present');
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

  const stats = JSON.parse(fs.readFileSync(new URL('../../crates/api/src/web/bunny_costs/fixtures/cdn_statistics.json', import.meta.url,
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
  const cases = [
    [0, 0, 1, '64', '64'],
    [40 * mib, 24 * mib, 1, '64', '0'],
    [40 * mib, 24 * mib + 1, 2, '128', '63.99'],
    [50 * mib, 60 * mib, 2, '128', '18'],
    [1024 ** 4, 1, 16385, '1,048,640', '63.99'],
  ];
  // On each side of an exact block, the displayed capacity depends only on
  // the combined byte count, regardless of which process owns the last byte.
  for (const boundary of [1, 2, 7, 16]) {
    for (const delta of [-1, 0, 1]) {
      const total = boundary * 64 * mib + delta;
      const blocks = boundary + Number(delta > 0);
      const headroom = delta < 0 ? '<0.01' : delta > 0 ? '63.99' : '0';
      for (const bot of [0, Math.floor(total / 2), total]) {
        cases.push([bot, total - bot, blocks, (blocks * 64).toLocaleString('en-US'), headroom]);
      }
    }
  }
  for (const [botBytes, apiBytes, blocks, capacity, headroom] of cases) {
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
