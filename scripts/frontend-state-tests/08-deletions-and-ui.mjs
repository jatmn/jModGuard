import { deletionResultText } from '../../frontend/deletions-model.js';
import {
  NodeAbortSignal,
  dispatch,
  fire,
  harness,
  launchFirefox,
  openTooltip,
  response,
  serveBuiltApp,
  settle,
  test,
  textOf,
  withBuiltFirefox,
} from '../frontend-state-harness.mjs';
import assert from '../frontend-test-assert.mjs';
import {
  builtinRecord,
  button,
  caseFixture,
  casesView,
  chooseOption,
  clickButton,
  commandFixture,
  commandNames,
  configuredDashboard,
  nav,
  ownerHarness,
  pickerChips,
  readFailure,
  setControl,
} from './shared.mjs';

const contentOf = h => h.nodes.get('#content');

// The account ID stays on a request until its erasure completes.
const deletionRequest = (request_id, state, fields = {}) => ({
  request_id,
  state,
  subject_id: state === 'complete' ? null : '4242',
  created_at_ms: 1,
  result: {},
  ...fields,
});

const OWNER_DELETIONS = '/api/owner/deletions';

// One operator request, with a [server, state, fields] row for each server that recorded it.
const fleetRequest = (request_id, rows, fields = {}) => ({
  request_id,
  guilds: rows.map(([guild_id, state, row]) => ({ guild_id, request: deletionRequest(request_id, state, row) })),
  ...fields,
});

// `hosted` pairs each server with the time the bot joined it.
const fleetList = (requests, hosted, unavailable_guilds = []) => ({
  requests,
  hosted_guilds: hosted.map(([guild_id, joined_at_ms]) => ({ guild_id, joined_at_ms })),
  unavailable_guilds,
  retention: { unconfirmed_days: 30, completed_days: 90 },
});

// Records every call, answers the list read at `path` and passes each request's own step to `answer`.
// Anything else stays pending.
function deletionServer(path, list, answer = () => undefined) {
  const calls = [];
  const serve = async (url, options) => {
    const method = options.method || 'GET';
    const body = options.body ? JSON.parse(options.body) : null;
    calls.push({ method, url, enrollment: options.headers['x-jmodguard-enrollment'] || null, body });
    if (url === path && method === 'POST') return response(list());
    const [, id, step = ''] = url.split(path)[1]?.match(/^\/([0-9a-f]{32})(\/[a-z]+)?$/) ?? [];
    return (id && answer(`${method}${step}`, id)) ?? new Promise(() => {});
  };
  const puts = () => calls.filter(({ method }) => method === 'PUT');
  return { calls, puts, serve };
}

const PARTIAL_CREATE = response({ guilds: [{ guild_id: '10', ok: {} }, { guild_id: '20', error: 'guild store is unavailable' }] });

const FULL_CREATE = response({ guilds: [{ guild_id: '10', ok: {} }, { guild_id: '20', ok: {} }] });

// Answers each create with the next reply and repeats the last one, so an extra create shows in the count.
const creates = replies => step => {
  if (step !== 'PUT') return undefined;
  return replies.length > 1 ? replies.shift() : replies[0];
};

const requesterInput = h => contentOf(h).querySelector('input[placeholder="123456789012345678"]');

async function recordRequest(h, account) {
  await setControl(requesterInput(h), account);
  await clickButton(contentOf(h), 'Record request');
}

// #1060: moderators handle deletion requests; an ID alone is never enough.
test('a moderation-only server opens Deletions and walks a request through verify, preview and confirm', async () => {
  const subject = '4242424242424242';
  let request = null;
  const { calls, puts, serve } = deletionServer('/api/guilds/987654321098765432/deletions',
    () => ({ enrollment_id: 'membership', requests: request ? [request] : [], retention: { unconfirmed_days: 30, completed_days: 90 } }),
    (step, id) => {
      if (step === 'POST/preview') return response({ guild: { cases_about: 2, cases_mentioning: 1, message_snapshots: 3 }, core: { warnings: 1, active_bans: 1 } });
      if (step === 'PUT') request = deletionRequest(id, 'verifying', { subject_id: subject });
      if (step === 'POST/verify') request = { ...request, state: 'verified', verification: 'discord_dm' };
      if (step === 'POST/confirm') request = { ...request, state: 'queued' };
      return response({ request });
    });
  const h = harness(serve);
  Object.assign(h.app.state.guilds[0], { access: 'none', manage: false, can_ban_members: false, can_delete_cases: false, can_handle_deletions: true });
  h.app.state.config = null;
  h.app.navigate('cases');
  assert.equal(h.app.state.tab, 'deletions', 'a server opened only for deletions lands on Deletions');
  assert.deepEqual([...h.document.querySelectorAll('#hub-nav [data-tab], #tabs [data-tab]')].map((n) => n.dataset.tab), ['deletions']);
  await settle();
  assert.ok(!calls.some(({ url }) => url.endsWith('/config')), 'Deletions needs no dashboard configuration read');

  await recordRequest(h, subject);
  const [put] = puts();
  assert.equal(puts().length, 1, 'the request is recorded once');
  assert.equal(put.enrollment, 'membership', 'writes present the token the list returned');
  assert.deepEqual(put.body, { subject_id: subject });
  const confirmButton = () => button(contentOf(h), 'Confirm erasure');
  assert.equal(confirmButton(), null, 'nothing can be erased before verification');

  await clickButton(contentOf(h), 'Mark verified');
  assert.deepEqual(calls.find(({ url }) => url.endsWith('/verify')).body, { method: 'discord_dm' });
  assert.ok(confirmButton().disabled, 'confirmation waits for the preview');
  await clickButton(contentOf(h), 'Preview what will be removed');
  assert.match(contentOf(h).textContent, /Cases filed against them: 2/);
  assert.match(contentOf(h).textContent, /active ban keeps only the Discord ID/);
  await fire(confirmButton(), 'click');
  await settle();
  assert.equal(calls.filter(({ method, url }) => method === 'POST' && url.endsWith('/confirm')).length, 1, 'the erasure starts once');
  assert.match(contentOf(h).textContent, /In progress/);
});

const resultText = (result, subject_id = null) => deletionResultText(
  deletionRequest('abcdef0123456789abcdef0123456789', 'complete', { subject_id, completed_at_ms: Date.UTC(2026, 10, 30), result }), 'First');

test('the private deletion result names counts but never the requester', () => {
  const counts = { directory_entries: 1, message_snapshots: 4, cases_redacted: 2, retained_active_bans: 1 };
  const text = resultText(counts, '123456789012345678');
  assert.match(text, /reference ABCDEF01/);
  assert.match(text, /1 member-directory entries, 4 saved message snapshots, 2 moderation cases edited/);
  assert.match(text, /active ban keeps only your Discord ID/);
  assert.match(text, /were not changed/);
  assert.doesNotMatch(text, /123456789012345678/, 'non-null requester ID must not leak into the result');
  assert.doesNotMatch(text, /\d{15,}/, 'no Discord ID in the result');
  assert.equal(resultText(counts), text);
});

test('a zero-removal result with a retained ban does not claim nothing was stored', () => {
  const text = resultText({ retained_active_bans: 1 });
  assert.doesNotMatch(text, /We found no stored data about your account\./);
  assert.match(text, /Apart from the active ban described below/);
  assert.match(text, /active ban keeps only your Discord ID/);
});

test('View as keeps Deletions read-only', async () => {
  const { serve } = deletionServer('/api/guilds/987654321098765432/deletions',
    () => ({ enrollment_id: 'membership', requests: [deletionRequest('a'.repeat(32), 'verifying')] }));
  const h = harness(serve);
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
  const finished = ['10', 'complete', { completed_at_ms: 1, result: { message_snapshots: 2 } }];
  const { serve } = deletionServer(OWNER_DELETIONS,
    () => fleetList([fleetRequest('c'.repeat(32), [finished])], [['10', 0], ['20', 0], ['30', 5]]), creates([PARTIAL_CREATE]));
  const h = ownerHarness(serve);
  await nav(h, 'owner-deletions');
  const content = contentOf(h).textContent;
  assert.match(content, /Not recorded in 1 server: 20/, 'a server that joined after the request is not missing');
  assert.match(content, /Waiting for every server to finish/);
  assert.doesNotMatch(content, /Result for the requester/, 'no completion message while a server never ran');

  await recordRequest(h, '4242424242');
  assert.match(h.toast().textContent, /1 server\(s\) did not accept this step/);
  assert.doesNotMatch(h.toast().textContent, /Request recorded/);
});

test('fleet deletion participation follows the earliest request time and preserves unknown server status', async () => {
  const finished = [['10', 20], ['11', 10]].map(([guild, created_at_ms]) => [guild, 'complete', { created_at_ms, completed_at_ms: 30 }]);
  let hosted = [];
  let unavailable = [];
  const { serve } = deletionServer(OWNER_DELETIONS,
    () => fleetList([fleetRequest('c'.repeat(32), finished)], [['10', 1], ['11', 2], ...hosted], unavailable));
  const h = ownerHarness(serve);
  await nav(h, 'owner-deletions');
  for (const [joined, participates] of [[9, true], [10, true], [11, false], [null, true]]) {
    for (const status of ['readable', 'unreadable', 'absent from roster']) {
      hosted = status === 'absent from roster' ? [] : [['42', joined], ['33', joined]];
      unavailable = status === 'readable' ? [] : ['42', '33'];
      await clickButton(contentOf(h), 'Refresh');
      const content = contentOf(h).textContent;
      const missing = participates && status === 'readable';
      const unknown = status === 'absent from roster' || (participates && status === 'unreadable');
      const context = JSON.stringify({ joined, status });
      assert.equal(content.includes('Not recorded in'), missing, context);
      if (missing) assert.ok(content.includes('Not recorded in 2 servers: 42, 33.'), context);
      assert.equal(content.includes('Some servers could not be read; their status is unknown.'), unknown, context);
      assert.equal(content.includes('Result for the requester'), !missing && !unknown, context);
    }
  }
});

