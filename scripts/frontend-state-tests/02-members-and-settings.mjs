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
  assertAccessible,
  button,
  chooseOption,
  clickButton,
  configuredDashboard,
  iconAction,
  memberView,
  pickerLabelled,
  queuedAction,
  ruleSaveHarness,
  setCaseRoles,
} from './shared.mjs';

const GUILD = '987654321098765432';
const OTHER_GUILD = '987654321098765433';
const EMPTY_CONFIG = { settings: {}, rules: [], commands: [], log_channels: [], badwords: [] };

const errResponse = (status, body = {}, retryAfter = null) => ({
  ok: false,
  status,
  headers: { get: name => (name === 'retry-after' ? retryAfter : null) },
  text: async () => JSON.stringify(body),
});

const setChecked = (control, checked) => fire(control, 'change', { target: { checked } });
const countTimers = (h, delay) => [...h.timers.values()].filter(timer => timer.delay === delay).length;

async function typeValue(control, value) {
  assert.ok(control, `control for ${value}`);
  control.value = value;
  await fire(control, 'input');
}

// --- Members: import status and controls ---

const memberImport = panel => findNode(panel, n => n.getAttribute?.('aria-label') === 'Member import status');
const memberImportStatus = panel => findNode(memberImport(panel), n => n.getAttribute?.('role') === 'status');
const memberCoverage = panel => findNode(panel, n => n.id === 'member-coverage-notice');
const importDetails = panel => memberImport(panel).querySelector('details');

const phaseRows = panel => [...importDetails(panel).querySelectorAll('tbody tr')].map(row => [...row.cells].map(textOf));
const directoryBody = panel => [...panel.querySelectorAll('tbody')].at(-1);

const AS_OF = 1790000000000;
const member = (user_id, display_name, extra = {}) => ({ user_id, display_name, is_current: true, ...extra });
const departed = extra => member('10002', 'Test Member 1', { is_current: false, is_banned: false, ever_banned: true, ...extra });
const running = { status: 'running', phase: 'members', run_id: 'run', progress_revision: 10 };
const finished = { status: 'complete', phase: 'complete', run_id: 'done', progress_revision: 3, initial_completed_at: AS_OF };
const memberAction = { id: 'sync-action', guild_id: GUILD, actor_id: '123456789012345678', enrollment_id: 'member-enrollment', state: 'pending' };

// `sync`, `control`, `receipts` and `history` answer their routes with a value or a function result.
async function membersPage(sync, { members = [], control, receipts, history = [], enrollment = 'member-enrollment', session, confirm } = {}) {
  const calls = [];
  const reads = path => calls.filter(({ url }) => url.endsWith(path)).length;
  const answer = async (source, ...args) => {
    const data = await (typeof source === 'function' ? source(...args) : source);
    return data?.text ? data : response(data);
  };
  const h = harness(async (url, opts) => {
    calls.push({ url, opts });
    if (url.endsWith('/member-sync/actions')) return answer(control);
    if (url.endsWith('/member-sync')) return answer(sync, reads('/member-sync'));
    if (url.endsWith('/actions')) return answer(receipts);
    if (url.includes('/history')) return response({ entries: typeof history === 'function' ? history() : history, next_cursor: null });
    return response({ members, next_cursor: null });
  }, new Map(), session, confirm);
  const panel = memberView(h, enrollment);
  await settle();
  return { h, panel, calls, reads };
}

for (const completed of [false, true]) test(`Members reads status after success before releasing controls (${completed ? 'already completed' : 'pause applied'})`, async () => {
  const requests = [];
  const h = harness((url, opts) => new Promise(resolve => requests.push({ url, opts, resolve })));
  const panel = memberView(h);
  const syncReads = () => requests.filter(r => r.url.endsWith('/member-sync'));
  syncReads()[0].resolve(response(running));
  requests.find(r => r.url.includes('/members?')).resolve(response({ members: [] }));
  await settle();
  const click = clickButton(panel, 'Pause');
  requests.find(r => r.url.endsWith('/member-sync/actions')).resolve(response(queuedAction('pending')));
  await click;
  // This primary read began before the worker completed; its old status is legitimate.
  syncReads()[1].resolve(response(running));
  await settle();
  requests.find(r => r.url === `/api/guilds/${GUILD}/actions`).resolve(response([
    { ...queuedAction('succeeded'), outcome: completed ? 'member_sync_already_completed' : 'member_sync_updated' },
  ]));
  await settle();
  assert.equal(syncReads().length, 3, 'success must issue a fresh status request');
  assert.match(textOf(panel), /Waiting for the import status to reflect it/);
  assert.equal(button(panel, 'Pause').disabled, true);
  assert.equal(countTimers(h, 10000), 0, 'the causal status read is already in flight; no parallel poll');
  // A completed-import no-op succeeds without incrementing progress_revision.
  syncReads()[2].resolve(response(completed
    ? { ...running, status: 'complete', phase: 'complete' }
    : { ...running, status: 'paused', progress_revision: 11 }));
  await settle();
  assert.doesNotMatch(textOf(panel), /Waiting for the import status to reflect it/);
  assert.equal(textOf(memberImportStatus(panel)), completed ? 'Initial member import complete' : 'PausedInitial member import · Stage: Members');
  assert.equal(countTimers(h, 10000), 0);
  for (const request of requests) assert.equal(request.opts.headers['x-jmodguard-enrollment'], 'membership');
});

