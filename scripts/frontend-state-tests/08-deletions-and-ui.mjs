import { deletionResultText } from '../../frontend/deletions-model.js';
import {
  NodeAbortSignal,
  dispatch,
  fire,
  harness,
  launchFirefox,
  response,
  serveBuiltApp,
  settle,
  test,
  withBuiltFirefox,
} from '../frontend-state-harness.mjs';
import assert from '../frontend-test-assert.mjs';
import {
  button,
  clickButton,
  nav,
  ownerHarness,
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

const inspector = h => h.document.querySelector('.sf-wb-inspector');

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

test('every reset to global asks first and follows the open server membership', async () => {
  const resets = [];
  const prompts = [];
  let answer;
  const h = harness(async (url, options) => {
    if (url.includes('/analytics')) return response({ series: [], heatmap: [] });
    if (['DELETE', 'PUT'].includes(options.method)) {
      resets.push([options.method, url, JSON.parse(options.body)]);
      return response(url.includes('/rules/') ? { config_patch: { kind: 'rule', id: 'mention_spam', scope: 'guild', value: null } } : {});
    }
    return response(url.endsWith('/config') ? h.app.state.config : {});
  }, new Map(), new Map(), message => { prompts.push(message); return answer(); });
  h.app.state.config = workspaceConfig({
    enrollment_id: 'mem-cc-1',
    rules: [ruleRecord('mention_spam', 'Mention spam', ruleValue({ params: { max_mentions: 5 }, actions: [ruleStep('delete')] }),
      { global: { enabled: true, dry_run: false }, guild_override: { enabled: false } })],
    commands: [{ name: 'warn', effective: { enabled: true } }],
    log_channels: [{ event: 'automod', effective: '123456789012345678' }],
    templates: [{ event: 'member_join', effective: 'Hi', guild_override: 'Hi' }],
    settings_override: { prefix: '!' },
  });
  await nav(h, 'rules');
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