test('a partly finished fleet request confirms only previewed servers and keeps each stop reason', async () => {
  const id = 'd'.repeat(32);
  let late = false;
  const list = () => fleetList([fleetRequest(id, [
    ['10', late ? 'verified' : 'complete'],
    ['20', 'verified'],
    ['30', 'attention', { attention: 'evidence_cleanup_pending' }],
    ['40', 'attention', { attention: 'moderation_in_progress' }],
  ])], ['10', '20', '30', '40'].map(guild => [guild, 0]));
  const coded = { error: 'deletion request is not in a state that allows this step', code: 'deletion_state' };
  const { calls, serve } = deletionServer(OWNER_DELETIONS, list, step => ({
    'POST/preview': response({ guilds: [
      { guild_id: '10', ...coded },
      { guild_id: '20', ok: { subject_id: '4242', guild: { cases_about: 1 }, core: {} } },
      { guild_id: '30', ...coded },
      { guild_id: '40', ...coded },
      { guild_id: '50', error: 'this server is not assigned a guild store', code: 'guild_store_unplaced' },
    ] }),
    'POST/confirm': response({ guilds: [{ guild_id: '20', ok: deletionRequest(id, 'queued') }] }),
  })[step]);
  const h = ownerHarness(serve);
  const content = () => contentOf(h).textContent;
  const confirmButton = () => button(contentOf(h), 'Confirm erasure');
  await nav(h, 'owner-deletions');
  assert.match(content(), /Private evidence files could not be deleted yet/, 'each stop reason survives');
  assert.match(content(), /A ban for this account is still being recorded/, 'a second reason is not hidden');
  await clickButton(contentOf(h), 'Preview what will be removed');
  assert.match(content(), /Cases filed against them: 1/);
  assert.equal(confirmButton().disabled, false, 'finished servers do not block the waiting one');

  // A server that becomes ready after the preview needs a fresh preview.
  late = true;
  await clickButton(contentOf(h), 'Refresh');
  assert.equal(confirmButton().disabled, true, 'the old preview does not cover the new server');
  assert.match(content(), /Preview again before confirming/);

  late = false;
  await clickButton(contentOf(h), 'Refresh');
  await fire(confirmButton(), 'click');
  await settle();
  assert.deepEqual(calls.filter(({ url }) => url.endsWith('/confirm')).map(({ body }) => body),
    [{ guilds: ['20'], subject_id: '4242' }], 'confirmation names only the previewed servers and account');
});

async function openOwnerDeletionForm(serve, t) {
  const h = ownerHarness(serve);
  const input = () => requesterInput(h);
  const find = label => button(contentOf(h), label);
  const content = () => contentOf(h).textContent;

  function enter(account) {
    input().value = account;
    dispatch(input(), 'input');
  }

  async function waitForRender(description, ready) {
    const rendered = Promise.withResolvers();
    const check = () => {
      if (h.nodes.get('#login-view')) rendered.reject(new Error(`Signed out while waiting for ${description}`));
      else if (ready()) rendered.resolve();
    };
    const observer = new h.window.MutationObserver(check);
    observer.observe(h.document.body, { subtree: true, childList: true, characterData: true, attributes: true });
    const deadline = NodeAbortSignal.timeout(5000);
    const timedOut = () => rendered.reject(new Error(`Did not render ${description}`));
    deadline.addEventListener('abort', timedOut);
    try {
      check();
      await rendered.promise;
    } finally {
      observer.disconnect();
      deadline.removeEventListener('abort', timedOut);
    }
  }

  async function record({ saved }) {
    dispatch(find('Record request'), 'click');
    await waitForRender(saved ? 'the partial-create error and saved request' : 'the new request form', () =>
      find('Record request')?.disabled === false &&
      Boolean(find('Start a new request instead')) === saved &&
      (!saved || h.toast()?.textContent.includes('Select Record request again to finish request ')));
  }

  async function refresh(status) {
    const hasUpdatedRow = () => [...h.document.querySelectorAll('#content tbody tr')].some(row =>
      row.textContent.includes(status));
    assert.equal(hasUpdatedRow(), false, `the old list already contains ${status}`);
    dispatch(find('Refresh'), 'click');
    await waitForRender(status, hasUpdatedRow);
  }

  h.app.navigate('owner-deletions');
  await waitForRender('the initial deletion list', () => content().includes('No operator deletion requests.'));
  // The partial-create error quotes this reference. Its digits must not sign the owner out.
  t.mock.method(h.window.crypto, 'randomUUID', () => 'ab401cde-1234-4567-89ab-0123456789ab', { times: 1 });
  return { h, input, find, content, enter, record, refresh, waitForRender };
}

test('an owner request recovers a partial create under the same ID and reports the last completion', async t => {
  const id = 'e'.repeat(32);
  const day = (d) => Date.UTC(2026, 0, d);
  let requests = [];
  const { puts, serve } = deletionServer(OWNER_DELETIONS,
    () => fleetList(requests, [['10', 0], ['20', 0], ['30', day(20)]], ['30']), creates([PARTIAL_CREATE, FULL_CREATE]));
  const { h, input, find, content, enter, record, refresh, waitForRender } = await openOwnerDeletionForm(serve, t);
  enter('4242');
  await record({ saved: true });
  assert.equal(input().value, '4242', 'a partial create keeps the entered account');
  await record({ saved: false });
  assert.equal(puts().length, 2);
  assert.equal(puts()[1].url, puts()[0].url, 'the retry reuses the original request ID');
  assert.equal(input().value, '', 'a finished create clears the form');

  // An unfinished request missing a server offers to record it under the same ID.
  const created_at_ms = day(1);
  requests = [fleetRequest(id, [['10', 'verifying', { created_at_ms }]], { recovery_open: true })];
  await refresh('Waiting for verification');
  assert.match(content(), /Not recorded in 1 server: 20\./);
  dispatch(find('Record in the missing servers'), 'click');
  await waitForRender('the missing-server receipt', () =>
    find('Refresh')?.disabled === false && h.toast()?.textContent === 'Request recorded in the missing servers');
  assert.equal(puts()[2].url, `${OWNER_DELETIONS}/${id}`);
  assert.deepEqual(puts()[2].body, { subject_id: '4242' });

  // Once the API reports the window closed it can take no more servers.
  requests = [fleetRequest(id, [['10', 'queued', { created_at_ms }]], { recovery_open: false })];
  await refresh('In progress');
  assert.match(content(), /Not recorded in 1 server: 20\. Record a new request to cover them\./);
  assert.equal(find('Record in the missing servers'), null);

  // Both servers finished on different days; server 30 joined later and is unreadable.
  requests = [fleetRequest(id, [
    ['10', 'complete', { created_at_ms, completed_at_ms: day(3), result: { warnings: 1 } }],
    ['20', 'complete', { created_at_ms, completed_at_ms: day(9) }],
  ], { recovery_open: false })];
  await refresh('Account ID removed');
  assert.doesNotMatch(content(), /their status is unknown/, 'a later-joined unreadable server does not block');
  assert.match(content(), /Result for the requester/);
  const last = new Date(day(9)).toLocaleDateString(undefined, { year: 'numeric', month: 'long', day: 'numeric' });
  assert.ok(content().includes(`completed on ${last}`), 'the receipt uses the last completion');
});

test('an owner create whose saved request ID has closed starts a new request', async t => {
  // The saved ID finished in server 10 before the retry, so it is closed.
  const closed = readFailure(409, 'deletion request conflicts with an existing request', 'deletion_conflict');
  const replies = [PARTIAL_CREATE, closed, FULL_CREATE];
  const { puts, serve } = deletionServer(OWNER_DELETIONS, () => fleetList([], []), creates(replies));
  const { input, find, content, enter, record } = await openOwnerDeletionForm(serve, t);
  enter('4242');
  await record({ saved: true });
  assert.match(content(), /Record request finishes request AB401CDE for account 4242/);
  assert.ok(find('Start a new request instead'), 'the owner can leave the saved request explicitly');
  await record({ saved: false });
  assert.equal(puts()[1].url, puts()[0].url, 'a recoverable create keeps its ID');
  assert.doesNotMatch(content(), /Record request finishes request/, 'a closed ID is dropped');
  assert.equal(input().value, '4242', 'the account stays entered');
  await record({ saved: false });
  assert.equal(puts().length, 3);
  assert.notEqual(puts()[2].url, puts()[0].url, 'the next attempt starts a new request');
  assert.equal(input().value, '');

  // Leaving a saved request explicitly also starts a new one.
  replies.unshift(PARTIAL_CREATE);
  enter('5353');
  await record({ saved: true });
  dispatch(find('Start a new request instead'), 'click');
  assert.doesNotMatch(content(), /Record request finishes request/);
});

const workspaceConfig = (fields = {}) => ({
  enrollment_id: 'e1',
  settings: { prefix: '!', bot_name: '' },
  global_settings: { prefix: '!' },
  rules: [],
  commands: [],
  log_channels: [],
  badwords: [],
  templates: [],
  ...fields,
});

const ruleStep = (action, fields = {}) => ({ at: 1, action, duration_minutes: 0, delete_days: 0, reason: '', ...fields });

const ruleValue = (fields = {}) => ({
  enabled: true,
  dry_run: false,
  params: {},
  actions: [],
  whitelist_roles: [],
  whitelist_channels: [],
  whitelist_users: [],
  include_channels: [],
  ...fields,
});

const ruleRecord = (rule_id, name, effective, fields = {}) => ({
  rule_id,
  name,
  description: `${name} description`,
  effective,
  guild_override: null,
  global: null,
  ...fields,
});

const commandValue = (name, fields = {}) => commandFixture(name, undefined, { grant_roles: [], ...fields });

const inspector = h => h.document.querySelector('.sf-wb-inspector');

const inspectedRule = h => inspector(h).querySelector('#sf-rule-inspector-title').textContent;

const inspectedCommand = h => inspector(h).querySelector('#sf-cmd-inspector-title').textContent;

const setInspectedMode = (h, rule, label) => clickButton(h.document.querySelector(`.sf-tri[aria-label="${rule} mode"]`), label);

const diffRows = h => Object.fromEntries([...inspector(h).querySelectorAll('.editor-section')]
  .map(row => [row.querySelector('h4').textContent, row.textContent]));

// Row labels, each followed by its chips.
const exemptions = h => [...[...inspector(h).querySelectorAll('.sf-sub-heading')].find(el => el.textContent === 'Exemptions')
  .nextElementSibling.querySelectorAll('strong, span.badge, .picker-chip-text')].map(el => el.textContent);