test('Members explains a coverage gap and offers Reconcile inside the notice only when it is needed', async () => {
  const prompts = [];
  const prompt = 'Request a full current-member and current-ban reconciliation from Discord? This can take a while.';
  let allowReconcile = false, sync;
  const show = overrides => {
    sync = { ...finished, reconciliation_needed: true, gap_at: AS_OF, gap_auto_clear: false, ...overrides };
  };
  show({ reconciliation_reason: 'guild gateway unavailable' });
  const { h, panel: first, calls } = await membersPage(() => sync, {
    control: memberAction,
    confirm: message => { prompts.push(message); return allowReconcile; },
  });
  const actions = () => calls.filter(({ url }) => url.endsWith('/member-sync/actions'))
    .map(({ url, opts }) => ({ url, method: opts.method, operation: JSON.parse(opts.body).operation }));
  const reopen = async overrides => { show(overrides); const panel = h.app.tabMembers(); await settle(); return panel; };
  const reconcileButtons = panel => [...panel.querySelectorAll('button')].filter(n => textOf(n) === 'Reconcile from Discord');

  const notice = memberCoverage(first);
  assert.equal(notice.className, 'alert alert-warning alert-wrap');
  assert.match(textOf(notice), /^Member list may be out of date/);
  assert.equal(memberImport(first).contains(notice), false, 'live coverage is its own banner, not part of the import summary');
  assert.equal(notice.contains(memberImport(first)), false);
  assert.ok(notice.compareDocumentPosition(memberImport(first)) & h.window.Node.DOCUMENT_POSITION_FOLLOWING, 'coverage leads the status area');
  assert.match(textOf(notice), /reconnected at .+ \(Discord reported the server as unavailable\), so it may have missed some joins, leaves, or bans/);
  assert.equal(reconcileButtons(first).length, 1, 'Reconcile moves into the notice instead of repeating in the controls row');
  assert.ok(button(notice, 'Reconcile from Discord'));
  await clickButton(first, 'Reconcile from Discord');
  assert.deepEqual(actions(), [], 'declining sends no reconcile request');
  assert.deepEqual(prompts, [prompt]);
  allowReconcile = true;
  await clickButton(first, 'Reconcile from Discord');
  assert.deepEqual(prompts, [prompt, prompt]);
  assert.deepEqual(actions(), [{ url: `/api/guilds/${GUILD}/member-sync/actions`, method: 'POST', operation: 'reconcile' }]);

  let panel = await reopen({ reconciliation_reason: 'bot restarted', gap_auto_clear: true });
  assert.equal(memberCoverage(panel).className, 'muted');
  assert.match(textOf(memberCoverage(panel)), /The bot restarted at .+ caught up automatically; no action is needed/);
  assert.equal(panel.querySelector('.alert-warning'), null);
  assert.equal(memberCoverage(panel).querySelector('button'), null);
  assert.equal(reconcileButtons(panel).length, 1, 'Reconcile stays available in the controls row');

  panel = await reopen({
    reconciliation_reason: 'bot restarted', gap_auto_clear: true, audit_recovery_status: 'needs_attention', audit_recovery_reason: 'pagination_stalled',
  });
  assert.equal(memberCoverage(panel).className, 'alert alert-warning alert-wrap', 'stalled recovery cannot clear the gap');
  assert.match(textOf(memberCoverage(panel)), /\(planned bot restart\)/);
  assert.equal(reconcileButtons(panel).length, 1);

  panel = await reopen({ reconciliation_reason: 'ban audit case persistence unavailable' });
  assert.match(textOf(memberCoverage(panel)),
    /The bot could not save a member or ban change at .+ \(ban audit case persistence unavailable\), so it may have missed/);
  assert.doesNotMatch(textOf(memberCoverage(panel)), /offline/);

  h.app.state.me = { ...h.app.state.me, preview: true };
  panel = await reopen({ reconciliation_reason: 'gateway continuity interrupted' });
  assert.match(textOf(memberCoverage(panel)), /Discord connection was interrupted/);
  assert.equal(reconcileButtons(panel).length, 0, 'a read-only preview cannot request Reconcile');
  h.app.renderTab();
  await settle();
  assert.equal(h.nodes.get('#preview-banner').className, 'preview-banner alert alert-warning');
});

