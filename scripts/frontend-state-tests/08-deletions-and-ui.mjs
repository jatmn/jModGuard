import { deletionResultText } from '../../frontend/deletions-model.js';
import {
  NodeAbortSignal,
  dispatch,
  fire,
  fixtureClockEpoch,
  harness,
  launchFirefox,
  openTooltip,
  response,
  serveBuiltApp,
  settle,
  test,
  withBuiltFirefox,
} from '../frontend-state-harness.mjs';
import assert from '../frontend-test-assert.mjs';
import {
  banRows,
  caseFixture,
  casesView,
  configuredDashboard,
  ownerHarness,
  unknownDatabase,
  usageDatabase,
  usageOverview,
} from './shared.mjs';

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
  const sample = {
    request_id: 'abcdef0123456789abcdef0123456789', state: 'complete', subject_id: '123456789012345678', completed_at_ms: Date.UTC(2026, 10, 30),
    result: { directory_entries: 1, message_snapshots: 4, cases_redacted: 2, retained_active_bans: 1 },
  };
  const text = deletionResultText(sample, 'First');
  assert.match(text, /reference ABCDEF01/);
  assert.match(text, /1 member-directory entries, 4 saved message snapshots, 2 moderation cases edited/);
  assert.match(text, /active ban keeps only your Discord ID/);
  assert.match(text, /were not changed/);
  assert.doesNotMatch(text, /123456789012345678/, 'non-null requester ID must not leak into the result');
  assert.doesNotMatch(text, /\d{15,}/, 'no Discord ID in the result');
  assert.equal(deletionResultText({ ...sample, subject_id: null }, 'First'), text);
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