const railButtons = h => [...h.document.querySelectorAll('.sf-rail-guilds .sf-srv-btn')];

const fleetHub = h => h.document.querySelector('#hub-nav [data-hub="fleet"]');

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
  const content = contentOf(h);
  assert.match(content.textContent, /Member join/i);
  assert.doesNotMatch(content.textContent, /System/i);
  assert.equal(h.document.querySelector('#tabs [data-tab="system-log-channels"]'), null);
  h.app.navigate('system-log-channels');
  assert.equal(h.app.state.tab, 'analytics');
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
  const content = contentOf(h);
  assert.match(content.textContent, /Old per-server mappings need approval/);
  assert.match(content.textContent, /Needs approval/);
  assert.match(content.textContent, new RegExp(channelId));
  await setControl(content.querySelector('select'), guildId, 'change');
  assert.equal(content.querySelector('input').value, channelId);
  assert.equal(saves, 0);
  await clickButton(content, 'Approve channel');
  assert.equal(saves, 1);
  assert.match(content.textContent, /Approved/);
  assert.equal(button(content, 'Approve channel').disabled, true);
});

test('Rule inspector controls switch to Dry and Off with captured enrollment, and every reset to global asks first', async () => {
  const saves = [];
  const resets = [];
  const prompts = [];
  let answer;
  const h = harness(async (url, options) => {
    if (url.includes('/analytics')) return response({ series: [], heatmap: [] });
    if (url.includes('/rules/mention_spam') && options.method === 'PUT') {
      const body = JSON.parse(options.body);
      saves.push({ enrollment: options.headers['x-jmodguard-enrollment'], data: body.data });
      return response({ config_patch: { kind: 'rule', id: 'mention_spam', scope: 'guild', value: body.data } });
    }
    if (['DELETE', 'PUT'].includes(options.method)) {
      resets.push([options.method, url, JSON.parse(options.body)]);
      return response(url.includes('/rules/') ? { config_patch: { kind: 'rule', id: 'mention_spam', scope: 'guild', value: null } } : {});
    }
    return response(url.endsWith('/config') ? h.app.state.config : {});
  }, new Map(), new Map(), message => { prompts.push(message); return answer(); });
  h.app.state.config = workspaceConfig({
    enrollment_id: 'mem-cc-1',
    rules: [ruleRecord('mention_spam', 'Mention spam', ruleValue({ params: { max_mentions: 5 }, actions: [ruleStep('delete')] }),
      { global: { enabled: true, dry_run: false } })],
    commands: [{ name: 'warn', effective: { enabled: true } }],
    log_channels: [{ event: 'automod', effective: '123456789012345678' }],
    templates: [{ event: 'member_join', effective: 'Hi', guild_override: 'Hi' }],
    settings_override: { prefix: '!' },
  });
  await nav(h, 'rules');
  await setInspectedMode(h, 'Mention spam', 'Dry');
  assert.equal(saves.length, 1);
  assert.equal(saves[0].enrollment, 'mem-cc-1');
  assert.equal(saves[0].data.enabled, true);
  assert.equal(saves[0].data.dry_run, true);

  await setInspectedMode(h, 'Mention spam', 'Off');
  assert.equal(saves.length, 2);
  assert.equal(saves[1].data.enabled, false);

  assert.equal(button(inspector(h), 'Reset to global').style.getPropertyValue('--button-color'), 'var(--bad)', 'the reset is a red button');
  const own = "This discards this server's own";
  const ruleReset = ['Reset to global', `Reset Mention spam to the global defaults? ${own} settings for the rule.`, 'DELETE', 'rules/mention_spam', { scope: 'guild' }];
  const page = async (tab, selector) => { await nav(h, tab); return h.document.querySelector(`#content ${selector}`); };
  const usePrefix = [`Use the global prefix? ${own} prefix.`, 'PUT', 'settings', { prefix: null }];
  for (const [open, label, prompt, method, path, body, typed = 'typed'] of [
    [() => inspector(h), ...ruleReset],
    [() => {
      assert.equal(h.app.state.config.rules[0].guild_override, null, 'the inspector applies its own reset');
      return h.app.editRule(h.app.state.config.rules[0]);
    }, ...ruleReset],
    [() => page('templates', '.template-card'), 'Reset to global', `Reset Member join to the global template? ${own} template.`, 'DELETE', 'templates/member_join', { scope: 'guild' }],
    [() => page('settings', '.list-card'), 'Use global', ...usePrefix],
    [() => page('settings', '.list-card'), 'Save', ...usePrefix, ''],
  ]) {
    const root = await open();
    const text = root.querySelector('textarea, input[type="text"]');
    if (text) await setControl(text, typed);
    for (const [when, reply, sent] of [
      ['declining', () => false, []],
      ['a membership change while the prompt is open', () => { h.app.state.config.enrollment_id += '-next'; return true; }, []],
      ['confirming', () => true, [[method, `/api/guilds/${h.app.state.guildId}/${path}`, body]]],
    ]) {
      answer = reply;
      await clickButton(root, label);
      assert.deepEqual([prompts.splice(0), resets.splice(0)], [[prompt], sent], `${when}: ${path}`);
      // Only a sent reset closes or redraws the view that held the typed text.
      assert.deepEqual([root.isConnected, text?.value], [!sent.length, text ? typed : undefined], `${when}: ${path}`);
    }
  }

  // Read-only users never see inline mutation controls.
  const ro = harness(async (url) => response(url.includes('/analytics') ? { series: [], heatmap: [] } : { events: 0, warns: 0, bans: 0, cases: 0 }));
  ro.app.state.guilds[0].access = 'dashboard';
  ro.app.state.config = h.app.state.config;
  await nav(ro, 'rules');
  assert.equal(ro.app.state.tab, 'analytics');
  assert.equal(ro.document.querySelector('#content .sf-tri'), null, 'read-only access hides inline rule switches');
});

test('Sentinel Fleet server rail switches servers, returns from Fleet, and ribbon ignores disabled dry-run rules', async () => {
  const h = ownerHarness(async (url) => response(url.endsWith('/config') ? { ...configuredDashboard(), enrollment_id: 'e2' } : {}));
  h.app.state.config = configuredDashboard();
  await nav(h, 'analytics');
  // configuredDashboard() has 1 enabled non-dry rule and 1 disabled rule with dry_run: true.
  const ribbon = h.document.querySelector('.sf-ribbon');
  assert.doesNotMatch(ribbon.textContent, /1 dry/, 'disabled rule with dry_run=true is not counted as dry in telemetry ribbon');

  assert.equal(railButtons(h).length, 2, 'rail lists each server');
  h.app.navigate('rules');
  await fire(railButtons(h)[0], 'click');
  assert.equal(h.app.state.tab, 'rules', 'reselecting the active server keeps its current page');
  await fire(railButtons(h)[1], 'click');
  assert.equal(h.app.state.guildId, h.app.state.guilds[1].id);
  assert.equal(h.app.state.tab, 'analytics', 'selecting a server from a guild page opens Command Center');
  assert.equal(h.nodes.get('#content h2').textContent, 'Command Center');
  assert.equal(h.document.querySelector('[data-rail-fleet]'), null);
  assert.equal(fleetHub(h).textContent, 'Fleet & Access');
  await fire(fleetHub(h), 'click');
  assert.equal(h.app.state.tab, 'servers');

  // Clicking the already-selected server from Fleet returns to its workspace.
  await fire(railButtons(h)[1], 'click');
  assert.equal(h.app.state.tab, 'analytics', 'clicking already-selected server from Fleet opens Command Center');

  await fire(h.nodes.get('#tabs [data-tab="resources"]'), 'click');
  assert.equal(h.app.state.tab, 'resources');
  await fire(railButtons(h)[1], 'click');
  assert.equal(h.app.state.tab, 'analytics', 'returning from an owner page opens Command Center');

  // Clicking a different server from Fleet switches guild and opens Command Center.
  await fire(fleetHub(h), 'click');
  assert.equal(h.app.state.tab, 'servers');
  await fire(railButtons(h)[0], 'click');
  assert.equal(h.app.state.guildId, h.app.state.guilds[0].id);
  assert.equal(h.app.state.tab, 'analytics', 'clicking another server from Fleet opens its Command Center');
});