test('Members keeps completed phases done while local case history finishes and shows phase counts', async () => {
  const { panel } = await membersPage({
    status: 'waiting', phase: 'complete', run_id: 'initial-1', progress_revision: 12, status_reason: 'finishing local case history',
    processed: 24, member_processed: 20, ban_processed: 3, verify_processed: 1, audit_processed: 2,
    local_history_complete: false, total_estimate: 20, total_is_estimated: false, percent: null, as_of: AS_OF,
  });
  assert.deepEqual(phaseRows(panel), [
    ['Members', 'Done', '20'],
    ['Current bans', 'Done', '3'],
    ['Departure checks', 'Done', '1'],
    ['Audit log entries', 'Done', '2'],
    ['Local case history', 'Waiting', 'Not counted'],
    ['Total', '24 records saved in this run · 20 members counted'],
  ]);
  assert.equal(textOf(memberImportStatus(panel)), 'WaitingInitial member import · Stage: Local case historyfinishing local case history');
  assert.doesNotMatch(textOf(panel), /100% complete/);
  const bar = panel.querySelector('progress');
  assert.equal(bar.getAttribute('value'), null);
  assert.equal(bar.getAttribute('aria-valuetext'), 'Local case history stage; records not counted');
});

test('Members dates use one time zone label across a DST change', async () => {
  const savedTz = process.env.TZ;
  process.env.TZ = 'America/Los_Angeles';
  try {
    const summer = Date.UTC(2026, 6, 1, 16, 29); // PDT
    const winter = Date.UTC(2026, 11, 1, 17, 29); // PST
    const { panel } = await membersPage({
      ...finished, initial_completed_at: summer, started_at: summer - 2940000, last_success_at: summer, member_processed: 2, ban_processed: 0,
      reconciliation_needed: true, reconciliation_reason: 'gateway continuity interrupted', gap_at: winter, as_of: winter,
    }, { members: [member('10002', 'Summer Join', { joined_at_ms: summer }), member('10003', 'Winter Join', { joined_at_ms: winter })] });
    const zone = text => text.match(/\d{1,2}:\d{2}(?:\s*[AP]M)?\s+(\S.*)$/)?.[1];
    const joined = [...directoryBody(panel).rows].map(row => row.cells[2].querySelector('time').title);
    assert.ok(zone(joined[0]), `zone label in ${joined[0]}`);
    assert.equal(zone(joined[1]), zone(joined[0]), 'summer and winter joins share one zone label');
    const checked = findNode(memberImport(panel), n => n.localName === 'dt' && textOf(n) === 'Status checked');
    assert.ok(checked, 'status read time sits in Details');
    const labels = [...joined, textOf(checked.nextElementSibling), textOf(memberCoverage(panel)).match(/at (.+?) \(/)[1]].map(zone);
    assert.equal(new Set(labels).size, 1, `one zone label: ${labels.join(', ')}`);
    assert.doesNotMatch(textOf(panel), /\bP[DS]T\b/);
    assert.match(textOf(memberImportStatus(panel)), /\(49 min\)$/);
  } finally {
    if (savedTz === undefined) delete process.env.TZ; else process.env.TZ = savedTz;
  }
});

// --- Members: directory, filters and history ---

const openHistory = async panel => { await fire(iconAction(panel, 'View history'), 'click'); await settle(); };

test('Members uses saved identity, keeps large IDs exact and labels partial import', async () => {
  const { panel, calls } = await membersPage(
    { ...running, run_id: 'one', progress_revision: 2, processed: 42, total_estimate: 100, percent: 42, as_of: AS_OF },
    { members: [member('9007199254740993', 'Test Member 1', { username: 'test-member-1', is_banned: false, ever_banned: false, joined_at_ms: null })] },
  );
  for (const text of [/Test Member 1/, /9007199254740993/, /Unknown/]) assert.match(textOf(panel), text);
  assert.match(textOf(memberCoverage(panel)), /^Member list: partial\b/);
  // The explanation is reachable from the keyboard, not only by hovering the label.
  const trigger = memberCoverage(panel).querySelector('button[aria-label="About partial results"]');
  assert.ok(trigger, 'expected an info button beside the partial badge');
  assert.notEqual(trigger.tabIndex, -1, 'keyboard focusable');
  assert.equal(trigger.getAttribute('aria-describedby'), null);
  const tip = await openTooltip(trigger);
  assert.equal(tip.textContent, 'Results stay partial until the import finishes. Older join or ban dates may be missing.');
  // Opening the explanation must not re-announce the status line.
  assert.equal(trigger.closest('[aria-live]')?.getAttribute('aria-live'), 'off');
  assert.equal(calls.length, 2);
  for (const { opts } of calls) assert.deepEqual([opts.method, opts.headers['x-jmodguard-enrollment']], ['POST', 'member-enrollment']);
});

test('Members renders a dated unresolved Discord audit entry, then its exact case link', async () => {
  const audit = { kind: 'ban', occurred_at_ms: AS_OF, moderator_id: '42', reason: '<img src=x onerror=alert(1)>', outcome: 'succeeded' };
  let entry = { ...audit, source_kind: 'discord_audit_unresolved', case_id: null, observation_id: '123456789012345678' };
  const { panel } = await membersPage(finished, { members: [departed()], history: () => [entry] });
  await openHistory(panel);
  for (const text of [
    /Ban audit entry · (?!Unknown)/,
    /Confirmed Discord audit action; local case association unresolved/,
    /Audit entry 123456789012345678/,
    /moderator 42/,
    /<img src=x onerror=alert\(1\)>/,
  ]) assert.match(textOf(panel), text);
  assert.equal(findNode(panel, n => n.localName === 'button' && /^(Open case|Case )/.test(n.getAttribute('aria-label') || textOf(n))), null);
  assert.equal(panel.querySelector('img'), null, 'audit reason is text, not markup');

  entry = { ...audit, source_kind: 'application_audit_linked', case_id: 'case-linked', observation_id: null };
  await openHistory(panel);
  assert.doesNotMatch(textOf(panel), /local case association unresolved|Audit entry 123456789012345678/);
  assert.match(textOf(panel), /Bot action linked to Discord audit/);
  assert.match(textOf(panel), /Case case-linked/);
});

test('Members drops responses from a previous server and page enrollment', async () => {
  const pending = [];
  const h = harness(url => new Promise(resolve => pending.push({ url, resolve })));
  const panel = memberView(h, 'old-enrollment');
  h.app.state.config = { enrollment_id: 'replacement-enrollment' };
  const loading = textOf(panel);
  pending.find(({ url }) => url.endsWith('/member-sync')).resolve(response({ status: 'complete', phase: 'complete', progress_revision: 100, processed: 1 }));
  pending.find(({ url }) => url.includes('/members?')).resolve(response({ members: [member('10002', 'Wrong server')] }));
  await settle();
  assert.doesNotMatch(textOf(panel), /Wrong server|Initial member import/);
  assert.equal(textOf(panel), loading, 'neither late response changes the page');
});

// --- Configuration reads and acknowledged patches ---

const isLoading = app => app.state.configRead.activity === 'loading';

for (const switched of [true, false]) test(`an older ${switched ? 'server' : 'same-server refresh'} response never overwrites the newer configuration`, async () => {
  const pending = [];
  const { app } = harness(() => new Promise(resolve => pending.push(resolve)));
  app.state.config = { settings: { prefix: 'old' } };
  const older = app.loadConfig();
  if (switched) app.state.guildId = OTHER_GUILD;
  const newer = app.loadConfig();
  pending[1](response({ settings: { prefix: '?' } }));
  await newer;
  pending[0](response({ settings: { prefix: '!' } }));
  await older;
  assert.equal(app.state.config.settings.prefix, '?');
  assert.equal(isLoading(app), false);
});

test('failed refresh clears stale settings and exposes a retryable error', async () => {
  const { app } = harness(async () => { throw new Error('offline'); });
  app.state.config = { settings: { prefix: 'stale' } };
  assert.equal(await app.loadConfig(), undefined);
  assert.equal(app.state.config, null);
  assert.equal(app.state.configRead.error, 'offline');
  assert.equal(isLoading(app), false);
});

// --- Settings, roles and recovered saves ---

const contentButton = (h, label) => h.elements.find(n => n.localName === 'button' && n.textContent === label);
const clickContent = (h, label) => fire(contentButton(h, label), 'click');
const inputWithValue = (h, value) => h.elements.find(n => n.localName === 'input' && n.value === value);

const ROLE_READ = '/access-roles?include_case_delete_roles=true';

// Opens Settings and answers each role request as `${method} ${path after the guild}`.
async function rolesPage(respond) {
  const calls = [];
  const h = harness(async (url, options) => {
    const path = url.replace(`/api/guilds/${GUILD}`, '');
    const call = { path, method: options.method, body: options.body ? JSON.parse(options.body) : null, headers: options.headers };
    calls.push(call);
    return respond(`${call.method} ${path}`, call);
  });
  h.app.state.config = { enrollment_id: 'page-membership', settings: { prefix: '!', bot_name: 'Guard' }, settings_override: {}, global_settings: { prefix: '/' } };
  h.app.state.tab = 'settings';
  h.app.renderTab();
  await settle();
  return { h, calls, sent: route => calls.filter(c => `${c.method} ${c.path}` === route) };
}

test('legacy role reads keep each card paired with its own revision', async () => {
  let nextRevision = 3, releaseCaseRoles;
  const { h, sent } = await rolesPage((route, { body }) => {
    if (route === `POST ${ROLE_READ}`) return response({ roles: [], revision: 'revision-1' });
    if (route === 'POST /case-delete-roles') {
      return new Promise(resolve => { releaseCaseRoles = () => resolve(response({ roles: ['1'], revision: 'revision-2' })); });
    }
    if (body.revision !== `revision-${nextRevision - 1}`) return errResponse(409, { error: 'tenant settings changed' });
    assert.equal(route, 'PUT /case-delete-roles', 'stale access roles must not be accepted');
    return response({ revision: `revision-${nextRevision++}` });
  });
  assert.ok(releaseCaseRoles, 'older APIs use the separate case-role read');
  assert.equal(contentButton(h, 'Save access roles'), undefined);
  releaseCaseRoles();
  await settle();
  assert.ok(contentButton(h, 'Save access roles'));

  assert.equal(Object.keys(h.app.currentDrafts()).length, 0, 'server-loaded roles must become the saved baseline');
  await setCaseRoles(h, '1, 2');
  await clickContent(h, 'Save case-removal roles');
  assert.equal(h.app.isDirty(), false, 'an acknowledged role save must not remain unsaved');
  await typeValue(inputWithValue(h, '!'), '?');
  await setCaseRoles(h, '2');
  await clickContent(h, 'Save case-removal roles');
  assert.equal(h.app.isDirty(), true, 'an unrelated settings draft must remain dirty');
  assert.deepEqual(sent('PUT /case-delete-roles').map(c => c.body.revision), ['revision-2', 'revision-3']);

  await clickContent(h, 'Add role');
  await typeValue(h.elements.find(n => n.localName === 'input' && n.closest('.access-role-row')), '555');
  await clickContent(h, 'Save access roles');
  assert.equal(sent('PUT /access-roles')[0].body.revision, 'revision-1');
  assert.match(h.toast().textContent, /tenant settings changed/);
});

test('case-delete-role save rejects invalid IDs instead of clearing roles', async () => {
  const { h, sent } = await rolesPage(() => response({ roles: [], case_delete_roles: ['1'], revision: 'revision-1' }));
  await setCaseRoles(h, 'moderators');
  await clickContent(h, 'Save case-removal roles');
  assert.equal(sent('PUT /case-delete-roles').length, 0);
  assert.match(h.toast().textContent, /Fix the ID fields marked in red/);
});

const logRow = (event = 'member_join', channel = '111', extra = {}) => ({ event, effective: channel, guild_override: channel, global: null, ...extra });
const logConfig = (...rows) => ({
  enrollment_id: 'membership', settings: { prefix: '!', bot_name: '' }, rules: [], commands: [], badwords: [],
  log_channels: rows.length ? rows : [logRow()],
});
const logCard = (h, index = 0) => h.document.querySelectorAll('.log-channel-card')[index];
const logBox = (h, label, index) => pickerLabelled(logCard(h, index), label);
const lookups = puts => puts.map(({ headers }) => headers['x-jmodguard-save-lookup']);
const saveIds = puts => puts.map(({ headers }) => headers['x-jmodguard-save']);

// --- Log channels ---

const queuedLogChannel = (id = 'log-job', channelId = '222') => ({
  ...queuedAction(), id, action: { kind: 'set_log_channel', event: 'member_join', channel_id: channelId },
});
const isReceiptRead = url => url.endsWith('/actions');

function logPage(respond, { config = logConfig(), queued = [], confirm, asyncRoot } = {}) {
  const h = harness(async (url, options) => respond(url, options), new Map(), new Map(), confirm, null, asyncRoot);
  h.app.state.config = config;
  for (const job of queued) assert.equal(h.app.applyQueuedLogChannel(job), true);
  return { h, row: () => h.app.state.config.log_channels[0] };
}

test('queued log-channel saves clear dirty state and survive in-app navigation', async () => {
  let confirmations = 0, sent;
  const { h, row } = logPage((url, options) => {
    if (isReceiptRead(url)) return response([{ id: 'log-job', state: 'succeeded' }]);
    if (options.method === 'PUT') sent = JSON.parse(options.body);
    return response(options.method === 'PUT' && url.endsWith('/logchannels/member_join') ? queuedLogChannel() : []);
  }, { config: { ...configuredDashboard(), enrollment_id: 'membership', log_channels: [logRow()] }, confirm: () => { confirmations += 1; return false; } });
  h.app.navigate('logchannels');
  await settle();
  await typeValue(logBox(h, 'Destination channel'), '<#222>');
  assert.equal(h.app.isDirty(), true);
  await clickContent(h, 'Set');
  assert.deepEqual([sent.channel_id, 'scope' in sent], ['222', false]);
  assert.deepEqual([row().effective, row().pending_action.id, h.app.isDirty()], ['222', 'log-job', false]);
  h.app.navigate('analytics');
  assert.equal(confirmations, 0);
  const guides = () => h.document.querySelectorAll('.setup-guidance');
  assert.equal(guides().length, 1);
  assert.equal(guides()[0].querySelectorAll('button').length, 1, 'the setup bar links only to the pending change');
  assert.match(guides()[0].textContent, /pending log channel change/i);
  await fire(guides()[0].querySelector('button'), 'click');
  assert.equal(h.app.state.tab, 'logchannels');
  assert.match(textOf(h.nodes.get('#content')), /queued/);
  assert.equal(row().effective, '222');
  const poll = [...h.timers.values()].find(timer => timer.delay === h.app.actionReconcileDelays[0]);
  h.advanceTime(poll.delay);
  await poll.fn();
  await settle();
  assert.equal(guides().length, 0);
});

for (const [label, requested, authoritative] of [
  ['clears restore the authoritative mapping', null, '111'],
  ['sets preserve authoritative null mappings', '222', null],
]) test(`failed queued ${label}`, async () => {
  const pending = queuedLogChannel('failed-job', requested);
  const { h, row } = logPage((url, options) => {
    assert.equal(options.method, 'POST', 'receipt reads must not use a cacheable GET');
    if (isReceiptRead(url)) return response([{ ...pending, state: 'failed', outcome: 'invalid_channel' }]);
    assert.match(url, /\/logchannels\/member_join$/);
    return response({ effective: authoritative, guild_override: authoritative, global: null });
  }, { queued: [pending] });
  assert.equal(row().effective, requested);
  await h.app.reconcileQueuedLogChannel(pending);
  assert.deepEqual([row().effective, row().guild_override, row().pending_action], [authoritative, authoritative, null]);
  assert.match(h.toast().textContent, /failed: invalid_channel/);
});

// --- Drafts across failed reads and membership changes ---

test('copy confirms the selected source and section before sending both page scopes', async () => {
  const calls = [], prompts = [];
  let allowCopy = false;
  const cfg = { enrollment_id: 'destination', settings: { prefix: '!', bot_name: '' }, settings_override: {}, global_settings: { prefix: '!' } };
  const h = harness(async (url, opts) => {
    calls.push({ url, opts });
    if (url.endsWith('/copy') && opts.method === 'POST') return response({ copied: ['settings'] });
    return response(url.includes(OTHER_GUILD) ? { enrollment_id: 'selected-source' } : cfg);
  }, new Map(), new Map(), message => { prompts.push(message); return allowCopy; });
  h.app.state.config = cfg;
  h.app.state.tab = 'settings';
  h.app.renderTab();
  const selectWith = match => h.elements.find(n => n.localName === 'select' && [...n.options].some(match));
  const source = () => selectWith(option => option.textContent === 'Select a source server');
  const section = () => selectWith(option => option.value === 'all');
  const copies = () => calls.filter(({ url }) => url.endsWith('/copy'));
  const sourceReads = () => calls.filter(({ url }) => url.includes(OTHER_GUILD)).length;
  source().value = OTHER_GUILD;
  await clickContent(h, 'Copy');
  assert.equal(copies().length, 0, 'copy waits for an explicitly loaded source');
  await chooseOption(source(), 'Second');
  assert.equal(sourceReads(), 1);
  section().value = 'settings';
  await fire(section(), 'change');
  await typeValue(inputWithValue(h, '!'), '?');
  await clickContent(h, 'Save');
  assert.equal(source().value, OTHER_GUILD);
  assert.equal(section().value, 'settings', 'unrelated save must not broaden the selected copy scope');
  await clickContent(h, 'Copy');
  assert.equal(copies().length, 0, 'declining the confirmation must send no copy request');
  assert.deepEqual(prompts, ['Copy settings from Second?']);

  allowCopy = true;
  await clickContent(h, 'Copy');
  const [{ opts: sent }] = copies();
  const { from_enrollment_id, sections } = JSON.parse(sent.body);
  assert.deepEqual([sent.method, from_enrollment_id, sections], ['POST', 'selected-source', ['settings']]);
  assert.equal(sent.headers['x-jmodguard-enrollment'], 'destination');
  assert.equal(sourceReads(), 1, 'copy must not refresh the selected source token');
});

// --- Editors and modal dialogs ---

const editorRule = (rule_id, name, effective = {}) => ({
  name, rule_id, effective: { enabled: true, dry_run: false, params: {}, actions: [{ at: 1, action: 'warn' }], ...effective },
});

// --- Rule and command saves ---

const methods = h => h.calls.map(c => c.method);
const disableAndSave = async h => { await setChecked(h.enabled, false); await fire(h.save, 'click'); };

test('a refused rule PUT retains the checkbox draft and never deletes an override', async () => {
  const h = await ruleSaveHarness();
  h.failures.put = true;
  await disableAndSave(h);
  assert.deepEqual(methods(h), ['PUT']);
  assert.equal(h.modal.isConnected, true);
  assert.match(h.toast().textContent, /write refused/);
  assertAccessible(h.toast());
  assert.equal(h.app.state.config.rules[0].effective.enabled, true);
  assert.equal(h.app.isBusy(), false);
  h.failures.put = false;
  await fire(h.save, 'click');
  assert.equal(h.calls.filter(c => c.method === 'PUT')[1].body.data.enabled, false);
  assert.equal(h.app.state.config.rules[0].effective.enabled, false);
});

// --- Request identity and page membership ---

const WORDS_PATH = `/api/guilds/${GUILD}/badwords`;
const UNBAN_PATH = `/api/guilds/${GUILD}/unban`;
const submitSave = (h, body = { pattern: 'once' }) => h.app.api(WORDS_PATH, 'POST', body);
const submitAction = (h, body = { user_id: '99' }) => h.app.submitBotAction(UNBAN_PATH, 'POST', body);
const lostResponse = () => { throw new Error('lost response'); };

// `reply` receives the 1-based request number; `enrollment` is the membership this page loaded, or null for none.
function identityPage(reply, { session, enrollment = 'membership', confirm } = {}) {
  const calls = [];
  const h = harness(async (url, opts) => { calls.push({ url, ...opts }); return reply(calls.length); }, new Map(), session, confirm);
  h.app.state.config = enrollment && { enrollment_id: enrollment };
  return { ...h, calls };
}

test('lost save acknowledgement retains identity across reload and only looks up the original save', async () => {
  const first = identityPage(lostResponse);
  await assert.rejects(submitSave(first, { pattern: 'once', scope: 'guild' }), /lost response/);
  assert.equal(first.session.size, 1);
  const next = identityPage(() => response({ ok: true, id: 7 }), { session: first.session });
  const saved = await submitSave(next, { scope: 'guild', pattern: 'once' });
  assert.equal(saved.id, 7);
  const calls = [...first.calls, ...next.calls];
  assert.match(calls[0].headers['x-jmodguard-save'], /^[0-9a-f]{64}$/);
  assert.deepEqual(saveIds(calls), Array(2).fill(calls[0].headers['x-jmodguard-save']));
  assert.deepEqual(lookups(calls), ['0', '1']);
  assert.equal(next.session.size, 0);
});

test('lost action acknowledgment reuses request and membership across reload', async () => {
  const first = identityPage(lostResponse);
  await assert.rejects(submitAction(first, { user_id: '99', reason: 'test' }), /lost response/);
  assert.equal(first.session.size, 1);
  const next = identityPage(() => response(queuedAction()), { session: first.session });
  await submitAction(next, { reason: 'test', user_id: '99' });
  const [original, retry] = [...first.calls, ...next.calls].map(({ body }) => JSON.parse(body).request_id);
  assert.match(original, /^\d+_/);
  assert.equal(retry, original);
  assert.equal(next.calls.length, 1);
  assert.equal(next.calls[0].headers['x-jmodguard-enrollment'], 'membership');
  assert.equal(next.session.size, 0);
  assert.match(next.toast().textContent, /queued/);
  assert.doesNotMatch(next.toast().textContent, /completed|Unbanned/);
});

for (const [kind, submit] of [['save', submitSave], ['action', submitAction]]) {
  test(`an unresolved ${kind} cannot move to a replacement membership; clearing never submits`, async () => {
    const first = identityPage(lostResponse, { enrollment: 'old' });
    await assert.rejects(submit(first), /lost response/);
    const { session } = first;
    for (const accept of [false, true]) {
      const next = identityPage(() => response(queuedAction()), { session, enrollment: 'replacement', confirm: () => accept });
      await assert.rejects(submit(next), /not submitted/);
      assert.equal(next.calls.length, 0);
      assert.equal(session.size, accept ? 0 : 1);
    }
  });

  test(`unavailable session storage prevents dispatching the ${kind}`, async () => {
    const h = identityPage(() => response(queuedAction()), { session: { get() { throw new Error('disabled'); } } });
    await assert.rejects(submit(h), /session storage/);
    assert.equal(h.calls.length, 0);
  });
}

const word = (id, pattern) => ({ id, guild_id: GUILD, pattern, note: null });

// Adds one word on the Badwords page; `reply` answers the save and `current` is the server's saved list.
async function badwordsPage(reply, { session, loaded = [], current }) {
  const saves = [];
  let reads = 0;
  const config = badwords => ({ ...EMPTY_CONFIG, enrollment_id: 'membership', badwords });
  const h = harness(async (url, opts) => {
    if (url.endsWith('/config')) { reads++; return response(config(current)); }
    saves.push(opts);
    return reply(saves.length);
  }, new Map(), session);
  h.app.state.config = config(loaded);
  h.app.state.tab = 'badwords';
  h.app.renderTab();
  await typeValue(h.document.querySelector('textarea'), current[0].pattern);
  const add = () => fire([...h.document.querySelectorAll('button')].find(n => n.textContent === 'Add'), 'click');
  await add();
  await settle();
  return { h, saves, add, configReads: () => reads, ids: () => Array.from(h.app.state.config.badwords, row => row.id) };
}

test('pending save preserves the draft and retry queries the result', async () => {
  const { h, saves, add, ids } = await badwordsPage(number => number === 1
    ? { ...errResponse(202, { code: 'save_pending', error: 'Save accepted and still pending. Retry to check its result.' }), ok: true }
    : response({ ok: true, id: 8 }), { current: [word(8, 'pending')] });
  assert.equal(h.document.querySelector('textarea').value, 'pending');
  assert.equal(h.app.isDirty(), true);
  assert.match(h.toast().textContent, /accepted and still pending/);
  assert.doesNotMatch(h.toast().textContent, /added|failed/i);
  assert.equal(h.session.size, 1);
  await add();
  assert.deepEqual(ids(), [8]);
  assert.deepEqual(lookups(saves), ['0', '1']);
});

const enrollmentOf = call => call.headers['x-jmodguard-enrollment'];

test('configuration mutations retain the loaded membership without refreshing or retrying', async () => {
  const { app, calls } = identityPage(() => errResponse(409, { error: 'Membership changed' }), { enrollment: 'old-membership' });
  const routes = [
    'PUT settings', 'PUT rules/flood', 'DELETE rules/flood', 'POST badwords', 'DELETE badwords/1',
    'POST commands', 'PUT commands/test', 'DELETE commands/test', 'PUT templates/edit', 'DELETE templates/edit',
    'POST copy', 'PUT case-delete-roles', 'DELETE cases/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'PUT logfilters/message_edit',
  ];
  for (const [index, route] of routes.entries()) {
    const [method, suffix] = route.split(' ');
    const body = suffix === 'case-delete-roles' ? { roles: [], revision: '1'.repeat(32) } : {};
    await assert.rejects(app.api(`/api/guilds/${GUILD}/${suffix}`, method, body), /Membership changed/);
    assert.equal(calls.length, index + 1, route);
    assert.equal(enrollmentOf(calls.at(-1)), 'old-membership', route);
  }
  for (const guild of ['0', OTHER_GUILD]) {
    await assert.rejects(app.api(`/api/guilds/${guild}/settings`, 'PUT', {}));
    assert.equal(enrollmentOf(calls.at(-1)), undefined);
  }
});

// --- Typed rule detection fields ---

const MAX_MESSAGES = 'Maximum messages in window', INVITE_CODES = 'Allowed invite codes (comma-separated)';

// Mounts the production editor and records its actual configuration PUTs; `refuse` fails the first one.
async function ruleEditor(rule_id, params, { effective = {}, record = {}, owner = false, preview = null, refuse = false } = {}) {
  const calls = [];
  const h = harness(async (url, options) => {
    if (options.method === 'PUT') {
      calls.push({ url, ...JSON.parse(options.body) });
      if (refuse && calls.length === 1) return errResponse(400, { error: 'save failed' });
    }
    return response(EMPTY_CONFIG);
  });
  Object.assign(h.app.state.me, { is_bot_owner: owner, preview });
  const modal = await h.app.editRule({ ...editorRule(rule_id, rule_id, { dry_run: true, params, ...effective }), ...record });
  const field = label => pickerLabelled(modal, label);
  return { h, modal, calls, field, type: (label, value) => typeValue(field(label), value), save: () => clickButton(modal, 'Save') };
}

test('Invite links saves typed codes and drops the old server allowlist', async () => {
  const params = { allowlist_codes: ['Old-Code'], allowlist_guilds: ['9007199254740993'] };
  const { calls, type, save } = await ruleEditor('invite', params);
  await type(INVITE_CODES, ' New-Code, second-code, , ');
  await save();
  assert.equal(calls.length, 1);
  assert.deepEqual([calls[0].url, calls[0].scope], [`/api/guilds/${GUILD}/rules/invite`, 'guild']);
  assert.deepEqual(calls[0].data.params, { allowlist_codes: ['New-Code', 'second-code'] });
});

test('velocity editor keeps an unchanged legacy limit but refuses a new one above 1023', async () => {
  // The first save fails, so the server still stores the legacy limit.
  const { h, calls, type, save } = await ruleEditor('velocity', { window_secs: 10, max_messages: 5000 }, { refuse: true });
  await type(MAX_MESSAGES, '5001');
  await save();
  assert.equal(calls.length, 0, 'a new oversized count must not reach the API');
  assert.match(textOf(h.document.body), /Maximum messages in window must be 0–1023/);

  // A failed save of a valid limit leaves the stored legacy limit in place.
  await type(MAX_MESSAGES, '1000');
  await save();
  assert.equal(calls.length, 1);
  assert.deepEqual([calls[0].data.params.max_messages, calls[0].replace_velocity_limit], [1000, true]);

  await type(MAX_MESSAGES, '5000');
  await type('Window (seconds)', '15');
  await save();
  assert.equal(calls.length, 2);
  assert.deepEqual(calls[1].data.params, { window_secs: 15, max_messages: 5000 });
  assert.equal(calls[1].replace_velocity_limit, undefined);
});

for (const legacy of [2 ** 53, 5000.5, '1', 1]) test(`velocity editor keeps an untouched legacy limit ${JSON.stringify(legacy)}`, async () => {
  const { calls, type, save } = await ruleEditor('velocity', { window_secs: 10, max_messages: legacy });
  await type('Window (seconds)', '15');
  await save();
  assert.equal(calls.length, 1);
  assert.deepEqual(calls[0].data.params, { window_secs: 15, max_messages: legacy });
  assert.equal(calls[0].replace_velocity_limit, undefined);
});

test('velocity promotion marks a replacement of the original browser number', async () => {
  const params = { window_secs: 10, max_messages: 1 };
  const { calls, field, type, save } = await ruleEditor('velocity', params, {
    owner: true, record: { guild_override: editorRule('velocity', 'velocity', { params }).effective },
  });
  const admin = field('Applies to').closest('section');
  assert.equal(admin.getAttribute('aria-label'), 'Administrator');
  assert.match(admin.textContent, /removes this server's own setting/);
  field('Applies to').value = 'global';
  await type(MAX_MESSAGES, '1');
  await save();
  const [{ scope, clear_guild_override: cleared, replace_velocity_limit: replaced, data }] = calls;
  assert.deepEqual([scope, cleared, replaced, data.params.max_messages], ['global', true, true, 1]);
});

test('only the bot owner gets the Applies to picker; a manager saves for this server', async () => {
  const preview = await ruleEditor('mention_spam', {}, { owner: true, preview: { profile: 'manage' } });
  const { modal, calls, save } = await ruleEditor('mention_spam', {});
  for (const editor of [preview.modal, modal]) assert.doesNotMatch(textOf(editor), /Administrator|Applies to/);
  await save();
  assert.deepEqual(calls.map(({ scope }) => scope), ['guild']);
});