test('fleet deletion participation follows the earliest request time and preserves unknown server status', async () => {
  const requestId = 'c'.repeat(32);
  const complete = (created_at_ms) => ({
    request_id: requestId, state: 'complete', subject_id: null, created_at_ms, completed_at_ms: 30, result: {},
  });
  let hosted = [];
  let unavailable = [];
  const h = ownerHarness(async (url) => url.endsWith('/api/owner/deletions') ? response({
    requests: [{ request_id: requestId, guilds: [
      { guild_id: '10', request: complete(20) }, { guild_id: '11', request: complete(10) },
    ] }],
    hosted_guilds: [{ guild_id: '10', joined_at_ms: 1 }, { guild_id: '11', joined_at_ms: 2 }, ...hosted],
    unavailable_guilds: unavailable,
  }) : new Promise(() => {}));
  h.app.navigate('owner-deletions');
  await settle();
  for (const [joined, participates] of [[9, true], [10, true], [11, false], [null, true]]) {
    for (const status of ['readable', 'unreadable', 'absent from roster']) {
      hosted = status === 'absent from roster' ? [] : ['42', '33'].map(guild_id => ({ guild_id, joined_at_ms: joined }));
      unavailable = status === 'readable' ? [] : ['42', '33'];
      const refresh = [...h.document.querySelectorAll('#content button')].find(n => n.textContent === 'Refresh');
      await fire(refresh, 'click');
      const content = h.nodes.get('#content').textContent;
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
  const text = deletionResultText({
    request_id: 'abcdef0123456789abcdef0123456789', state: 'complete', subject_id: null, completed_at_ms: Date.UTC(2026, 10, 30),
    result: { retained_active_bans: 1 },
  }, 'First');
  assert.doesNotMatch(text, /We found no stored data about your account\./);
  assert.match(text, /Apart from the active ban described below/);
  assert.match(text, /active ban keeps only your Discord ID/);
});

async function openOwnerDeletionForm(h, t) {
  const input = () => h.document.querySelector('#content input[placeholder="123456789012345678"]');
  const button = label => [...h.document.querySelectorAll('#content button')].find(n => n.textContent === label);
  const content = () => h.nodes.get('#content').textContent;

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
    dispatch(button('Record request'), 'click');
    await waitForRender(saved ? 'the partial-create error and saved request' : 'the new request form', () =>
      button('Record request')?.disabled === false &&
      Boolean(button('Start a new request instead')) === saved &&
      (!saved || h.toast()?.textContent.includes('Select Record request again to finish request ')));
  }

  async function refresh(status) {
    const hasUpdatedRow = () => [...h.document.querySelectorAll('#content tbody tr')].some(row =>
      row.textContent.includes(status));
    assert.equal(hasUpdatedRow(), false, `the old list already contains ${status}`);
    dispatch(button('Refresh'), 'click');
    await waitForRender(status, hasUpdatedRow);
  }

  h.app.navigate('owner-deletions');
  await waitForRender('the initial deletion list', () => content().includes('No operator deletion requests.'));
  // The partial-create error quotes this reference. Its digits must not sign the owner out.
  t.mock.method(h.window.crypto, 'randomUUID', () => 'ab401cde-1234-4567-89ab-0123456789ab', { times: 1 });
  return { input, button, content, record, refresh, waitForRender };
}

test('an owner request recovers a partial create under the same ID and reports the last completion', async t => {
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
  const { input, button, content, record, refresh, waitForRender } = await openOwnerDeletionForm(h, t);
  input().value = '4242';
  dispatch(input(), 'input');
  await record({ saved: true });
  assert.equal(input().value, '4242', 'a partial create keeps the entered account');
  await record({ saved: false });
  assert.equal(puts.length, 2);
  assert.equal(puts[1][0], puts[0][0], 'the retry reuses the original request ID');
  assert.equal(input().value, '', 'a finished create clears the form');

  // An unfinished request missing a server offers to record it under the same ID.
  rows = [{ guild_id: '10', request: { request_id: id, state: 'verifying', subject_id: '4242', created_at_ms: day(1), result: {} } }];
  recoveryOpen = true;
  await refresh('Waiting for verification');
  assert.match(content(), /Not recorded in 1 server: 20\./);
  dispatch(button('Record in the missing servers'), 'click');
  await waitForRender('the missing-server receipt', () =>
    button('Refresh')?.disabled === false && h.toast()?.textContent === 'Request recorded in the missing servers');
  assert.deepEqual(puts[2], [id, { subject_id: '4242' }]);

  // Once the API reports the window closed it can take no more servers.
  rows = [{ guild_id: '10', request: { request_id: id, state: 'queued', subject_id: '4242', created_at_ms: day(1), result: {} } }];
  recoveryOpen = false;
  await refresh('In progress');
  assert.match(content(), /Not recorded in 1 server: 20\. Record a new request to cover them\./);
  assert.equal(button('Record in the missing servers'), undefined);

  // Both servers finished on different days; server 30 joined later and is unreadable.
  rows = [
    { guild_id: '10', request: { request_id: id, state: 'complete', subject_id: null, created_at_ms: day(1), completed_at_ms: day(3), result: { warnings: 1 } } },
    { guild_id: '20', request: { request_id: id, state: 'complete', subject_id: null, created_at_ms: day(1), completed_at_ms: day(9), result: {} } },
  ];
  await refresh('Account ID removed');
  assert.doesNotMatch(content(), /their status is unknown/, 'a later-joined unreadable server does not block');
  assert.match(content(), /Result for the requester/);
  const last = new Date(day(9)).toLocaleDateString(undefined, { year: 'numeric', month: 'long', day: 'numeric' });
  assert.ok(content().includes(`completed on ${last}`), 'the receipt uses the last completion');
});

test('an owner create whose saved request ID has closed starts a new request', async t => {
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
  const { input, button, content, record } = await openOwnerDeletionForm(h, t);
  input().value = '4242';
  dispatch(input(), 'input');
  await record({ saved: true });
  assert.match(content(), /Record request finishes request AB401CDE for account 4242/);
  assert.ok(button('Start a new request instead'), 'the owner can leave the saved request explicitly');
  await record({ saved: false });
  assert.equal(puts[1], puts[0], 'a recoverable create keeps its ID');
  assert.doesNotMatch(content(), /Record request finishes request/, 'a closed ID is dropped');
  assert.equal(input().value, '4242', 'the account stays entered');
  await record({ saved: false });
  assert.equal(puts.length, 3);
  assert.notEqual(puts[2], puts[0], 'the next attempt starts a new request');
  assert.equal(input().value, '');

  // Leaving a saved request explicitly also starts a new one.
  input().value = '5353';
  dispatch(input(), 'input');
  puts.length = 0;
  await record({ saved: true });
  dispatch(button('Start a new request instead'), 'click');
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
  const fleetHub = () => h.document.querySelector('#hub-nav [data-hub="fleet"]');
  assert.equal(h.document.querySelector('[data-rail-fleet]'), null);
  assert.equal(fleetHub().textContent, 'Fleet & Access');
  await fire(fleetHub(), 'click');
  assert.equal(h.app.state.tab, 'servers');

  // Clicking the already-selected server from Fleet returns to its workspace.
  await fire(railButtons()[1], 'click');
  await settle();
  assert.equal(h.app.state.tab, 'dashboard', 'clicking already-selected server from Fleet opens Command Center');

  // Clicking a different server from Fleet switches guild and opens Command Center.
  await fire(fleetHub(), 'click');
  assert.equal(h.app.state.tab, 'servers');
  await fire(railButtons()[0], 'click');
  await settle();
  assert.equal(h.app.state.guildId, h.app.state.guilds[0].id);
  assert.equal(h.app.state.tab, 'dashboard', 'clicking another server from Fleet opens its Command Center');
});

test('expandable server rail shows enlarged icons, names, status, account controls, persists state, and survives blocked storage', async () => {
  const storage = new Map();
  const makeGuilds = () => [
    { id: '987654321098765432', name: 'Alpha Community', icon: 'hash1', enrollment_status: 'set_up', access: 'manage', can_ban_members: true, can_delete_cases: true },
    { id: '987654321098765433', name: 'Very Long Beta Guild Name That Should Truncate Cleanly', icon: null, enrollment_status: 'pending', access: 'manage', can_ban_members: true, can_delete_cases: true },
  ];
  const setupRail = (sharedStorage) => {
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
    h.app.navigate('dashboard');
    return h;
  };

  const h = setupRail(storage);
  await settle();
  const rail = () => h.document.querySelector('#server-rail');
  const toggle = () => h.document.querySelector('[data-rail-toggle]');
  const railButtons = () => [...h.document.querySelectorAll('.sf-rail-guilds .sf-srv-btn')];
  const account = () => rail().querySelector('button#logout-btn');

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
  assert.ok(railButtons()[0].querySelector('.sf-srv-dot:not(.sf-srv-dot-pending)'));
  assert.equal(railButtons()[1].getAttribute('aria-label'), 'Very Long Beta Guild Name That Should Truncate Cleanly — Pending');
  assert.equal(h.document.querySelector('.workspace-header :is(#owner-tools, select, #user-chip, #logout-btn)'), null);
  assert.match(account().getAttribute('aria-label'), /Sign out.*owner/);
  assert.match(account().title, /Sign out.*owner/);
  const appearance = rail().querySelector('select[aria-label="Appearance"]');
  assert.ok(appearance.closest('.theme-picker').querySelector('svg[aria-hidden="true"]'));
  assert.match((await openTooltip(appearance)).textContent, /Appearance.*theme/);
  assert.deepEqual([...appearance.options].map(option => option.text), ['System', 'Light', 'Dark']);
  appearance.value = 'dark';
  await fire(appearance, 'change');
  assert.equal(h.document.documentElement.dataset.theme, 'dark');
  assert.equal(storage.get('jmodguard.theme'), 'dark');

  // Expand rail: shows brand name, full server names with tooltip title, accessible enrollment status, and the account card.
  await fire(toggle(), 'click');
  await settle();
  assert.equal(rail().classList.contains('sf-rail-expanded'), true);
  assert.equal(rail().getAttribute('data-rail-expanded'), 'true');
  assert.equal(toggle().getAttribute('aria-expanded'), 'true');
  assert.equal(toggle().getAttribute('aria-label'), 'Collapse server rail');
  assert.equal(h.document.querySelector('.sf-brand-name').textContent, 'jModGuard');
  assert.equal(railButtons()[0].querySelector('.sf-srv-name').textContent, 'Alpha Community');
  assert.equal(railButtons()[0].textContent, 'Alpha Community');
  assert.equal(railButtons()[0].getAttribute('aria-label'), 'Alpha Community — Set up');
  assert.equal(railButtons()[1].querySelector('.sf-srv-name').textContent, 'Very Long Beta Guild Name That Should Truncate Cleanly');
  assert.equal(railButtons()[1].querySelector('.sf-srv-name').getAttribute('title'), 'Very Long Beta Guild Name That Should Truncate Cleanly');
  assert.equal(railButtons()[1].querySelector('.sf-srv-status').textContent, 'Pending');
  assert.ok(railButtons()[1].querySelector('.sf-srv-dot-pending'));
  assert.equal(account().querySelector('#user-chip').textContent, 'owner');
  assert.match(account().textContent, /Sign out/);
  assert.doesNotMatch(rail().textContent, /Fleet & Access/);
  assert.equal(storage.get('jmodguard.railExpanded'), 'true');

  // Selection and the Fleet hub keep working while expanded and leave expanded state intact.
  await fire(railButtons()[1], 'click');
  await settle();
  assert.equal(h.app.state.guildId, '987654321098765433');
  assert.equal(rail().classList.contains('sf-rail-expanded'), true);
  const pending = h.nodes.get('.getting-started button');
  assert.match(pending.textContent, /Enrollment pending.*Your servers/);
  assert.equal(h.document.querySelectorAll('.getting-started, .setup-guidance').length, 1);
  await fire(pending, 'click');
  await settle();
  assert.equal(h.app.state.tab, 'server-enrollment');
  const notices = h.document.querySelectorAll('.getting-started, .setup-guidance');
  assert.equal(notices.length, 1, 'Your servers only shows the enrollment notice for a manager');
  assert.equal(notices[0].getAttribute('aria-label'), 'Server enrollment');
  assert.match(notices[0].textContent, /Awaiting approval/);
  await fire(h.document.querySelector('#hub-nav [data-hub="fleet"]'), 'click');
  await settle();
  assert.equal(h.app.state.tab, 'servers');
  assert.equal(h.nodes.get('.setup-guidance'), null);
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
  assert.equal(reloaded.document.querySelectorAll('.sf-rail-guilds .sf-srv-name').length, 0);
  assert.equal(storage.get('jmodguard.railExpanded'), 'false');

  // Cross-tab storage events sync rail state without remounting.
  reloaded.window.dispatchEvent(new reloaded.window.StorageEvent('storage', { key: 'jmodguard.railExpanded', newValue: 'true' }));
  await settle();
  assert.equal(reloaded.document.querySelector('#server-rail').classList.contains('sf-rail-expanded'), true);
  assert.equal(reloaded.document.querySelector('.sf-body').classList.contains('sf-body-rail-expanded'), true);
  reloaded.window.dispatchEvent(new reloaded.window.StorageEvent('storage', { key: 'jmodguard.railExpanded', newValue: 'false' }));
  await settle();
  assert.equal(reloaded.document.querySelector('#server-rail').classList.contains('sf-rail-expanded'), false);
  assert.equal(reloaded.document.querySelector('.sf-body').classList.contains('sf-body-rail-expanded'), false);

  // Blocked browser storage starts collapsed without throwing and toggles cleanly in memory.
  const blockedStorage = { get() { throw new Error('blocked'); }, set() { throw new Error('blocked'); } };
  const blocked = setupRail(blockedStorage);
  await settle();
  assert.equal(blocked.document.querySelector('#server-rail').classList.contains('sf-rail-expanded'), false);
  await fire(blocked.document.querySelector('[data-rail-toggle]'), 'click');
  await settle();
  assert.equal(blocked.document.querySelector('#server-rail').classList.contains('sf-rail-expanded'), true);
});

test('an unpinned server rail collapses only after changing workspace pages', async () => {
  const storage = new Map([['jmodguard.railExpanded', 'true']]);
  const h = harness(undefined, storage, undefined, null);
  h.app.state.config = { ...configuredDashboard(), global_settings: {}, settings_override: {} };
  h.app.navigate('settings');
  await settle();
  const expanded = () => h.nodes.get('[data-rail-toggle]').getAttribute('aria-expanded');
  const pin = h.nodes.get('.sf-rail-head button[aria-label="Keep open"]');
  assert.equal(pin?.getAttribute('aria-pressed'), 'true', 'saved expansion restores a pinned rail');
  await fire(pin, 'click');
  assert.equal(pin.getAttribute('aria-pressed'), 'false');
  assert.equal(storage.get('jmodguard.railExpanded'), 'false');
  await fire(h.nodes.get('#tabs [data-tab="settings"]'), 'click');
  assert.equal(expanded(), 'true', 'reselecting the current page leaves the unpinned rail open');

  const input = h.nodes.get('#content input[type="text"]');
  input.value = 'new';
  await fire(input, 'input');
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

test('workspace cards and emptyPanel render Sentinel Paper cards without daisy classes', async () => {
  const h = harness();
  const retired = ['card', 'card-border', 'card-body', 'card-title', 'card-actions', 'bg-base-100', 'bg-base-200', 'rounded-box', 'hero', 'hero-content', 'hero-copy'];
  const assertNoRetired = (root, label) => {
    for (const cls of retired) {
      assert.equal(root.classList?.contains(cls) || false, false, `${label} must not have .${cls}`);
      assert.equal(root.querySelector(`.${cls}`), null, `${label} subtree must not have .${cls}`);
    }
  };

  h.app.state.config = {
    enrollment_id: 'e1',
    settings: { prefix: '!', bot_name: '' },
    global_settings: { prefix: '!' },
    rules: [{ rule_id: 'badword', name: 'Badwords', effective: { enabled: true, dry_run: false, actions: [{ at: 1, action: 'warn' }] } }],
    commands: [],
    log_channels: [],
    badwords: [],
    templates: [],
  };
  h.app.navigate('badwords');
  await settle();
  const badwordsCards = [...h.document.querySelectorAll('#content .sf-card')];
  assert.equal(badwordsCards.length, 4, 'badwords renders status, add, table, and collapsible tester Sentinel cards');
  for (const card of badwordsCards) {
    assert.ok(card.classList.contains('mantine-Paper-root'), 'card renders Mantine Paper');
    assert.equal(card.getAttribute('data-with-border'), 'true', 'card has Paper border');
    assert.ok(card.querySelector('.sf-card-body'), 'card uses .sf-card-body');
  }
  const tester = h.document.querySelector('#content details.list-extra');
  assert.ok(tester?.classList.contains('mantine-Paper-root'), 'collapsible tester renders directly as Paper details');
  assert.ok(tester.classList.contains('sf-card'));
  assertNoRetired(h.document.querySelector('#content'), 'badwords workspace');

  h.app.state.config = null;
  h.app.state.configRead = { activity: 'idle', error: 'Temporary outage' };
  h.app.renderTab();
  await settle();
  const empty = h.document.querySelector('#content .sf-empty-panel');
  assert.ok(empty, 'emptyPanel renders .sf-empty-panel');
  assert.ok(empty.classList.contains('mantine-Paper-root'), 'emptyPanel uses Mantine Paper');
  assert.ok(empty.classList.contains('sf-card'), 'emptyPanel uses .sf-card');
  assert.equal(empty.getAttribute('data-with-border'), 'true', 'emptyPanel uses Paper border');
  assert.ok(empty.querySelector('.sf-empty-panel-copy'), 'emptyPanel wraps copy cleanly');
  assertNoRetired(empty, 'emptyPanel');
});

test('in-app Sentinel confirmation modal handles Cancel, Close, Accept, destructive tone and never calls native confirm', async () => {
  const deleted = [];
  const h = harness(async (url, opts) => {
    if (url === '/api/system-admins') return response({ admins: [{ grant_id: 'g1', user_id: '555000111' }] });
    if (url.startsWith('/api/system-admins/') && opts?.method === 'DELETE') {
      deleted.push(url);
      return response({ changed: true });
    }
    return response({});
  }, new Map(), new Map(), null);
  h.app.state.me = { user: { id: '1' }, is_bot_owner: true };
  h.app.navigate('system-admins');
  await settle();

  const revokeButton = () => [...h.document.querySelectorAll('#content button')].find(b => b.textContent === 'Revoke access');
  assert.ok(revokeButton(), 'Revoke access button renders inside Sentinel list');

  // 1. Open dialog and dismiss with Cancel.
  await fire(revokeButton(), 'click');
  const dialog = h.document.querySelector('[data-confirm-dialog]');
  assert.ok(dialog, 'in-app confirmation modal opens');
  assert.equal(dialog.getAttribute('role'), 'dialog');
  assert.equal(dialog.getAttribute('aria-modal'), 'true');
  const labelledBy = dialog.getAttribute('aria-labelledby');
  const describedBy = dialog.getAttribute('aria-describedby');
  assert.ok(labelledBy, 'dialog links title via aria-labelledby');
  assert.ok(describedBy, 'dialog links message via aria-describedby');
  const titleEl = dialog.querySelector('.sf-confirm-title');
  const msgEl = dialog.querySelector('.sf-confirm-message');
  assert.equal(h.document.getElementById(labelledBy), titleEl, 'aria-labelledby resolves to Modal.Title');
  assert.equal(h.document.getElementById(describedBy)?.textContent, msgEl.textContent, 'aria-describedby resolves to the confirmation message only (excluding footer buttons)');
  assert.match(titleEl.textContent, /Revoke system admin/);
  assert.match(msgEl.textContent, /555000111/);
  const acceptBtn = dialog.querySelector('[data-confirm-accept]');
  const cancelBtn = dialog.querySelector('[data-confirm-cancel]');
  assert.ok(acceptBtn && cancelBtn);
  assert.equal(acceptBtn.style.getPropertyValue('--button-bg'), 'var(--bad)', 'destructive confirm uses red filled button');
  await fire(cancelBtn, 'click');
  assert.equal(h.document.querySelector('[data-confirm-dialog]'), null, 'Cancel closes modal');
  assert.deepEqual(deleted, [], 'Cancel sends no delete request');

  // 2. Open dialog and dismiss via header CloseButton.
  await fire(revokeButton(), 'click');
  const closeBtn = h.document.querySelector('[data-confirm-dialog] button[aria-label="Close confirmation"]');
  assert.ok(closeBtn, 'CloseButton renders in modal header');
  await fire(closeBtn, 'click');
  assert.equal(h.document.querySelector('[data-confirm-dialog]'), null, 'CloseButton closes modal');
  assert.deepEqual(deleted, [], 'CloseButton sends no delete request');

  // 3. Open dialog and accept.
  await fire(revokeButton(), 'click');
  await fire(h.document.querySelector('[data-confirm-dialog] [data-confirm-accept]'), 'click');
  assert.equal(h.document.querySelector('[data-confirm-dialog]'), null, 'Accept closes modal');
  assert.deepEqual(deleted, ['/api/system-admins/555000111'], 'Accept completes the confirmed mutation');
});

test('overhauled Sentinel pages render pageHeader, SentinelCard, and .sf-list without bare headings or dead modifiers', async () => {
  const h = harness(async (url) => {
    if (url === '/api/system-admins') return response({ admins: [{ grant_id: 'g1', user_id: '111' }] });
    if (url === '/api/system-log-channels') {
      return response({ destinations: [{ guild_id: '987654321098765432', guild_name: 'First', enrollment: { id: 'e1' }, channel_id: '222', approved: true }] });
    }
    if (url === '/api/server-enrollments') {
      return response({
        grant: { grant_id: 'ga1' },
        managed_servers: [{ id: '444', name: 'Alpha', status: 'set_up', role: 'owner', member_count: 10, can_request: false }],
        requests: [],
      });
    }
    if (url === '/api/server-enrollments/pending') {
      return response({
        admin_requests: [{ request_id: 'ar1', user_id: '333' }],
        requests: [{ request_id: 'er1', guild_id: '444', guild_name: 'Alpha', user_id: '333', needs_admin_approval: false }],
      });
    }
    if (url === '/api/server-admins') {
      return response({ admins: [{ grant_id: 'ga1', user_id: '333', server_limit: 2, guilds: [{ guild_id: '444', guild_name: 'Alpha', status: 'active', request_id: 'er1' }] }] });
    }
    if (url === '/api/owner-servers') {
      return response({ servers: [{ guild_id: '987654321098765432', name: 'First', active: true, member_count: 5, enrollment_id: 'e1' }] });
    }
    if (url.includes('/api/guilds/') && url.includes('/access-roles')) {
      return response({ roles: [{ role_id: '9001', level: 'dashboard' }], ttl_secs: 60, revision: 'r1' });
    }
    if (url.includes('/api/guilds/') && url.includes('/deletions')) return response({ enrollment_id: 'e1', requests: [] });
    if (url === '/api/owner/deletions') return response({ requests: [], hosted_guilds: [], unavailable_guilds: [] });
    if (url.includes('/api/guilds/') && url.includes('/actions')) return response([]);
    if (url.includes('/api/guilds/') && url.includes('/cases')) return response({ cases: [], names: {}, summaries: {}, total: 0 });
    if (url.includes('/api/guilds/') && url.includes('/bans')) return response({ bans: [], names: {}, moderators: [], total: 0 });
    if (url.includes('/api/guilds/') && url.includes('/events')) return response({ events: [], names: {} });
    if (url.includes('/api/guilds/') && url.includes('/members')) return response({ members: [] });
    if (url.includes('/api/guilds/') && url.includes('/member-sync')) return response({ status: 'not_started', coverage: 'not_started' });
    if (url.includes('/api/guilds/') && url.includes('/analytics')) return response({ series: [], heatmap: [], top_rules: [], mod_action_kinds: [], moderators: [] });
    return response({});
  });
  h.app.state.me = { user: { id: '1' }, is_bot_owner: true, is_system_admin: true, can_request_server_enrollment: true };
  h.app.state.guilds[0].can_handle_deletions = true;
  h.app.state.config = {
    enrollment_id: 'e1',
    settings: { prefix: '!', bot_name: '' },
    global_settings: { prefix: '!' },
    rules: [
      { rule_id: 'badword', name: 'Badwords', effective: { enabled: true, dry_run: false, actions: [{ at: 1, action: 'warn' }] } },
      { rule_id: 'known_spam', name: 'Known spam', effective: { enabled: true, dry_run: false, actions: [{ at: 1, action: 'ban' }] } },
      { rule_id: 'attachment_flood', name: 'Exact image spam', effective: { enabled: true, dry_run: false, params: { mode: 'exact_image', window_secs: 10, min_channels: 2, min_attachments: 2 }, actions: [{ at: 1, action: 'delete' }, { at: 1, action: 'ban' }] } },
    ],
    commands: [{ name: 'stats', builtin: true, system_admin_only: true, effective: { name: 'stats', aliases: [], description: 'Status' } }],
    log_channels: [{ event: 'automod', effective: '0', ignore: { users: [], channels: [] } }],
    badwords: [],
    known_spam: [],
    known_bad_images: [],
    templates: [{ event: 'automod', effective: 'hi', shipped: 'hi' }],
    event_types: ['automod'],
  };

  for (const tab of ['system-admins', 'system-log-channels', 'server-approvals', 'server-admins', 'server-enrollment']) {
    h.app.navigate(tab);
    await settle();
    const content = h.document.querySelector('#content');
    assert.ok(content.querySelector('.page-header h2'), `${tab} renders .page-header h2`);
    assert.ok(content.querySelector('.sf-card .sf-list .sf-list-row'), `${tab} renders Sentinel list inside SentinelCard`);
    assert.equal(content.querySelector('.list, .list-row, .list-col-grow'), null, `${tab} has no bare .list/.list-row/.list-col-grow`);
  }

  for (const tab of ['cases', 'bans', 'members', 'events', 'actions', 'servers', 'badwords', 'known-spam', 'known-bad-images', 'templates', 'commands', 'logchannels', 'settings', 'deletions', 'owner-deletions', 'analytics']) {
    h.app.navigate(tab);
    await settle();
    const content = h.document.querySelector('#content');
    assert.ok(content.querySelector('.page-header h2'), `${tab} renders .page-header h2`);
    assert.ok(content.querySelector('.sf-card'), `${tab} renders SentinelCard surfaces`);
    for (const h2 of content.querySelectorAll('h2')) {
      assert.ok(h2.closest('.page-header, .sf-empty-panel'), `${tab} has no bare h2 outside .page-header`);
    }
  }

  // Preview mode AccessRolesCard uses Sentinel .sf-list instead of a raw <ul>.
  h.app.state.me = { user: { id: '1' }, preview: { profile: 'administrator', guild_id: h.app.state.guildId } };
  h.app.navigate('settings');
  await settle();
  assert.ok(h.document.querySelector('#content .sf-card .sf-list .sf-list-row'), 'preview AccessRolesCard renders .sf-list');
});

test('in-app confirmation modal dismisses on Escape and keeps Sentinel contrast in Light and Dark themes in Firefox', { timeout: 60000 }, async t => {
  const session = await withBuiltFirefox(t, () => serveBuiltApp(() => false, undefined, {}, (url, json) => {
    if (!url.pathname.endsWith('/config')) return false;
    json({
      enrollment_id: 'e1',
      settings: { prefix: '!', bot_name: '' },
      global_settings: { prefix: '!' },
      rules: [],
      commands: [],
      log_channels: [],
      badwords: [],
      templates: [],
    });
    return true;
  }));
  if (!session) return;
  const { server, browser } = session;
  await browser.send('browsingContext.navigate', { context: browser.context, url: `http://127.0.0.1:${server.address().port}/`, wait: 'complete' });

  const evalRes = await browser.send('script.evaluate', {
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
      let nativeConfirmCalled = false;
      window.confirm = () => { nativeConfirmCalled = true; return false; };
      (await wait(() => document.querySelector('#hub-nav [data-hub="config"]'), 'config hub')).click();
      (await wait(() => document.querySelector('#tabs [data-tab="settings"]'), 'settings tab')).click();
      const input = await wait(() => document.querySelector('#content input[type="text"]'), 'settings input');
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(input, 'dirty-val');
      input.dispatchEvent(new Event('input', { bubbles: true }));
      await wait(() => document.querySelector('#workspace-status')?.textContent === 'Unsaved changes', 'dirty status');

      const checks = {};
      for (const theme of ['light', 'dark']) {
        const picker = document.querySelector('select[aria-label="Appearance"]');
        Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set.call(picker, theme);
        picker.dispatchEvent(new Event('change', { bubbles: true }));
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
          border: style.borderTopColor,
          message: msg.textContent,
        };
        focused.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
        await wait(() => !document.querySelector('[data-confirm-dialog]'), 'escape closes ' + theme);
      }
      return JSON.stringify({ nativeConfirmCalled, stillDirty: document.querySelector('#content input[type="text"]')?.value === 'dirty-val', checks });
    })()`,
    target: { context: browser.context },
    awaitPromise: true,
  });
  assert.ok(evalRes.result, `Firefox script failed: ${JSON.stringify(evalRes.exceptionDetails)}`);
  const outcome = JSON.parse(evalRes.result.value);
  assert.equal(outcome.nativeConfirmCalled, false, 'Firefox never calls native confirm()');
  assert.equal(outcome.stillDirty, true, 'Escape dismiss preserves unsaved draft');
  for (const theme of ['light', 'dark']) {
    assert.equal(outcome.checks[theme].role, 'dialog');
    assert.equal(outcome.checks[theme].modal, 'true');
    assert.equal(outcome.checks[theme].message, 'Discard unsaved changes?');
    assert.notEqual(outcome.checks[theme].bg, outcome.checks[theme].fg, `${theme} dialog text contrasts with surface`);
  }
  assert.notEqual(outcome.checks.light.bg, outcome.checks.dark.bg, 'Light and Dark dialogs use distinct theme surfaces');

  // Enlarged text (64px default font) on a 320x640 viewport: action labels wrap cleanly inside buttons and focused action is visible on open.
  const enlarged = await launchFirefox(64);
  try {
    await enlarged.send('browsingContext.setViewport', { context: enlarged.context, viewport: { width: 320, height: 640 } });
    await enlarged.send('browsingContext.navigate', { context: enlarged.context, url: `http://127.0.0.1:${server.address().port}/`, wait: 'complete' });
    const enlargedRes = await enlarged.send('script.evaluate', {
      target: { context: enlarged.context },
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
        const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
        (await wait(() => document.querySelector('#hub-nav [data-hub="config"]'), 'config hub')).click();
        (await wait(() => document.querySelector('#tabs [data-tab="settings"]'), 'settings tab')).click();
        const input = await wait(() => document.querySelector('#content input[type="text"]'), 'settings input');
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(input, 'dirty-enlarged');
        input.dispatchEvent(new Event('input', { bubbles: true }));
        await wait(() => document.querySelector('#workspace-status')?.textContent === 'Unsaved changes', 'dirty status');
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
          const textRect = range.getBoundingClientRect();
          const btnRect = button.getBoundingClientRect();
          return {
            text: button.textContent.trim(),
            btnRect: btnRect.toJSON(),
            textRect: textRect.toJSON(),
          };
        });
        return JSON.stringify({
          viewport: { width: innerWidth, height: innerHeight },
          modalRect: modalRect.toJSON(),
          focusedText: focused.textContent.trim(),
          focusedRect: focusedRect.toJSON(),
          buttons,
        });
      })()`,
    });
    assert.ok(enlargedRes.result, `Firefox 64px script failed: ${JSON.stringify(enlargedRes.exceptionDetails)}`);
    const m = JSON.parse(enlargedRes.result.value);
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