test('expandable server rail shows enlarged icons, names, status, account controls, persists state, and survives blocked storage', async () => {
  const storage = new Map();
  const longName = 'Very Long Beta Guild Name That Should Truncate Cleanly';
  const makeGuilds = () => [
    { id: '987654321098765432', name: 'Alpha Community', icon: 'hash1', enrollment_status: 'set_up', access: 'manage', can_ban_members: true, can_delete_cases: true },
    { id: '987654321098765433', name: longName, icon: null, enrollment_status: 'pending', access: 'manage', can_ban_members: true, can_delete_cases: true },
  ];
  const openRail = async (sharedStorage) => {
    const h = harness(async (url) => {
      if (url === '/api/server-enrollments') return response({
        managed_servers: [{ ...makeGuilds()[1], status: 'pending' }],
        requests: [{ guild_id: makeGuilds()[1].id, status: 'pending' }],
      });
      return response(url.endsWith('/config') ? { ...configuredDashboard(), enrollment_id: 'e-rail' } : {});
    }, sharedStorage);
    h.app.state.me = { user: { id: '123456789012345678', username: 'owner' }, is_bot_owner: true, owner_preview: false, can_request_server_enrollment: true };
    h.app.state.guilds = makeGuilds();
    h.app.state.guildId = h.app.state.guilds[0].id;
    h.app.state.config = configuredDashboard();
    await nav(h, 'analytics');
    return h;
  };
  const railOf = view => view.document.querySelector('#server-rail');
  const toggleOf = view => view.document.querySelector('[data-rail-toggle]');
  // The rail, its toggle, the page body and the name labels agree on whether it is expanded.
  const assertRail = (view, expanded, when) => {
    assert.equal(railOf(view).classList.contains('sf-rail-expanded'), expanded, `${when}: rail class`);
    assert.equal(railOf(view).getAttribute('data-rail-expanded'), String(expanded), `${when}: rail state`);
    assert.equal(view.document.querySelector('.sf-body').classList.contains('sf-body-rail-expanded'), expanded, `${when}: body class`);
    assert.equal(toggleOf(view).getAttribute('aria-expanded'), String(expanded), `${when}: toggle state`);
    assert.equal(toggleOf(view).getAttribute('aria-label'), expanded ? 'Collapse server rail' : 'Expand server rail', `${when}: toggle label`);
    assert.equal(view.document.querySelectorAll('.sf-rail-guilds .sf-srv-name').length, expanded ? 2 : 0, `${when}: server names`);
    assert.equal(Boolean(view.document.querySelector('.sf-srv-name')), expanded, `${when}: a collapsed rail has no name labels`);
  };

  const h = await openRail(storage);
  const account = () => railOf(h).querySelector('button#logout-btn');

  // Default collapsed state: enlarged 32px rail icons, icon-only rows with accessible names.
  assertRail(h, false, 'first visit');
  assert.equal(toggleOf(h).tagName, 'BUTTON');
  assert.equal(toggleOf(h).getAttribute('type'), 'button');
  assert.equal(toggleOf(h).getAttribute('aria-controls'), 'server-rail');
  assert.equal(railButtons(h)[0].querySelector('img.server-icon').getAttribute('width'), '32');
  assert.equal(railButtons(h)[0].querySelector('img.server-icon').getAttribute('height'), '32');
  assert.equal(railButtons(h)[0].getAttribute('aria-label'), 'Alpha Community — Set up');
  assert.ok(railButtons(h)[0].querySelector('.sf-srv-dot:not(.sf-srv-dot-pending)'));
  assert.equal(railButtons(h)[1].getAttribute('aria-label'), `${longName} — Pending`);
  assert.equal(h.document.querySelector('.workspace-header :is(#owner-tools, select, #user-chip, #logout-btn)'), null);
  assert.match(account().getAttribute('aria-label'), /Sign out.*owner/);
  assert.match(account().title, /Sign out.*owner/);
  const themes = () => [...railOf(h).querySelectorAll('[role="group"][aria-label="Appearance"] button')]
    .map(choice => [choice.getAttribute('aria-label'), choice.getAttribute('aria-pressed')]);
  assert.deepEqual(themes(), [['System theme', 'true'], ['Light theme', 'false'], ['Dark theme', 'false']]);
  assert.match((await openTooltip(railOf(h).querySelector('[aria-label="System theme"]'))).textContent, /System theme.*device/);
  await fire(railOf(h).querySelector('[aria-label="Dark theme"]'), 'click');
  assert.deepEqual(themes(), [['System theme', 'false'], ['Light theme', 'false'], ['Dark theme', 'true']]);
  assert.equal(h.document.documentElement.dataset.theme, 'dark');
  assert.equal(storage.get('jmodguard.theme'), 'dark');

  // Expand rail: shows brand name, full server names with tooltip title, accessible enrollment status, and the account card.
  await fire(toggleOf(h), 'click');
  assertRail(h, true, 'toggled open');
  assert.equal(h.document.querySelector('.sf-brand-name').textContent, 'jModGuard');
  assert.equal(railButtons(h)[0].querySelector('.sf-srv-name').textContent, 'Alpha Community');
  assert.equal(railButtons(h)[0].textContent, 'Alpha Community');
  assert.equal(railButtons(h)[0].getAttribute('aria-label'), 'Alpha Community — Set up');
  assert.equal(railButtons(h)[1].querySelector('.sf-srv-name').textContent, longName);
  assert.equal(railButtons(h)[1].querySelector('.sf-srv-name').getAttribute('title'), longName);
  assert.equal(railButtons(h)[1].querySelector('.sf-srv-status').textContent, 'Pending');
  assert.ok(railButtons(h)[1].querySelector('.sf-srv-dot-pending'));
  assert.equal(account().querySelector('#user-chip').textContent, 'owner');
  assert.match(account().textContent, /Sign out/);
  assert.doesNotMatch(railOf(h).textContent, /Fleet & Access/);
  assert.equal(storage.get('jmodguard.railExpanded'), 'true');

  // Selection and the Fleet hub keep working while expanded and leave expanded state intact.
  await fire(railButtons(h)[1], 'click');
  assert.equal(h.app.state.guildId, '987654321098765433');
  assertRail(h, true, 'after selecting a server');
  const pending = h.nodes.get('.setup-guidance button');
  assert.match(pending.textContent, /Enrollment pending.*Your servers/);
  assert.equal(h.document.querySelectorAll('.setup-guidance').length, 1);
  await fire(pending, 'click');
  assert.equal(h.app.state.tab, 'server-enrollment');
  const notices = h.document.querySelectorAll('.setup-guidance');
  assert.equal(notices.length, 1, 'Your servers only shows the enrollment notice for a manager');
  assert.equal(notices[0].getAttribute('aria-label'), 'Server enrollment');
  assert.match(notices[0].textContent, /Awaiting approval/);
  await fire(fleetHub(h), 'click');
  assert.equal(h.app.state.tab, 'servers');
  assert.equal(h.nodes.get('.setup-guidance'), null);
  assertRail(h, true, 'on the Fleet hub');

  // Reloading restores the persisted expanded preference.
  const reloaded = await openRail(storage);
  assertRail(reloaded, true, 'after a reload');

  // Collapsing updates the DOM and persists false.
  await fire(toggleOf(reloaded), 'click');
  assertRail(reloaded, false, 'toggled closed');
  assert.equal(storage.get('jmodguard.railExpanded'), 'false');

  // Cross-tab storage events sync rail state without remounting.
  for (const expanded of [true, false]) {
    reloaded.window.dispatchEvent(new reloaded.window.StorageEvent('storage', { key: 'jmodguard.railExpanded', newValue: String(expanded) }));
    await settle();
    assertRail(reloaded, expanded, `another tab stored ${expanded}`);
  }

  // Blocked browser storage starts collapsed without throwing and toggles cleanly in memory.
  const blocked = await openRail({ get() { throw new Error('blocked'); }, set() { throw new Error('blocked'); } });
  assertRail(blocked, false, 'storage blocked');
  await fire(toggleOf(blocked), 'click');
  assertRail(blocked, true, 'toggled open while storage is blocked');
});

test('an unpinned server rail collapses only after changing workspace pages', async () => {
  const storage = new Map([['jmodguard.railExpanded', 'true']]);
  const h = harness(undefined, storage, undefined, null);
  h.app.state.config = { ...configuredDashboard(), global_settings: {}, settings_override: {} };
  await nav(h, 'settings');
  const expanded = () => h.nodes.get('[data-rail-toggle]').getAttribute('aria-expanded');
  const pin = h.nodes.get('.sf-rail-head button[aria-label="Keep open"]');
  assert.equal(pin?.getAttribute('aria-pressed'), 'true', 'saved expansion restores a pinned rail');
  await fire(pin, 'click');
  assert.equal(pin.getAttribute('aria-pressed'), 'false');
  assert.equal(storage.get('jmodguard.railExpanded'), 'false');
  await fire(h.nodes.get('#tabs [data-tab="settings"]'), 'click');
  assert.equal(expanded(), 'true', 'reselecting the current page leaves the unpinned rail open');

  await setControl(h.nodes.get('#content input[type="text"]'), 'new');
  const rules = () => h.nodes.get('#tabs [data-tab="rules"]');
  await fire(rules(), 'click');
  await fire(h.nodes.get('[data-confirm-cancel]'), 'click');
  assert.equal(h.app.state.tab, 'settings');
  assert.equal(expanded(), 'true', 'keeping the draft cancels navigation and collapse');
  await fire(rules(), 'click');
  await fire(h.nodes.get('[data-confirm-accept]'), 'click');
  assert.equal(h.app.state.tab, 'rules');
  assert.equal(expanded(), 'false');
  assert.equal(h.nodes.get('.sf-rail-head [aria-pressed]'), null);
});

test('Automod Rules workbench selects rules via keyboard, compares underlying values, handles onboarding expected state, and hides empty search', async () => {
  const puts = [];
  const nameReads = [];
  const h = harness(async (url, options) => {
    if (options?.method === 'PUT') {
      const body = JSON.parse(options.body);
      puts.push(body);
      return response({ config_patch: { kind: 'rule', id: 'onboarding_bot_trap', scope: 'guild', value: body.data } });
    }
    if (url.endsWith('names')) nameReads.push(url.split('/').at(-2));
    if (url.endsWith('/server-names')) return response({ roles: [{ id: '222', name: 'Helpers' }], channels: [{ id: '444', name: 'general', kind: 'text' }, { id: '999888777666555444', name: 'mod-log', kind: 'text' }] });
    if (url.endsWith('/members/names')) return response(Object.fromEntries(Object.entries({ 666: 'Caro', 777: 'Dax' }).filter(([id]) => JSON.parse(options.body).user_ids.includes(id))));
    return response({});
  });
  const shipped = 'Automod\n\n**Rule:** {rule}\n**User:** {mention}\n**Action:** {action}\n**Channel:** {channel}';
  const logPreview = () => [...inspector(h).querySelectorAll('.log-embed')].map(el => [...el.children].map(child => child.textContent));
  const mention = (purge_last_hour, role, dry_run, fields) => ruleValue({
    dry_run, params: { max_mentions_in_window: 5 }, actions: [ruleStep('ban', { purge_last_hour, reason: 'Raid' })], whitelist_roles: [role], ...fields,
  });
  const mentionOverride = mention(true, '222', false);
  const trap = ruleValue({ params: { role_id: '555', join_window_minutes: 30, cleanup_window_minutes: 10 }, actions: [ruleStep('kick')] });
  const invite = ruleValue({ enabled: false, params: { allowlist_codes: [] }, actions: [ruleStep('delete')],
    skip_moderators: true, whitelist_users: [...Array.from({ length: 25 }, (_, i) => `${7000 + i}`), '666'], include_channels: ['444'] });
  h.app.state.config = workspaceConfig({
    enrollment_id: 'mem-wb-1',
    rules: [
      ruleRecord('mention_spam', 'Mention spam', mentionOverride, { guild_override: mentionOverride, global: mention(false, '111', true, { params: { max_mentions_in_window: 3 }, whitelist_users: ['777'] }) }),
      ruleRecord('onboarding_bot_trap', 'Onboarding bot trap', trap, { guild_override: trap }),
      ruleRecord('invite', 'Invite links', invite, { global: { ...invite, actions: [ruleStep('delete', { purge_last_hour: true })] } }),
    ],
    log_channels: [{ event: 'automod', effective: '999888777666555444' }],
    templates: [{ event: 'automod', shipped, effective: shipped, embed_style: { title: 'Automod', color: 0xffb347 }, preview_emoji: { title: '🛡️' } }],
  });
  await nav(h, 'rules');
  assert.ok(inspector(h), 'rule inspector renders beside the rule list');
  assert.equal(inspectedRule(h), 'Mention spam');
  assert.match(inspector(h).textContent, /Log channel: #mod-log/, 'Discord preview names the routed automod channel');
  assert.deepEqual(exemptions(h), ['Skip roles', '@Helpers']);
  assert.deepEqual(logPreview(), [['🛡️ Automod', 'RuleMention spam', 'User@alice', 'Actionban, deleted 3 tracked messages', 'Channel#general']]);

  // The Changes tab compares each setting in words, naming the roles and users of both rules.
  await clickButton(inspector(h), 'Changes');
  await settle();
  assert.match(inspector(h).textContent, /How this server’s rule differs from the global defaults\./);
  const rows = diffRows(h);
  assert.match(rows.Enabled, /Matches global/, 'equal field on a stored guild override says Matches global');
  assert.equal(rows.Mode, 'ModeOverrideGlobal defaultDry-runThis serverEnforce');
  assert.equal(rows.Parameters, 'ParametersOverrideGlobal defaultMaximum mentions in window3This serverMaximum mentions in window5');
  assert.equal(rows.Actions, 'ActionsOverrideGlobal defaultStrike 1 — ban: RaidbanThis serverStrike 1 — ban (purge 1h): Raidban', 'ban purge_last_hour difference is detected');
  assert.equal(rows.Exemptions, 'ExemptionsOverrideGlobal defaultSkip rolesRole 111Skip usersDDaxThis serverSkip roles@Helpers', 'swapped exemption role ID is detected');
  assert.equal(h.app.isDirty(), false, 'switching inspector view never marks drafts dirty');

  // Keyboard-operable selection button switches to Onboarding bot trap, and Off sends expected state.
  const trapSelectBtn = [...h.document.querySelectorAll('.rule-list-card button.sf-wb-select-btn')].find((b) => b.textContent === 'Onboarding bot trap');
  assert.ok(trapSelectBtn, 'rule list exposes a focusable selection button');
  assert.equal(trapSelectBtn.getAttribute('aria-pressed'), 'false');
  h.app.state.config.templates[0].effective = '{event}: {rule} -> {action}';
  await fire(trapSelectBtn, 'click');
  assert.equal(inspectedRule(h), 'Onboarding bot trap');
  assert.match(inspector(h).textContent, /No exemptions configured\./);
  assert.deepEqual(logPreview(), [['Automod', 'automod: Onboarding bot trap -> kick, tracked messages deleted (3)']], 'a server template replaces the built-in layout');
  await setInspectedMode(h, 'Onboarding bot trap', 'Off');
  assert.match(inspector(h).textContent, /This rule is off, so it posts nothing/);
  assert.equal(puts.length, 1);
  assert.deepEqual(puts[0].expected, trap, 'onboarding trap inline toggle includes expected rule');
  assert.equal(puts[0].data.enabled, false);

  // Zero-match filter hides the inspector instead of leaving an unrelated rule editable.
  const search = h.document.querySelector('input[aria-label="Filter automod rules"]');
  nameReads.length = 0;
  await setControl(search, 'no-matching-rule-xyz');
  assert.equal(h.app.isDirty(), false, 'rule search never marks drafts dirty');
  assert.equal(h.document.querySelectorAll('.rule-list-card').length, 0);
  assert.equal(inspector(h), null, 'zero-match search hides the inspector');

  // Matching search shows only matching rule and updates inspector.
  await setControl(search, 'invite');
  assert.equal(h.document.querySelectorAll('.rule-list-card').length, 1);
  assert.equal(inspectedRule(h), 'Invite links');
  await settle();
  assert.deepEqual(exemptions(h).filter(text => !/^User 70(?!00)/.test(text)),
    ['Skip moderators', 'on', 'Skip users', 'Caro', 'User 7000', 'Only check these channels', '#general']);
  for (const text of ['', 'invite']) await setControl(search, text);
  assert.deepEqual(nameReads, ['members', 'members'], 'each user is looked up once, 25 per request, and switching rules never rereads server names');
  await clickButton(inspector(h), 'Changes');
  assert.match(diffRows(h).Actions, /Strike 1 — delete \(if banning: purge 1h\)delete.*Strike 1 — deletedelete$/, 'a ban option saved on another step is not hidden');
});

test('Commands workbench uses roles/grant_roles, shipped built-in baselines, and keyboard row selection', async () => {
  const h = harness(async url => response(url.endsWith('/server-names') ? commandNames : {}));
  const [{ id: channel }] = commandNames.channels;
  const warn = commandValue('warn', { roles: ['111'] });
  const warnOverride = commandValue('warn', { cooldown_secs: 10, aliases: ['w'], roles: ['222'], grant_roles: ['9007199254740993'], channels: [channel] });
  const ban = commandValue('ban');
  const softban = commandValue('softban');
  const ping = commandValue('ping', { category: 'Utility', cooldown_secs: 5 });
  h.app.state.config = workspaceConfig({
    enrollment_id: 'mem-cmd-1',
    commands: [
      builtinRecord(warnOverride, { scope: 'guild', guild_override: warnOverride, global: warn, default: warn }),
      builtinRecord(ban, { global: commandValue('ban', { enabled: false }), default: ban }),
      builtinRecord(softban, { scope: 'default', global: null, default: softban }),
      builtinRecord(ping, { global: ping, default: ping }),
    ],
  });
  await nav(h, 'commands');
  assert.equal(inspectedCommand(h), '!warn');
  await clickButton(inspector(h), 'Changes');
  const warnRows = diffRows(h);
  assert.equal(warnRows.Cooldown, 'CooldownOverrideShipped defaultNoneThis server10s');
  assert.match(warnRows['Only these roles'], /Override[\s\S]*111[\s\S]*222/, 'swapped role restriction ID flags Override');
  assert.match(warnRows['Also allow these roles'], /Override[\s\S]*None[\s\S]*@Moderators/, 'role grants are compared separately from restrictions');
  assert.match(warnRows['Only in these channels'], /Override[\s\S]*Any channel[\s\S]*#mod-chat/);
  assert.match(warnRows.Permission, /Matches default/);

  const inspect = name => fire(h.document.querySelector(`.commands-table button[aria-label="Inspect ${name}"]`), 'click');
  // Stale disabled global seed on a built-in without guild_override uses resolved default (shipped default, no false Override).
  await inspect('ban');
  assert.equal(inspectedCommand(h), '!ban');
  assert.match(inspector(h).textContent, /shipped default/);
  await clickButton(inspector(h), 'Changes');
  assert.match(diffRows(h).Enabled, /Inherited[\s\S]*On[\s\S]*On/, 'ignores stale disabled global seed for built-in');

  // Keyboard selection button selects shipped built-in softban and shows shipped default baseline (not Server only).
  await inspect('softban');
  assert.equal(inspectedCommand(h), '!softban');
  assert.match(inspector(h).textContent, /shipped default/);
  assert.doesNotMatch(inspector(h).textContent, /Server only/);

  await setControl(h.document.querySelector('select[aria-label="Filter commands by category"]'), 'Utility', 'change');
  assert.equal(h.app.isDirty(), false, 'category filter never marks drafts dirty');
  assert.equal(h.document.querySelectorAll('.commands-table tbody tr').length, 1);
  assert.equal(inspectedCommand(h), '!ping');
});

test('Log Channels routing nav preserves focused stream across refreshes and restores All streams', async () => {
  const channel = '111222333444555666', gone = '999222333444555666', user = '888222333444555666';
  const h = harness(async url => {
    if (url.endsWith('/server-names')) return response({ status: 'ready', roles: [], channels: [{ id: channel, name: 'mod-log', kind: 'text' }, { id: '5', name: 'help', kind: 'forum' }] });
    return response(url.endsWith('/members/names') ? { [user]: 'Other Bot' } : {});
  });
  h.app.state.config = workspaceConfig({
    enrollment_id: 'mem-log-1',
    log_channels: [
      { event: 'automod', effective: channel, ignore: { users: [user], channels: [gone] } },
      { event: 'member_join', effective: '0', ignore: { users: [], channels: [] } },
      { event: 'member_leave', effective: '5', ignore: { users: [], channels: [] } },
    ],
  });
  const cards = () => h.document.querySelectorAll('.log-channel-card');
  const streams = () => h.document.querySelectorAll('.sf-log-nav-btn');
  await nav(h, 'logchannels');
  assert.equal(cards().length, 3, 'default shows all streams');
  assert.deepEqual(pickerChips(cards()[2], 'Destination channel'), ['#help'], 'a forum destination keeps its name');
  assert.deepEqual([...h.document.querySelectorAll('.sf-log-nav-dest')].map(textOf), ['2/3 set', '#mod-log', 'Not set', '#help']);
  await fire(streams()[2], 'click');
  assert.equal(cards().length, 1, 'focuses selected stream');
  assert.deepEqual([...cards()[0].querySelectorAll('select')].map(select => textOf(select)), ['Choose a channel…#mod-log', 'Add a channel…#mod-log#help'],
    'reports can come from a forum but not go to one');
  const idBox = () => cards()[0].querySelector('input');
  await setControl(idBox(), '333,');
  await chooseOption(cards()[0].querySelector('select'), '#mod-log');
  assert.deepEqual([idBox().value, ...pickerChips(cards()[0], 'Destination channel')], ['', '#mod-log'], 'a named choice replaces typed text');
  assert.match(cards()[0].textContent, /Member join/i);

  // A background receipt or save remounting Content keeps the focused stream selected.
  h.app.renderTab();
  await settle();
  assert.equal(cards().length, 1, 'focused stream survives renderTab remount');
  assert.match(cards()[0].textContent, /Member join/i);

  await fire(streams()[0], 'click');
  assert.equal(cards().length, 3, 'All streams restores full list');

  // Switching to another guild resets focused stream cleanly.
  await fire(streams()[2], 'click');
  assert.equal(cards().length, 1);
  h.app.state.guildId = h.app.state.guilds[1].id;
  h.app.state.config = { ...h.app.state.config, enrollment_id: 'mem-log-2' };
  h.app.renderTab();
  await settle();
  assert.equal(cards().length, 3, 'guild switch resets focused log stream');

  // #1456: destinations are per server for everyone, so no viewer gets a scope choice.
  for (const me of [{ is_bot_owner: true }, { is_bot_owner: false }, { preview: { profile: 'manage' } }]) {
    Object.assign(h.app.state.me, me);
    h.app.renderTab();
    await settle();
    assert.doesNotMatch(textOf(contentOf(h)), /Applies to|Administrator/);
    assert.equal(textOf(contentOf(h).querySelector('.sf-workbench-logs').lastElementChild.querySelector('h3')), 'Good to know');
    assert.equal(Boolean(button(cards()[0], 'Set')), !me.preview);
  }
  assert.deepEqual([...cards()[0].querySelectorAll('.picker-chip-text')].map(textOf), ['#mod-log', 'Other Bot', `Channel ${gone}`], 'read-only cards name what they can');
});

test('Workbench preserves filters across same-server refreshes, resets across server switches, and renders the rule title header, ban delete_days, command behavior diff, and global/fenced rule toggles', async () => {
  const pendingSaves = [];
  const h = harness((url, options) => {
    if (options?.method === 'PUT') {
      return new Promise((resolve) => pendingSaves.push({ body: JSON.parse(options.body), resolve }));
    }
    return Promise.resolve(response({}));
  });
  const inviteRules = () => {
    const invite = ruleValue({ params: { allowlist_codes: ['partner1'] }, actions: [ruleStep('ban', { delete_days: 3, reason: 'Promo' })] });
    return [ruleRecord('invite', 'Invite links', invite, { global: invite })];
  };
  const ruleSearch = () => h.document.querySelector('input[aria-label="Filter automod rules"]');
  h.app.state.config = workspaceConfig({ enrollment_id: 'mem-s1', rules: inviteRules(), log_channels: [{ event: 'automod', effective: '555666777888999000' }] });

  // Title header + ban delete_days preview + filter persistence across renderTab().
  await nav(h, 'rules');
  assert.match(inspector(h).textContent, /^Invite linksinherited from globalOffDryLiveSummary & Preview/, 'the title header leads straight into the view tabs');
  assert.match(inspector(h).textContent, /\(delete 3d\): Promo[\s\S]*Log channel: #555666777888999000/, 'the escalation step renders delete_days and an unnamed log channel shows its ID');

  await setControl(ruleSearch(), 'invite');
  h.app.renderTab();
  await settle();
  assert.equal(ruleSearch().value, 'invite', 'rule filter persists across same-server refresh');

  // Pending rule mode save ignores late response after switching servers.
  const savePromise = setInspectedMode(h, 'Invite links', 'Dry');
  assert.equal(pendingSaves.length, 1);
  assert.equal(pendingSaves[0].body.scope, 'guild');
  // Switch server before the PUT resolves.
  h.app.state.guildId = h.app.state.guilds[1].id;
  h.app.state.config = workspaceConfig({ enrollment_id: 'mem-s2', settings: { prefix: '?' }, rules: inviteRules() });
  pendingSaves[0].resolve(response({ config_patch: { kind: 'rule', id: 'invite', scope: 'guild', value: { ...pendingSaves[0].body.data, dry_run: true } } }));
  await savePromise;
  await settle();
  assert.equal(h.app.state.config.rules[0].effective.dry_run, false, 'late response from server A never patches server B');

  // Server switch resets rule search filter.
  h.app.renderTab();
  await settle();
  assert.equal(ruleSearch().value, '', 'server switch resets rule filter');

  // Global workspace (guildId === "0") sends scope: "global".
  h.app.state.guildId = '0';
  h.app.state.guilds.push({ id: '0', name: 'Global', access: 'manage' });
  h.app.state.config = { ...h.app.state.config, enrollment_id: null };
  await nav(h, 'rules');
  const globalSave = setInspectedMode(h, 'Invite links', 'Dry');
  assert.equal(pendingSaves.at(-1).body.scope, 'global', 'global workbench rule toggle targets global scope');
  pendingSaves.at(-1).resolve(response({ config_patch: { kind: 'rule', id: 'invite', scope: 'global', value: pendingSaves.at(-1).body.data } }));
  await globalSave;
  await settle();

  // Command diff includes behavior comparison, including parameter changes within a matching step count/type.
  const welcome = template => commandFixture('custom_welcome', { kind: 'plan', params: { steps: [{ type: 'reply', template }] } });
  h.app.state.guildId = h.app.state.guilds[0].id;
  h.app.state.config = workspaceConfig({
    enrollment_id: 'mem-s1',
    commands: [{
      name: 'custom_welcome',
      scope: 'guild',
      builtin: false,
      guild_override: welcome('Welcome aboard!'),
      global: welcome('Hi'),
      default: welcome('Hi'),
      effective: welcome('Welcome aboard!'),
    }],
  });
  await nav(h, 'commands');
  await clickButton(inspector(h), 'Changes');
  assert.equal(diffRows(h)['What it does'], 'What it doesOverrideGlobal default1. ReplyHiThis server1. ReplyWelcome aboard!', 'command plan step parameter changes are displayed and flagged as Override');
});

function assertClasses(node, label, present, retired) {
  assert.ok(node, `${label} renders`);
  for (const name of present) assert.ok(node.classList.contains(name), `${label} has .${name}`);
  for (const name of retired) assert.equal(node.classList.contains(name), false, `${label} has no daisy .${name}`);
}

test('Records pages share one header, card layout and list state rows', async () => {
  const lists = { tabBans: 'bans', tabMembers: 'members', tabActions: 'bot actions', tabCases: 'cases', TabDeletions: 'deletion requests' };
  const nothing = { bans: [], cases: [], members: [], names: {}, requests: [] };
  for (const [tab, what] of Object.entries(lists)) for (const down of [false, true]) {
    const h = harness(async url => (url.endsWith('/member-sync') ? response({ status: 'complete' })
      : down ? readFailure(503, 'store is down') : response(url.endsWith('/actions') ? [] : nothing)));
    Object.assign(h.app.state, { tab: 'members', config: { enrollment_id: 'membership' } });
    const panel = h.app[tab]();
    const row = () => panel.querySelector('.sf-data-card tbody tr').textContent;
    assert.equal(row(), `Loading ${what}…`);
    await settle();
    if (down) assert.equal(row(), `Could not load ${what}: store is down`);
    else assert.match(row(), /^No /, what);
    const header = panel.querySelector('.page-header');
    assert.deepEqual([...header.parentElement.children].filter(n => n !== header && !n.matches('.sf-card')), [], `${what}: everything sits in a card`);
    assert.equal([...header.querySelectorAll('button')].at(-1).textContent, 'Refresh', what);
  }
});

test('Fleet & Access pages share one header, card layout and list states', async () => {
  const lists = {
    servers: 'the directory', 'server-enrollment': 'your servers', 'server-approvals': 'enrollment requests', 'system-log-channels': 'system log destinations',
    'server-admins': 'server admins', 'owner-deletions': 'deletion requests', 'system-admins': 'system admins',
  };
  const nothing = { servers: [], managed_servers: [], requests: [], destinations: [], admins: [], hosted_guilds: [], unavailable_guilds: [] };
  for (const [tab, what] of Object.entries(lists)) for (const down of [false, true]) {
    const h = harness(async () => (down ? readFailure(503, 'store is down') : response(nothing)));
    const owner = tab !== 'server-approvals';
    h.app.state.me = { user: { id: '1' }, is_bot_owner: owner, is_system_admin: !owner, can_request_server_enrollment: true };
    h.app.navigate(tab);
    const states = () => [...contentOf(h).querySelectorAll('.sf-card :is(p, td[colspan])')].map(n => n.textContent);
    assert.ok(states().includes(`Loading ${what}…`), tab);
    await settle();
    assert.ok(states().some(text => (down ? text === `Could not load ${what}: store is down` : text.startsWith('No '))), tab);
    const header = contentOf(h).querySelector('.page-header');
    assert.deepEqual([...header.parentElement.children].filter(n => n !== header && !n.matches('.sf-card, .admin-section')), [], `${tab}: everything sits in a card`);
    const refresh = [...header.querySelectorAll('button')].at(-1);
    assert.deepEqual([refresh.textContent, refresh.dataset.variant, refresh.dataset.size], ['Refresh', 'default', 'sm'], tab);
  }
});

test('DataTables use Mantine striping and row borders without daisy classes', async () => {
  const { fetchImpl } = caseFixture();
  const h = harness(fetchImpl);
  const region = (await casesView(h)).querySelector('.table-scroll[role="region"]');
  assert.ok(region, 'DataTable preserves its scrollable region wrapper');
  assert.equal(region.getAttribute('aria-label'), 'Scrollable data table');
  const caseTable = region.querySelector('table');
  const retired = ['table', 'table-zebra'];
  assertClasses(caseTable, 'case DataTable', ['mantine-Table-table', 'record-table'], retired);
  assert.equal(caseTable.style.getPropertyValue('--table-striped-color'), 'var(--panel2)');
  assert.equal(caseTable.style.getPropertyValue('--table-border-color'), 'var(--shell-border)');
  assertClasses(caseTable.querySelector('tbody'), 'case DataTable body', ['mantine-Table-tbody'], []);
  const caseRow = caseTable.querySelector('tbody tr');
  assertClasses(caseRow, 'case DataTable row', ['mantine-Table-tr'], []);
  assert.equal(caseRow.getAttribute('data-striped'), 'even', 'zebra tables match even-row striping via Mantine prop');
  assert.equal(caseRow.getAttribute('data-with-row-border'), 'true', 'row borders come from Mantine Table');

  const warn = commandFixture('warn', { kind: 'warn', params: {} });
  h.app.state.config = workspaceConfig({ commands: [builtinRecord(warn, { global: null, default: warn })] });
  await nav(h, 'commands');
  const table = h.document.querySelector('.commands-table');
  assertClasses(table, 'commands DataTable', ['mantine-Table-table'], retired);
  assert.equal(table.querySelector('tbody tr').getAttribute('data-striped'), null, 'commands DataTable opts out of zebra striping');
});

test('workspace form controls render Mantine TextInput, NativeSelect, Textarea, Switch, and Checkbox without daisy classes', async () => {
  const { fetchImpl } = caseFixture();
  const h = harness(fetchImpl);
  const assertControls = (root, controls) => {
    for (const [label, selector, component, retired] of controls) {
      assertClasses(root.querySelector(selector), label, [`mantine-${component}-input`], [retired]);
    }
  };
  assertControls(await casesView(h), [
    ['native date filter', 'input[type="date"]', 'TextInput', 'input'],
    ['list filter', '.list-filters select', 'NativeSelect', 'select'],
  ]);

  h.app.state.config = workspaceConfig({
    log_channels: [{ event: 'message_delete', effective: '123456789012345678', ignore: { users: [], channels: [] } }],
  });
  const modal = await h.app.editRule({
    rule_id: 'custom:12345678',
    name: 'Custom',
    custom: true,
    effective: ruleValue({
      name: 'Custom',
      dry_run: true,
      skip_moderators: true,
      log_automod: true,
      open_case: false,
      params: { kind: 'channel_content', links: true, attachments: false, gifs: false, stickers: false, allowed_domains: [] },
      actions: [{ at: 1, action: 'warn', reason: '' }],
    }),
  });
  assertControls(modal, [
    ['rule toggle', 'input[role="switch"]', 'Switch', 'toggle'],
    ['rule checkbox', '.checkbox-group input[type="checkbox"]', 'Checkbox', 'checkbox'],
    ['rule text input', 'input[type="text"]', 'TextInput', 'input'],
  ]);

  await nav(h, 'badwords');
  assertControls(contentOf(h), [['multiline field', 'textarea', 'Textarea', 'textarea']]);
});

test('workspace cards and emptyPanel render Sentinel Paper cards without daisy classes', async () => {
  const h = harness();
  const retired = ['card', 'card-border', 'card-body', 'card-title', 'card-actions', 'bg-base-100', 'bg-base-200', 'rounded-box', 'hero', 'hero-content', 'hero-copy'];
  const assertNoRetired = (root, label) => {
    assertClasses(root, label, [], retired);
    for (const name of retired) assert.equal(root.querySelector(`.${name}`), null, `${label} subtree must not have .${name}`);
  };

  h.app.state.config = workspaceConfig({
    rules: [{ rule_id: 'badword', name: 'Badwords', effective: { enabled: true, dry_run: false, actions: [{ at: 1, action: 'warn' }] } }],
  });
  await nav(h, 'badwords');
  const badwordsCards = [...h.document.querySelectorAll('#content .sf-card')];
  assert.equal(badwordsCards.length, 5, 'badwords renders status, add, table, collapsible tester and notes Sentinel cards');
  for (const card of badwordsCards) {
    assertClasses(card, 'badwords card', ['mantine-Paper-root'], []);
    assert.equal(card.getAttribute('data-with-border'), 'true', 'card has Paper border');
    assert.ok(card.querySelector('.sf-card-body'), 'card uses .sf-card-body');
  }
  assertClasses(h.document.querySelector('#content details.list-extra'), 'collapsible tester', ['mantine-Paper-root', 'sf-card'], []);
  assertNoRetired(contentOf(h), 'badwords workspace');

  h.app.state.config = null;
  h.app.state.configRead = { activity: 'idle', error: 'Temporary outage' };
  h.app.renderTab();
  await settle();
  const empty = h.document.querySelector('#content .sf-empty-panel');
  assertClasses(empty, 'emptyPanel', ['mantine-Paper-root', 'sf-card'], []);
  assert.equal(empty.getAttribute('data-with-border'), 'true', 'emptyPanel uses Paper border');
  assert.ok(empty.querySelector('.sf-empty-panel-copy'), 'emptyPanel wraps copy cleanly');
  assertNoRetired(empty, 'emptyPanel');
});

test('in-app Sentinel confirmation modal handles Cancel, Close, Accept, destructive tone and never calls native confirm', async () => {
  const deleted = [];
  const h = harness(async (url, opts) => {
    if (url === '/api/system-admins') {
      return response({
        admins: [{ grant_id: 'g1', user_id: '555000111' }, { grant_id: 'g2', user_id: '555000222' }],
        names: { 555000111: { display_name: 'Kit', username: 'kit.mod' } },
      });
    }
    if (url.startsWith('/api/system-admins/') && opts?.method === 'DELETE') {
      deleted.push(url);
      return response({ changed: true });
    }
    return response({});
  }, new Map(), new Map(), null);
  h.app.state.me = { user: { id: '1' }, is_bot_owner: true };
  await nav(h, 'system-admins');
  assert.deepEqual([...contentOf(h).querySelectorAll('.ban-person-text')].map(n => n.textContent), ['Kit@kit.mod555000111', 'Discord user555000222']);
  const dialog = () => h.document.querySelector('[data-confirm-dialog]');
  async function openDialog() {
    await clickButton(contentOf(h), 'Revoke access');
    assert.ok(dialog(), 'in-app confirmation modal opens');
  }
  async function closeDialog(label, selector, requests) {
    await fire(dialog().querySelector(selector), 'click');
    assert.equal(dialog(), null, `${label} closes modal`);
    assert.deepEqual(deleted, requests, `delete requests after ${label}`);
  }

  await openDialog();
  assert.equal(dialog().getAttribute('role'), 'dialog');
  assert.equal(dialog().getAttribute('aria-modal'), 'true');
  const titleEl = dialog().querySelector('.sf-confirm-title');
  const msgEl = dialog().querySelector('.sf-confirm-message');
  assert.equal(h.document.getElementById(dialog().getAttribute('aria-labelledby')), titleEl, 'aria-labelledby resolves to Modal.Title');
  assert.equal(h.document.getElementById(dialog().getAttribute('aria-describedby'))?.textContent, msgEl.textContent, 'aria-describedby resolves to the confirmation message only (excluding footer buttons)');
  assert.match(titleEl.textContent, /Revoke system admin/);
  assert.equal(msgEl.textContent, 'Revoke system admin access for Kit (@kit.mod), Discord user 555000111?');
  assert.equal(dialog().querySelector('[data-confirm-accept]').style.getPropertyValue('--button-bg'), 'var(--bad)', 'destructive confirm uses red filled button');
  await closeDialog('Cancel', '[data-confirm-cancel]', []);

  await openDialog();
  await closeDialog('CloseButton', 'button[aria-label="Close confirmation"]', []);

  await openDialog();
  await closeDialog('Accept', '[data-confirm-accept]', ['/api/system-admins/555000111']);
});

test('overhauled Sentinel pages render pageHeader, SentinelCard, and .sf-list without bare headings or dead modifiers', async () => {
  const grantedServer = { guild_id: '444', guild_name: 'Alpha', status: 'active', request_id: 'er1' };
  const reads = {
    '/api/system-admins': { admins: [{ grant_id: 'g1', user_id: '111' }] },
    '/api/system-log-channels': { destinations: [{ guild_id: '987654321098765432', guild_name: 'First', enrollment: { id: 'e1' }, channel_id: '222', approved: true }] },
    '/api/server-enrollments': {
      grant: { grant_id: 'ga1' },
      managed_servers: [{ id: '444', name: 'Alpha', status: 'set_up', role: 'owner', member_count: 10, can_request: false }],
      requests: [],
    },
    '/api/server-enrollments/pending': {
      admin_requests: [{ request_id: 'ar1', user_id: '333' }],
      requests: [{ request_id: 'er1', guild_id: '444', guild_name: 'Alpha', user_id: '333', needs_admin_approval: false }],
      names: { 333: { display_name: 'Ada', username: null } },
    },
    '/api/server-admins': { admins: [{ grant_id: 'ga1', user_id: '333', server_limit: 2, guilds: [grantedServer] }] },
    '/api/owner-servers': { servers: [{ guild_id: '987654321098765432', name: 'First', active: true, member_count: 5, enrollment_id: 'e1' }] },
    [OWNER_DELETIONS]: { requests: [], hosted_guilds: [], unavailable_guilds: [] },
  };
  const guildReads = {
    'access-roles': { roles: [{ role_id: '9001', level: 'dashboard' }], ttl_secs: 60, revision: 'r1' },
    deletions: { enrollment_id: 'e1', requests: [] },
    actions: [],
    cases: { cases: [], names: {}, summaries: {}, total: 0 },
    bans: { bans: [], names: {}, moderators: [], total: 0 },
    events: { events: [], names: {} },
    members: { members: [] },
    'member-sync': { status: 'not_started', coverage: 'not_started' },
    'server-names': { roles: [{ id: '9001', name: 'Helpers', color: 0 }], channels: [] },
    analytics: { series: [], heatmap: [], top_rules: [], mod_action_kinds: [], moderators: [] },
  };
  const h = harness(async (url) => {
    const [, guildRead] = url.match(/^\/api\/guilds\/\d+\/([a-z-]+)/) ?? [];
    return response(reads[url] ?? guildReads[guildRead] ?? {});
  });
  h.app.state.me = { user: { id: '1' }, is_bot_owner: true, is_system_admin: true, can_request_server_enrollment: true };
  h.app.state.guilds[0].can_handle_deletions = true;
  h.app.state.config = workspaceConfig({
    rules: [
      { rule_id: 'badword', name: 'Badwords', effective: { enabled: true, dry_run: false, actions: [{ at: 1, action: 'warn' }] } },
      { rule_id: 'known_spam', name: 'Known spam', effective: { enabled: true, dry_run: false, actions: [{ at: 1, action: 'ban' }] } },
      { rule_id: 'attachment_flood', name: 'Exact image spam', effective: { enabled: true, dry_run: false, params: { mode: 'exact_image', window_secs: 10, min_channels: 2, min_attachments: 2 }, actions: [{ at: 1, action: 'delete' }, { at: 1, action: 'ban' }] } },
    ],
    commands: [{ name: 'stats', builtin: true, system_admin_only: true, effective: { name: 'stats', aliases: [], description: 'Status' } }],
    log_channels: [{ event: 'automod', effective: '0', ignore: { users: [], channels: [] } }],
    known_spam: [],
    known_bad_images: [],
    templates: [{ event: 'automod', effective: 'hi', shipped: 'hi' }],
    event_types: ['automod'],
  });

  for (const tab of ['system-admins', 'system-log-channels', 'server-approvals', 'server-admins', 'server-enrollment']) {
    await nav(h, tab);
    assert.ok(contentOf(h).querySelector('.page-header h2'), `${tab} renders .page-header h2`);
    assert.ok(contentOf(h).querySelector('.sf-card :is(.sf-list .sf-list-row, .record-table tbody .ban-person)'), `${tab} renders its records inside SentinelCard`);
    assert.equal(contentOf(h).querySelector('.list, .list-row, .list-col-grow'), null, `${tab} has no bare .list/.list-row/.list-col-grow`);
    if (tab === 'server-approvals') assert.deepEqual([...contentOf(h).querySelectorAll('.ban-person-name')].map(n => n.textContent), ['Ada', 'Alpha', 'Ada'], 'both request lists name the applicant');
  }

  for (const tab of ['cases', 'bans', 'members', 'events', 'actions', 'servers', 'badwords', 'known-spam', 'known-bad-images', 'templates', 'commands', 'logchannels', 'settings', 'deletions', 'owner-deletions', 'analytics']) {
    await nav(h, tab);
    assert.ok(contentOf(h).querySelector('.page-header h2'), `${tab} renders .page-header h2`);
    assert.ok(contentOf(h).querySelector('.sf-card'), `${tab} renders SentinelCard surfaces`);
    for (const h2 of contentOf(h).querySelectorAll('h2')) {
      assert.ok(h2.closest('.page-header, .sf-empty-panel'), `${tab} has no bare h2 outside .page-header`);
    }
  }

  // The bot owner's global settings close the page in the Administrator box.
  await nav(h, 'settings');
  assert.match(contentOf(h).querySelector('.settings-cards > :last-child.admin-section').textContent, /Administrator.*Global defaults \(applies to all servers\).*Global prefix/);

  // Preview mode AccessRolesCard uses Sentinel .sf-list instead of a raw <ul>, with role names, and hides the owner's box.
  h.app.state.me = { user: { id: '1' }, is_bot_owner: true, preview: { profile: 'administrator', guild_id: h.app.state.guildId } };
  await nav(h, 'settings');
  assert.match(h.document.querySelector('#content .sf-card .sf-list .sf-list-row').textContent, /@Helpers.*Dashboard/);
  assert.doesNotMatch(contentOf(h).textContent, /Global (defaults|prefix)/);
});

// Runs `script` in the built app, with `wait` and `editSettings` in scope, and returns the value it reports.
async function runInWorkspace(browser, label, script) {
  const evaluated = await browser.send('script.evaluate', {
    target: { context: browser.context },
    awaitPromise: true,
    expression: `(async () => {
      const wait = (fn, label) => new Promise((resolve, reject) => {
        const start = Date.now();
        const tick = () => {
          const val = fn();
          if (val) return resolve(val);
          if (Date.now() - start > 5000) return reject(new Error('Timed out: ' + label));
          setTimeout(tick, 25);
        };
        tick();
      });
      const editSettings = async (value) => {
        (await wait(() => document.querySelector('#hub-nav [data-hub="config"]'), 'config hub')).click();
        (await wait(() => document.querySelector('#tabs [data-tab="settings"]'), 'settings tab')).click();
        const input = await wait(() => document.querySelector('#content input[type="text"]'), 'settings input');
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(input, value);
        input.dispatchEvent(new Event('input', { bubbles: true }));
        await wait(() => document.querySelector('#workspace-status')?.textContent === 'Unsaved changes', 'dirty status');
      };
      ${script}
    })()`,
  });
  assert.ok(evaluated.result, `Firefox ${label} script failed: ${JSON.stringify(evaluated.exceptionDetails)}`);
  return JSON.parse(evaluated.result.value);
}

test('in-app confirmation modal dismisses on Escape and keeps Sentinel contrast in Light and Dark themes in Firefox', { timeout: 60000 }, async t => {
  const session = await withBuiltFirefox(t, () => serveBuiltApp(() => false, undefined, {}, (url, json) => {
    if (!url.pathname.endsWith('/config')) return false;
    json(workspaceConfig({ rules: [ruleRecord('mention_spam', 'Mention spam', ruleValue())] }));
    return true;
  }));
  if (!session) return;
  const { origin, browser } = session;
  await browser.send('browsingContext.navigate', { context: browser.context, url: `${origin}/`, wait: 'complete' });

  const outcome = await runInWorkspace(browser, 'theme', `
      let nativeConfirmCalled = false;
      window.confirm = () => { nativeConfirmCalled = true; return false; };
      await editSettings('dirty-val');

      const checks = {};
      for (const theme of ['light', 'dark']) {
        document.querySelector('[aria-label="Appearance"] [aria-label="' + (theme === 'dark' ? 'Dark' : 'Light') + ' theme"]').click();
        await wait(() => document.documentElement.dataset.theme === theme, 'theme ' + theme);

        document.querySelector('#hub-nav [data-hub="command"]').click();
        const modal = await wait(() => document.querySelector('[data-confirm-dialog]'), 'confirm modal ' + theme);
        const focused = await wait(() => document.querySelector('[data-confirm-dialog] :focus'), 'confirm focus ' + theme);
        const msg = modal.querySelector('.sf-confirm-message');
        const style = getComputedStyle(modal);
        const msgStyle = getComputedStyle(msg);
        checks[theme] = {
          role: modal.getAttribute('role'),
          modal: modal.getAttribute('aria-modal'),
          bg: style.backgroundColor,
          fg: msgStyle.color,
          message: msg.textContent,
        };
        focused.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
        await wait(() => !document.querySelector('[data-confirm-dialog]'), 'escape closes ' + theme);
      }
      return JSON.stringify({ nativeConfirmCalled, stillDirty: document.querySelector('#content input[type="text"]')?.value === 'dirty-val', checks });`);
  assert.equal(outcome.nativeConfirmCalled, false, 'Firefox never calls native confirm()');
  assert.equal(outcome.stillDirty, true, 'Escape dismiss preserves unsaved draft');
  for (const theme of ['light', 'dark']) {
    assert.equal(outcome.checks[theme].role, 'dialog');
    assert.equal(outcome.checks[theme].modal, 'true');
    assert.equal(outcome.checks[theme].message, 'Discard unsaved changes?');
    assert.notEqual(outcome.checks[theme].bg, outcome.checks[theme].fg, `${theme} dialog text contrasts with surface`);
  }
  assert.notEqual(outcome.checks.light.bg, outcome.checks.dark.bg, 'Light and Dark dialogs use distinct theme surfaces');

  // Only a real key press, not a dispatched event, lets the answer run before the editor below hears the same Escape.
  await browser.send('browsingContext.navigate', { context: browser.context, url: `${origin}/?tab=rules`, wait: 'complete' });
  await runInWorkspace(browser, 'reset over the editor', `
      const click = async (root, label) => (await wait(() => [...document.querySelectorAll(root + ' button')].find(b => b.textContent === label), label)).click();
      await click('.sf-wb-inspector', 'Full editor');
      await click('.rule-editor', 'Reset to global');
      await wait(() => document.querySelector('[data-confirm-dialog] :focus'), 'confirm focus');
      return 'null';`);
  await browser.send('input.performActions', { context: browser.context, actions: [{
    type: 'key', id: 'kbd', actions: ['keyDown', 'keyUp'].map(type => ({ type, value: '\uE00C' })),
  }] });
  assert.equal(await runInWorkspace(browser, 'Escape over the editor', `
      await wait(() => !document.querySelector('[data-confirm-dialog]'), 'Escape answers the question');
      return JSON.stringify(Boolean(document.querySelector('.rule-editor')));`), true, 'Escape cancels the reset and leaves the editor open');

  // Enlarged text (64px default font) on a 320x640 viewport: action labels wrap cleanly inside buttons and focused action is visible on open.
  const enlarged = await launchFirefox(64);
  try {
    await enlarged.send('browsingContext.setViewport', { context: enlarged.context, viewport: { width: 320, height: 640 } });
    await enlarged.send('browsingContext.navigate', { context: enlarged.context, url: `${origin}/`, wait: 'complete' });
    const m = await runInWorkspace(enlarged, '64px', `
        const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
        await editSettings('dirty-enlarged');
        document.querySelector('#hub-nav [data-hub="command"]').click();
        const modal = await wait(() => document.querySelector('[data-confirm-dialog]'), 'confirm modal 64px');
        await wait(() => document.querySelector('[data-confirm-dialog] :focus'), 'confirm focus 64px');
        await frame();
        const modalRect = modal.getBoundingClientRect();
        const focused = document.activeElement;
        const focusedRect = focused.getBoundingClientRect();
        const buttons = [...modal.querySelectorAll('.sf-confirm-footer button')].map((button) => {
          const label = button.querySelector('.mantine-Button-label') || button;
          const range = document.createRange();
          range.selectNodeContents(label);
          return {
            text: button.textContent.trim(),
            btnRect: button.getBoundingClientRect().toJSON(),
            textRect: range.getBoundingClientRect().toJSON(),
          };
        });
        return JSON.stringify({
          viewport: { width: innerWidth, height: innerHeight },
          modalRect: modalRect.toJSON(),
          focusedText: focused.textContent.trim(),
          focusedRect: focusedRect.toJSON(),
          buttons,
        });`);
    assert.equal(m.buttons.length, 2, JSON.stringify(m));
    for (const b of m.buttons) {
      assert.ok(b.btnRect.right <= m.modalRect.right + 1, `button fits inside dialog: ${JSON.stringify(b)}`);
      assert.ok(
        b.textRect.left >= b.btnRect.left - 1 && b.textRect.right <= b.btnRect.right + 1 &&
        b.textRect.top >= b.btnRect.top - 1 && b.textRect.bottom <= b.btnRect.bottom + 1,
        `label text bounds fit inside button without clipping: ${JSON.stringify(b)}`,
      );
    }
    assert.equal(m.focusedText, 'Keep editing');
    assert.ok(
      m.focusedRect.top >= m.modalRect.top - 1 && m.focusedRect.bottom <= m.modalRect.bottom + 1 &&
      m.focusedRect.top >= 0 && m.focusedRect.bottom <= m.viewport.height + 1,
      `initially focused action is visible on open: ${JSON.stringify(m)}`,
    );
  } finally {
    await enlarged.close();
  }
});
