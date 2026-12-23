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
  CASE_ID,
  assertAccessible,
  bansView,
  button,
  caseDialog,
  caseRoles,
  casesView,
  chooseOption,
  clickButton,
  commandEditorHarness,
  configuredDashboard,
  iconAction,
  memberLabelled,
  memberView,
  pickerChips,
  pickerLabelled,
  queuedAction,
  ruleSaveHarness,
  runMemberPoll,
  setCaseRoles,
  settleMemberSearch,
  settingsHarness,
  visibility,
} from './shared.mjs';
import fs from 'node:fs';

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
const searchParams = url => new URL(url, 'https://fixture.test').searchParams;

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
const outsideDetails = panel => textOf(memberImport(panel)).replace(textOf(importDetails(panel)), '');
const phaseRows = panel => [...importDetails(panel).querySelectorAll('tbody tr')].map(row => [...row.cells].map(textOf));
const directoryBody = panel => [...panel.querySelectorAll('tbody')].at(-1);
const importControls = panel => ['Pause', 'Resume', 'Retry', 'Reconcile from Discord']
  .map(label => button(panel, label)).filter(Boolean).map(control => [textOf(control), control.disabled]);

const AS_OF = 1790000000000;
const member = (user_id, display_name, extra = {}) => ({ user_id, display_name, is_current: true, ...extra });
const departed = extra => member('10002', 'Test Member 1', { is_current: false, is_banned: false, ever_banned: true, ...extra });
const running = { status: 'running', phase: 'members', run_id: 'run', progress_revision: 10 };
const finished = { status: 'complete', phase: 'complete', run_id: 'done', progress_revision: 3, initial_completed_at: AS_OF };
const memberAction = { id: 'sync-action', guild_id: GUILD, actor_id: '123456789012345678', enrollment_id: 'member-enrollment', state: 'pending' };

const outage = () => { throw new Error('temporary outage'); };
// Serves each status read in turn; a function entry can throw or hold its response open.
const inOrder = (...statuses) => read => {
  assert.ok(read <= statuses.length, `unexpected status read ${read}`);
  const status = statuses[read - 1];
  return typeof status === 'function' ? status() : status;
};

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

for (const [code, message, refreshed] of [
  ['member_sync_missing_job', 'Import job is unavailable.', { run_id: null, status: 'needs_attention' }],
  ['member_sync_invalid_operation', 'This control is no longer available.', { run_id: 'run', status: 'paused' }],
]) test(`Members shows ${code} inline and refreshes rejected controls`, async () => {
  const statuses = inOrder({ run_id: 'run', status: 'running', phase: 'members' }, refreshed);
  const { h, panel, reads } = await membersPage(statuses, { control: errResponse(409, { code, error: message }) });
  await clickButton(panel, 'Pause');
  await settle();
  assert.ok(textOf(panel).includes(message), `expected panel text to include: ${message}`);
  assert.equal(button(panel, 'Pause'), null, 'the refreshed state no longer offers Pause');
  assert.deepEqual([reads('/member-sync'), reads('/member-sync/actions')], [2, 1]);
  assert.equal(h.session.size, 1, 'denial must preserve the submitted request identity');
});

const importing = { status: 'paused', phase: 'members', run_id: 'initial-1', progress_revision: 5, initial_completed_at: null };
for (const { label, control, statuses, outcome, receipt = 'pending', shown, hidden, polls = 0, settled } of [
  {
    label: 'follows a succeeded Resume receipt with a fresh primary status read', control: 'Resume',
    statuses: [
      importing, importing, { ...importing, status: 'queued', progress_revision: 6 }, { ...importing, status: 'complete', progress_revision: 7 },
    ],
    shown: [/Resume requested · bot action pending/], polls: 1, settled: /Resume requested/,
  },
  {
    label: 'clears a Pause that lands after the import already completed', control: 'Pause', outcome: 'member_sync_already_completed',
    statuses: [
      { ...importing, status: 'running', progress_revision: 4 },
      ...Array(3).fill({ ...importing, status: 'complete', phase: 'complete', progress_revision: 4, initial_completed_at: AS_OF }),
    ],
    shown: [/Pause requested/], polls: 1, settled: /Pause requested/,
  },
  {
    label: 'stops pending-control polling when the bot action fails', control: 'Resume', receipt: 'failed',
    statuses: [importing, importing],
    shown: [/resume action failed. Check Bot actions for details/], hidden: /Resume requested/,
  },
  {
    label: 'retains an acknowledged control and retries after a status refresh error', control: 'Resume',
    statuses: [importing, outage],
    shown: [/Resume requested · bot action pending/, /Could not refresh import status/], polls: 1,
  },
  {
    label: 'keeps a restore-interrupted control unconfirmed rather than claiming it applied', control: 'Resume',
    statuses: [{ ...importing, run_id: 'before-restore', progress_revision: 10 },
      { ...importing, run_id: 'restored-run', progress_revision: 2, reconciliation_needed: true }],
    shown: [/Import status changed after a restore. Check Bot actions/], hidden: /Resume requested/,
  },
]) test(`Members ${label}`, async () => {
  const action = { ...memberAction };
  const { h, panel, reads } = await membersPage(inOrder(...statuses), {
    control: () => action,
    receipts: () => [{ ...action, state: action.state === 'pending' ? receipt : action.state, outcome }],
  });
  assert.equal(reads('/member-sync'), 1);
  await clickButton(panel, control);
  await settle();
  for (const text of shown) assert.match(textOf(panel), text);
  if (hidden) assert.doesNotMatch(textOf(panel), hidden);
  assert.deepEqual([reads('/member-sync'), countTimers(h, 10000)], [2, polls]);
  if (!settled) return;
  action.state = 'succeeded';
  await runMemberPoll(h);
  assert.equal(reads('/member-sync'), 4, 'success is confirmed by a status read that starts after the receipt');
  assert.doesNotMatch(textOf(panel), settled);
  assert.equal(countTimers(h, 10000), 0);
});

test('Members releases a reused successful Retry after reading current status', async () => {
  const receipt = { ...memberAction, id: 'earlier-retry', state: 'succeeded' };
  const { h, panel, calls } = await membersPage({ ...importing, status: 'waiting', progress_revision: 8 }, { control: receipt, receipts: [receipt] });
  const key = `${h.app.workspaceKey()}:action:POST:/api/guilds/${GUILD}/member-sync/actions:{"operation":"retry"}`;
  h.session.set(key, JSON.stringify({ request_id: '1000_previous', enrollment_id: 'member-enrollment' }));
  assert.equal(button(panel, 'Retry').disabled, false);
  await clickButton(panel, 'Retry');
  await settle();
  const sent = calls.find(({ url }) => url.endsWith('/member-sync/actions'));
  assert.equal(JSON.parse(sent.opts.body).request_id, '1000_previous', 'Retry reuses the saved request');
  assert.doesNotMatch(textOf(panel), /Retry requested/);
  assert.equal(button(panel, 'Retry').disabled, false);
});

test('Members keeps polling audit-only recovery while visible and stops when it completes or hides', async () => {
  const waiting = { ...finished, audit_recovery_status: 'waiting', audit_recovery_phase: 'ban' };
  const { h, reads } = await membersPage(inOrder(waiting, waiting, { ...waiting, audit_recovery_status: 'complete' }));
  assert.deepEqual([reads('/member-sync'), countTimers(h, 10000)], [1, 1]);
  visibility(h, 'hidden');
  assert.equal(countTimers(h, 10000), 0);
  visibility(h, 'visible');
  await settle();
  assert.equal(reads('/member-sync'), 1, 'visibility must preserve the pending deadline');
  await runMemberPoll(h);
  assert.equal(reads('/member-sync'), 2);
  await runMemberPoll(h, 20000);
  assert.deepEqual([reads('/member-sync'), countTimers(h, 10000)], [3, 0]);
});

test('Members retries its first failed visible status read and renders the recovered status', async () => {
  const { h, panel, reads } = await membersPage(inOrder(outage,
    { ...finished, processed: 12, total_estimate: 12, total_is_estimated: false, percent: 100 }));
  assert.match(textOf(panel), /Could not load import status. Retrying shortly while visible/);
  assert.equal(countTimers(h, 10000), 1);
  await runMemberPoll(h);
  assert.deepEqual([reads('/member-sync'), countTimers(h, 10000)], [2, 0]);
  assert.match(textOf(panel), /12 records saved in this run/);
  assert.doesNotMatch(textOf(panel), /Could not load import status/);
});

for (const retryAfter of [null, '30']) test(`Members retries a status 503 during audit backoff (Retry-After: ${retryAfter})`, async () => {
  const now = Date.UTC(2026, 10, 23, 12);
  const auditDelay = 3600000, refreshAfter = 60000, readRetryDelay = retryAfter ? 30000 : 10000;
  const status = as_of => ({
    ...finished, progress_revision: 7, run_kind: 'initial', initial_completed_at: now - 60000, coverage: 'uncertain', as_of,
    reconciliation_needed: true, reconciliation_reason: 'bot restarted', gap_at: now, gap_auto_clear: true, automatic_reconcile_at: null,
    audit_recovery_status: 'needs_attention', audit_recovery_reason: 'permission_denied',
    audit_recovery_phase: 'ban', audit_recovery_next_attempt_at: now + auditDelay,
  });
  const { h, panel, reads } = await membersPage(inOrder(
    status(now),
    errResponse(503, { error: 'Member sync status temporarily unavailable' }, retryAfter),
    status(now + refreshAfter + readRetryDelay),
  ));
  assert.equal(reads('/member-sync'), 1);
  assert.ok(countTimers(h, auditDelay) > 0);
  h.advanceTime(refreshAfter);
  await clickButton(panel, 'Refresh');
  assert.equal(reads('/member-sync'), 2);
  assert.match(textOf(panel), /Could not refresh import status/);
  await runMemberPoll(h, readRetryDelay);
  assert.equal(reads('/member-sync'), 3);
  assert.doesNotMatch(textOf(panel), /Could not refresh import status/);
  assert.match(textOf(panel), /Member list may be out of date/);
  assert.ok(countTimers(h, auditDelay - refreshAfter - readRetryDelay) > 0);
});

test('Members accepts a later primary restore status but rejects an older in-flight response', async () => {
  let resolveOldRequest;
  const { panel, reads } = await membersPage(inOrder(
    { ...finished, run_id: 'before-restore', progress_revision: 20, processed: 99 },
    () => new Promise(resolve => { resolveOldRequest = resolve; }),
    { ...finished, run_id: 'restored-run', processed: 3, reconciliation_needed: true },
  ));
  clickButton(panel, 'Refresh');
  await clickButton(panel, 'Refresh');
  assert.equal(reads('/member-sync'), 3);
  assert.match(textOf(panel), /3 records saved in this run/);
  assert.match(textOf(panel), /Member list may be out of date/);
  resolveOldRequest({ ...finished, run_id: 'before-restore', progress_revision: 21, processed: 777 });
  await settle();
  assert.match(textOf(panel), /3 records saved in this run/);
  assert.doesNotMatch(textOf(panel), /777 records saved/);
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

const gapAt = Date.UTC(2026, 10, 23, 12);
const uncertain = {
  ...finished, run_kind: 'initial', initial_completed_at: gapAt - 1000, coverage: 'uncertain', as_of: gapAt,
  reconciliation_needed: true, gap_at: gapAt, reconciliation_reason: 'bot stopped unexpectedly',
};
const blockedReconcile = { ...uncertain, run_kind: 'reconcile', phase: 'members' };
const stalledImport = {
  status: 'queued', coverage: 'stalled', run_kind: 'initial', run_id: 'seed', phase: 'members',
  started_at: gapAt - 7200000, status_reason: 'Import stopped progressing', as_of: gapAt,
};
for (const [label, sync, control, status, notice, ...card] of [
  ['automatic reconcile progress', { ...blockedReconcile, coverage: 'reconciling', status: 'queued' }, 'Pause',
    /^QueuedReconcile from Discord/, /Member list reconciling.*bot stopped unexpectedly.*normal request pace/],
  ['an automatic reconcile that is due', { ...uncertain, automatic_reconcile_at: gapAt }, 'Reconcile from Discord',
    /^Initial member import complete/, /Member list may be out of date.*can queue an automatic Reconcile/],
  ['the automatic reconcile cooldown', { ...uncertain, automatic_reconcile_at: gapAt + 3600000 }, 'Reconcile from Discord',
    /^Initial member import complete/, /Member list may be out of date.*Next automatic Reconcile: .+start sooner/],
  ['audit recovery that lacks permission', {
    ...uncertain, gap_auto_clear: true, audit_recovery_status: 'needs_attention',
    audit_recovery_reason: 'permission_denied', audit_recovery_next_attempt_at: gapAt + 3600000,
  }, 'Reconcile from Discord', /^Initial member import complete/, /Member list may be out of date.*retry at the next attempt/,
  /permission_denied.*Audit recovery next attempt:/],
  ['a reconcile waiting on permission', { ...blockedReconcile, status: 'waiting', status_reason: 'permission_denied', next_attempt_at: gapAt + 60000 },
    'Retry', /^WaitingReconcile from Discord.*permission_denied/, /Member list may be out of date.*retry at the next attempt/, /Next attempt:/],
  ['a reconcile that needs a manual Retry', { ...blockedReconcile, status: 'needs_attention', status_reason: 'pagination_stalled' }, 'Retry',
    /^Needs attentionReconcile from Discord.*pagination_stalled/, /Member list may be out of date.*Resolve the reported error and select Retry/],
  ['a stalled initial import with its next attempt', { ...stalledImport, next_attempt_at: gapAt + 60000 }, 'Pause',
    /^Stalled.*Import stopped progressing/, /^Member list: partial/, /Next attempt: (?!not scheduled).+/],
  ['a stalled initial import with no next attempt', { ...stalledImport, next_attempt_at: null }, 'Pause',
    /^Stalled.*Import stopped progressing/, /^Member list: partial/, /Next attempt: not scheduled/],
]) test(`Members shows ${label} and offers ${control}`, async () => {
  const { panel } = await membersPage(sync);
  assert.match(textOf(memberImportStatus(panel)), status);
  assert.match(textOf(memberCoverage(panel)), notice);
  for (const text of card) assert.match(textOf(memberImport(panel)), text);
  assert.ok(button(panel, control));
});

test('Members replaces a preliminary ETA with a one-line summary and final empty copy without refetching the directory', async () => {
  const { h, panel, calls } = await membersPage(inOrder(
    {
      ...running, status: 'queued', progress_revision: 1, processed: 10, total_estimate: 100, total_is_estimated: true, percent: 10,
      phase_remaining_seconds: 900, phase_finish_at: AS_OF + 900000,
      estimate_reason: 'preliminary member-stage estimate; later stages have unknown totals',
    },
    { ...running, status: 'complete', phase: 'complete', progress_revision: 11, processed: 100, total_estimate: 100, total_is_estimated: false, percent: 100 },
  ));
  assert.match(textOf(panel), /Preliminary member-stage estimate; later stages have unknown totals/);
  assert.match(textOf(panel), /10% of estimated member phase/);
  assert.match(textOf(directoryBody(panel)), /Import may still be incomplete/);
  assert.ok(panel.querySelector('progress'), 'a running import shows its progress bar');
  await runMemberPoll(h);
  assert.equal(panel.querySelector('progress'), null, 'a finished import has no full progress bar');
  assert.equal(textOf(memberImportStatus(panel)), 'Imported 100 members');
  assert.equal(textOf(memberCoverage(panel)), 'Member list: up to date');
  assert.equal(textOf(directoryBody(panel)), 'No members match these filters.');
  assert.doesNotMatch(textOf(panel), /100%|99%|Preliminary/);
  assert.equal(calls.filter(({ url }) => url.includes('/members?')).length, 1);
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

test('Members shows an unknown ETA without calling an unconfirmed paced worker offline', async () => {
  const { panel } = await membersPage({
    status: 'queued', phase: 'bans', run_id: 'initial-1', progress_revision: 9, processed: 80, total_estimate: 80, total_is_estimated: false,
    estimate_reason: 'worker_unconfirmed', phase_remaining_seconds: null, phase_finish_at: 1790999999999, as_of: AS_OF,
  });
  assert.match(textOf(panel), /80 members counted/);
  assert.deepEqual(phaseRows(panel).find(([phase]) => phase === 'Current bans'), ['Current bans', 'Queued', 'Unknown']);
  assert.equal(panel.querySelector('progress').getAttribute('aria-valuetext'), 'Unknown number of records committed in current phase; total unknown');
  assert.match(textOf(panel), /Remaining: Unknown until worker activity is confirmed · Expected finish: Unknown/);
  assert.match(textOf(panel), /bot may be between paced pages/);
  assert.doesNotMatch(textOf(panel), /worker is offline/i);
});

test('Members keeps controls unavailable until a real first job exists and after corrupt metadata loss', async () => {
  const awaitingJob = {
    status: 'queued', phase: 'members', run_kind: 'initial', run_id: null, progress_revision: 0, status_reason: 'awaiting first bot initialization',
  };
  const { panel, reads } = await membersPage(inOrder(
    awaitingJob,
    { status: 'needs_attention', phase: null, run_id: null, progress_revision: 0, status_reason: 'member import metadata is missing' },
    { ...awaitingJob, run_id: 'real-first-run', progress_revision: 1, status_reason: undefined },
  ), { control: memberAction });
  assert.equal(memberImport(panel).querySelector('details, table, dl, progress'), null, 'nothing to expand before a first run exists');
  assert.equal(textOf(memberImportStatus(panel)),
    'The bot will create the first import job when it is online. Import controls become available after that job exists.');
  assert.match(textOf(memberCoverage(panel)), /^Member list: partial/);
  assert.deepEqual(importControls(panel), [['Pause', true]]);
  await clickButton(panel, 'Pause');
  assert.equal(reads('/member-sync/actions'), 0, 'even a stale programmatic click cannot submit without a job');
  await clickButton(panel, 'Refresh');
  const metadataNotice = findNode(panel, n => n.localName === 'p' && /^Import metadata is unavailable. Controls are disabled/.test(textOf(n)));
  assert.equal(metadataNotice.className, 'alert alert-warning');
  assert.deepEqual(importControls(panel), [['Retry', true]]);
  await clickButton(panel, 'Retry');
  assert.equal(reads('/member-sync/actions'), 0);
  await clickButton(panel, 'Refresh');
  assert.deepEqual(importControls(panel), [['Pause', false]], 'Pause becomes available once the first run exists');
});

for (const [label, recovery, controls] of [
  ['enables Retry when audit recovery pagination stalls', { audit_recovery_status: 'needs_attention', audit_recovery_reason: 'pagination_stalled' },
    [['Retry', false], ['Reconcile from Discord', false]]],
  ['omits Retry when audit recovery is healthy', { audit_recovery_status: 'complete' }, [['Reconcile from Discord', false]]],
]) test(`Members ${label} after initial complete`, async () => {
  const { panel } = await membersPage({ ...finished, ...recovery });
  assert.deepEqual(importControls(panel), controls);
});

test('Members lays out a finished import as one summary line with its history behind collapsed Details', async () => {
  const finishedAt = AS_OF - 41 * 86400000;
  const status = as_of => ({
    ...finished, run_kind: 'initial', processed: 10749, member_processed: 10539, ban_processed: 192, verify_processed: 0, audit_processed: 18,
    local_history_complete: true, total_estimate: 10539, total_is_estimated: false, percent: 100,
    started_at: finishedAt - 49 * 60000, initial_completed_at: finishedAt, last_success_at: finishedAt,
    last_success_processed: 10749, last_progress_at: finishedAt, as_of,
  });
  const { h, panel, reads } = await membersPage(inOrder(status(AS_OF), status(AS_OF + 86400000)), { members: [member('10002', 'Test Member 1')] });
  const card = memberImport(panel), details = importDetails(panel);
  assert.equal(textOf(memberCoverage(panel)), 'Member list: up to date');
  assert.ok(memberCoverage(panel).compareDocumentPosition(card) & h.window.Node.DOCUMENT_POSITION_FOLLOWING);
  // One line: counts, completion date and duration.
  const summary = memberImportStatus(panel);
  assert.match(textOf(summary), /^Imported 10,539 members and 192 bans on .+ \(49 min\)$/);
  assert.equal(summary.querySelector('time').getAttribute('datetime'), new Date(finishedAt).toISOString());
  // No Complete status pill, full progress bar or "100% complete" triple.
  assert.equal(panel.querySelector('progress'), null, 'no full progress bar');
  assert.doesNotMatch(textOf(panel), /100%|Complete\b/);
  // Phase rows, totals and secondary times sit in a native disclosure that starts collapsed.
  assert.equal(details.open, false);
  assert.equal(textOf(details.querySelector('summary')), 'Details');
  assert.deepEqual(phaseRows(panel), [
    ['Members', 'Done', '10,539'],
    ['Current bans', 'Done', '192'],
    ['Departure checks', 'Done', '0'],
    ['Audit log entries', 'Done', '18'],
    ['Local case history', 'Done', 'Not counted'],
    ['Total', '10,749 records saved in this run · 10,539 members counted'],
  ]);
  assert.ok([...card.querySelectorAll('table, dl')].every(n => details.contains(n)), 'no table or fact list outside Details');
  assert.deepEqual([...details.querySelectorAll('dt')].map(textOf), ['Run results', 'Status checked']);
  // One completion time: the summary date. The same moment is not repeated under other labels.
  assert.doesNotMatch(textOf(panel), /Initial import completed|Last successful run|Last committed progress|Status read at|Took /);
  const visible = outsideDetails(panel);
  assert.equal(visible.match(/\b20\d\d\b/g)?.length, 1, `one visible timestamp in: ${visible}`);
  assert.ok(visible.length < 120, `status summary stays short: ${visible}`);
  assert.deepEqual([...card.querySelectorAll('button')].map(textOf), ['Reconcile from Discord']);
  const readAt = () => textOf(findNode(memberImport(panel), n => n.localName === 'dt' && textOf(n) === 'Status checked').nextElementSibling);
  const firstReadAt = readAt();
  h.advanceTime(86400000);
  await clickButton(panel, 'Refresh');
  assert.equal(reads('/member-sync'), 2, 'Refresh reads the status again');
  assert.notEqual(readAt(), firstReadAt, 'Details render the later server read');
  assert.match(textOf(memberImportStatus(panel)), /\(49 min\)$/, 'a finished run keeps its duration');
  const history = () => findNode(panel, n => n.getAttribute?.('aria-label') === 'Member history');
  assert.equal(history(), null, 'no empty history card');
  await fire(iconAction(panel, 'View history'), 'click');
  assert.ok(textOf(history()).length > 0, 'Member history renders content');
});

test('Members keeps a running import compact but visible outside Details', async () => {
  const { h, panel } = await membersPage({
    ...running, run_kind: 'initial', processed: 4200, member_processed: 4200, total_estimate: 10000, total_is_estimated: true, percent: 42,
    started_at: AS_OF - 600000, last_progress_at: AS_OF - 15000, as_of: AS_OF,
  });
  const details = importDetails(panel), bar = memberImport(panel).querySelector('progress');
  assert.equal(details.open, false);
  assert.equal(textOf(memberImportStatus(panel)), 'RunningInitial member import · Stage: Members · 42% of estimated member phase');
  assert.ok(bar && !details.contains(bar), 'live progress is visible, not hidden in Details');
  assert.equal(bar.getAttribute('value'), '42');
  assert.match(outsideDetails(panel), /Elapsed: 10 minutes · Remaining: Unknown/);
  assert.equal(details.contains(button(memberImport(panel), 'Pause')), false);
  assert.match(textOf(memberCoverage(panel)), /^Member list: partial/);
  const trigger = memberCoverage(panel).querySelector('.tooltip-trigger');
  assert.match(textOf(await openTooltip(trigger)), /^Results stay partial until the import finishes/);
  await fire(trigger, 'keydown', { key: 'Escape' });
  assert.match(textOf(details), /4,200 records saved in this run · approximately 10,000 members estimated/);
  details.open = true;
  await runMemberPoll(h);
  assert.equal(importDetails(panel), details, 'a status refresh keeps the same disclosure');
  assert.equal(details.open, true, 'an opened Details stays open across polling');
});

for (const [status, reason, label, control] of [
  ['needs_attention', 'discord page did not advance', 'Needs attention', 'Retry'],
  ['paused', 'paused by administrator', 'Paused', 'Resume'],
  ['waiting', 'discord_unavailable', 'Waiting', 'Pause'],
]) test(`Members keeps a ${status} import's state and reason visible outside Details`, async () => {
  const { panel } = await membersPage({
    status, status_reason: reason, phase: 'bans', run_id: 'initial-1', progress_revision: 6,
    processed: 900, member_processed: 880, ban_processed: 20, as_of: AS_OF,
  });
  const card = memberImport(panel), details = importDetails(panel);
  assert.equal(textOf(memberImportStatus(panel)), `${label}Initial member import · Stage: Current bans${reason}`);
  assert.ok(outsideDetails(panel).includes(reason));
  const stateLabel = findNode(memberImportStatus(panel), n => textOf(n) === label && n.children.length === 0);
  for (const node of [memberImportStatus(panel), stateLabel, card.querySelector('progress'), button(card, control)]) {
    assert.ok(node && !details.contains(node), 'state, progress and control stay visible outside Details');
  }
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
    const joined = [...directoryBody(panel).rows].map(row => textOf(row.cells[2]));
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

test('Members coverage banner wraps its Reconcile action inside the box', () => {
  const css = fs.readFileSync(new URL('../../frontend/style.css', import.meta.url), 'utf8');
  const rule = selector => {
    const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const block = css.match(new RegExp(`(?:^|\\n)${escaped}\\s*\\{([^}]*)\\}`));
    assert.ok(block, `missing ${selector}`);
    return Object.fromEntries(block[1].split(';').map(d => d.split(':').map(v => v.trim())).filter(([k]) => k));
  };
  // The banner wraps its actions when horizontal space runs out.
  assert.equal(rule('.alert-wrap').display, 'flex');
  assert.equal(rule('.alert-wrap')['flex-wrap'], 'wrap');
  assert.equal(rule('.alert-wrap > *')['min-width'], '0');
  assert.equal(rule('.alert-wrap > *')['max-width'], '100%');
  assert.match(rule('.alert-wrap > :first-child').flex, /^1 1 /);
});

test('Members updates the live rate-limit countdown without rendering directory rows', async () => {
  const estimate = { phase: 'members', run_id: 'initial-1', phase_remaining_seconds: 240, phase_finish_at: AS_OF + 240000, as_of: AS_OF };
  const limited = {
    ...estimate, status: 'waiting', status_reason: 'rate_limited', estimate_reason: 'rate_limited', progress_revision: 1,
    next_attempt_at: AS_OF + 90000, processed: 0, last_progress_at: AS_OF - 60000,
    last_success_at: AS_OF - 120000, last_success_processed: 11000, last_success_inserted: 10900, last_success_updated: 50, last_success_unchanged: 50,
  };
  const later = [
    { ...estimate, status: 'waiting', status_reason: 'discord_unavailable', estimate_reason: 'discord_unavailable', progress_revision: 2,
      next_attempt_at: AS_OF + 90000, last_progress_at: AS_OF - 60000 },
    { ...estimate, status: 'paused', estimate_reason: 'paused', progress_revision: 3 },
    { ...estimate, status: 'queued', estimate_reason: 'worker_offline', progress_revision: 4 },
  ];
  let directoryReads = 0, reads = 0;
  const h = harness(async url => {
    if (url.endsWith('/member-sync')) return response([limited, ...later][reads++]);
    ++directoryReads;
    const members = Array.from({ length: 50 }, (_, i) => member(String(20000 + i), `Directory read ${directoryReads}, member ${i + 1}`));
    return response({ members, next_cursor: null });
  });
  const rowRenders = h.measureMemberRowRenders();
  const panel = memberView(h);
  await settle();
  const runCountdown = async elapsed => {
    const countdown = [...h.timers].find(([, timer]) => timer.delay === 1000);
    assert.ok(countdown, 'known rate limit schedules a visible countdown');
    h.advanceTime(elapsed);
    h.timers.delete(countdown[0]);
    await countdown[1].fn();
  };
  const initialRowRenders = rowRenders();
  assert.ok(initialRowRenders >= 50, 'the counter observes the populated directory');
  for (const text of [
    /Directory read 1, member 50/,
    /Rate limit: retry in 1m 30s/,
    /Remaining: about 4 minutes for this phase · Expected finish: (?!Unknown)/,
    /0 records saved in this run/,
    /Last successful run.*11,000 processed · 10,900 inserted · 50 updated · 50 unchanged/,
    /Last progress/,
    /Status checked/,
  ]) assert.match(textOf(panel), text);
  assert.doesNotMatch(textOf(panel), /Status updated/);
  await runCountdown(1500);
  assert.match(textOf(panel), /Rate limit: retry in 1m 29s/);
  assert.equal(rowRenders() - initialRowRenders, 0, 'countdown tick renders zero directory rows');
  visibility(h, 'hidden');
  assert.equal(countTimers(h, 1000), 0);
  h.advanceTime(60000);
  assert.match(textOf(panel), /Rate limit: retry in 1m 29s/);
  visibility(h, 'visible');
  await settle();
  assert.match(textOf(panel), /Remaining: about 3 minutes for this phase/);
  assert.match(textOf(panel), /Rate limit: retry in 0m 29s/);
  await runCountdown(190000);
  assert.match(textOf(panel), /Remaining: Unknown · Expected finish: Unknown/);
  assert.match(textOf(panel), /Rate limit: retry due now/);
  assert.equal(rowRenders() - initialRowRenders, 0, 'visibility and retry-due updates render zero directory rows');
  assert.deepEqual([reads, directoryReads], [1, 1], 'the countdown makes no requests');
  for (const { estimate_reason: reason } of later) {
    const before = rowRenders();
    await clickButton(panel, 'Refresh');
    assert.ok(rowRenders() > before, 'a fresh page renders updated directory rows');
    assert.match(textOf(panel), new RegExp(`Directory read ${directoryReads}, member 50`));
    assert.match(textOf(panel), /Remaining: Unknown( until worker activity is confirmed)? · Expected finish: Unknown/);
    assert.doesNotMatch(textOf(panel), /Rate limit: retry in/);
    assert.equal(countTimers(h, 1000), 0, reason);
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

test('Members separates current ban reason from an unresolved Gateway action', async () => {
  const { panel } = await membersPage(finished, {
    members: [departed({ is_banned: true, current_ban_reason: 'Current rule' })],
    history: [{ kind: 'ban', occurred_at_ms: AS_OF, source_kind: 'gateway_observation_unlinked', case_id: 'case-1' }],
  });
  assert.match(textOf(panel), /Current reason: Current rule/);
  await openHistory(panel);
  assert.match(textOf(panel), /Gateway observation; action time unconfirmed/);
  assert.match(textOf(panel), /Case case-1/);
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

test('Members labels verified state changes with unknown event time and separate check time', async () => {
  const { panel } = await membersPage({
    ...finished, reconciliation_needed: true, audit_recovery_status: 'waiting', audit_recovery_phase: 'unban', audit_recovery_processed: 3,
    audit_recovery_reason: 'rate_limited', audit_recovery_next_attempt_at: AS_OF, audit_recovery_last_progress_at: AS_OF - 10000,
  }, {
    members: [departed()],
    history: ['member_state', 'ban_absent_state', 'ban_present_state', 'membership_state'].map(kind => ({
      kind: `${kind}_observation`, occurred_at_ms: null, observed_at_ms: AS_OF, source_kind: 'state_reconciliation', case_id: null,
    })),
  });
  await openHistory(panel);
  for (const text of [
    /Membership absence · Unknown/,
    /Membership state check · Unknown/,
    /Ban absent \(time unknown\) · Unknown/,
    /Ban present \(time unknown\) · Unknown/,
    /Checked /,
    /Bounded audit recovery: Unban actions · waiting · 3 entries checked · rate_limited/,
    /Audit recovery next attempt:/,
    /Audit recovery last progressed:/,
  ]) assert.match(textOf(panel), text);
  assert.doesNotMatch(textOf(panel), /Ban present \(time unknown\) · \d{4}|Case /);
});

for (const route of ['same guild', 'late callback', 'cancelled navigation']) test(`Members case handoff: ${route}`, async () => {
  const calls = [];
  const h = harness(async url => {
    calls.push(url);
    if (url.endsWith('/member-sync')) return response({ status: 'complete' });
    if (url.includes('/members?')) return response({ members: [{ user_id: '7' }] });
    if (url.includes('/members/7/history')) return response({ entries: [{ kind: 'ban', case_id: CASE_ID }] });
    return response({ cases: [], history: [] });
  }, new Map(), new Map(), () => false);
  const panel = memberView(h);
  await settle();
  await openHistory(panel);
  const jump = iconAction(panel, `Open case ${CASE_ID}`);
  if (route === 'late callback') h.app.state.guildId = OTHER_GUILD;
  if (route === 'cancelled navigation') h.app.markDirty();
  await fire(jump, 'click');
  await settle();
  if (route !== 'same guild') {
    h.app.state.guildId = OTHER_GUILD;
    h.app.tabCases();
    await settle();
    assert.equal(calls.filter(url => url.includes(`/cases/${CASE_ID}`)).length, 0, 'old case intent must not follow a changed/cancelled view');
    return;
  }
  assert.ok(calls.includes(`/api/guilds/${GUILD}/cases/${CASE_ID}`));
  assert.equal(h.app.state.tab, 'cases');
  assert.ok(caseDialog(h), 'the handoff opens the case file dialog');
  const linked = () => new URLSearchParams(h.location.search);
  assert.equal(linked().get('case'), CASE_ID, 'the opened case has a shareable URL');
  await fire(iconAction(caseDialog(h), 'Close case'), 'click');
  await fire(h.document.querySelector('#content thead button'), 'click');
  assert.deepEqual(['list', 'guild', 'sort', 'case'].map(key => linked().get(key)), ['cases', GUILD, 'case', null],
    'sorting after dismissal keeps the list URL');
  h.app.navigate('members');
  assert.equal(linked().has('case'), false, 'the case link stays in Cases');
});

test('Members labels its filters and counts first, middle, last and empty pages', async () => {
  const cursors = [];
  const people = (from, count) => Array.from({ length: count }, (_, i) => member(String(20000 + from + i), `Person ${from + i}`));
  const h = harness(async url => {
    if (url.endsWith('/member-sync')) return response({ ...finished, progress_revision: 1 });
    const q = searchParams(url), after = q.get('after');
    if (url.includes('/members?')) cursors.push(after);
    if (q.get('status') === 'banned') return response({ members: [], next_cursor: null });
    if (after === 'c1') return response({ members: people(50, 50), next_cursor: 'c2' });
    if (after === 'c2') return response({ members: people(100, 20), next_cursor: null });
    return response({ members: people(0, 50), next_cursor: 'c1' });
  });
  const panel = memberView(h);
  await settle();
  const status = memberLabelled(panel, 'Status');
  assert.equal(memberLabelled(panel, 'Search').localName, 'input');
  assert.equal(status.localName, 'select');
  assert.equal(memberLabelled(panel, 'Joined from (UTC)').type, 'date');
  assert.equal(memberLabelled(panel, 'Joined to (UTC)').type, 'date');
  assert.equal(status.selectedOptions[0].textContent, 'Current members');
  assert.match(textOf(panel), /Default order is newest join first/);
  assert.match(panel.querySelector('th[aria-sort="descending"]').textContent, /JoinedNewest first/);
  assert.deepEqual([...panel.querySelectorAll('thead button')].map(node => node.firstChild.textContent), ['Member', 'User ID', 'Joined', 'Status']);
  const count = () => textOf(findNode(panel, n => n.getAttribute?.('aria-live') === 'polite'));
  assert.equal(count(), 'Page 1 · 1–50');
  await clickButton(panel, 'Next page');
  assert.equal(count(), 'Page 2 · 51–100');
  await clickButton(panel, 'Next page');
  assert.equal(count(), 'Page 3 · 101–120 of 120');
  assert.equal(button(panel, 'Next page').disabled, true);
  await clickButton(panel, 'First page');
  assert.equal(count(), 'Page 1 · 1–50');
  status.value = 'banned';
  await fire(status, 'change');
  assert.equal(count(), 'No results');
  assert.deepEqual(cursors, [null, 'c1', 'c2', null, null]);
});

// Holds directory and history reads open so a test can finish them out of order.
function heldMembersPage({ firstPage } = {}) {
  const lists = [], histories = [];
  let served = !firstPage;
  const h = harness((url, opts) => {
    if (url.endsWith('/member-sync')) return Promise.resolve(response({ status: 'complete', phase: 'complete' }));
    if (!url.includes('/history') && !served) { served = true; return Promise.resolve(response({ members: firstPage })); }
    return new Promise(resolve => {
      (url.includes('/history') ? histories : lists).push({ url, signal: opts.signal, finish: data => { resolve(response(data)); return settle(); } });
    });
  });
  return { h, panel: memberView(h, 'member-enrollment'), lists, histories };
}

test('Members rejects a pending old search result before the debounce fires', async () => {
  const { h, panel, lists } = heldMembersPage();
  assert.equal(lists.length, 1);
  await typeValue(memberLabelled(panel, 'Search'), 'New Query');
  assert.equal(lists[0].signal.aborted, true);
  await lists[0].finish({ members: [member('10002', 'Old Result')] });
  assert.doesNotMatch(textOf(panel), /Old Result/);
  const debounce = [...h.timers].find(([, timer]) => timer.delay === 300);
  assert.ok(debounce);
  h.timers.delete(debounce[0]);
  debounce[1].fn();
  assert.equal(lists.length, 2);
  assert.match(lists[1].url, /q=New\+Query/);
  await lists[1].finish({ members: [member('10006', 'New Result')] });
  assert.match(textOf(panel), /New Result/);
  assert.doesNotMatch(textOf(panel), /Old Result/);
});

test('Members filter, date, and sort changes discard old history and list responses immediately', async () => {
  const { panel, lists, histories } = heldMembersPage({ firstPage: [member('10002', 'Test Member 1')] });
  await settle();
  fire(iconAction(panel, 'View history'), 'click');
  assert.equal(histories.length, 1);
  const filter = memberLabelled(panel, 'Status');
  filter.value = 'banned';
  fire(filter, 'change');
  assert.equal(histories[0].signal.aborted, true);
  await histories[0].finish({ entries: [{ kind: 'ban', occurred_at_ms: AS_OF, source_kind: 'discord_audit' }] });
  assert.doesNotMatch(textOf(panel), /Discord audit action/);
  assert.match(lists[0].url, /status=banned/);
  const date = memberLabelled(panel, 'Joined from (UTC)');
  date.value = '2026-09-01';
  fire(date, 'change');
  assert.equal(lists[0].signal.aborted, true);
  await lists[0].finish({ members: [member('10002', 'Wrong Filter')] });
  assert.doesNotMatch(textOf(panel), /Wrong Filter/);
  const datedList = lists.at(-1);
  fire(panel.querySelector('th[aria-sort="descending"] button'), 'click');
  assert.equal(datedList.signal.aborted, true);
  assert.match(panel.querySelector('th[aria-sort="ascending"]').textContent, /JoinedOldest first/);
  const query = searchParams(lists.at(-1).url);
  assert.deepEqual(['from', 'status', 'sort', 'dir'].map(key => query.get(key)), ['2026-09-01', 'banned', 'joined', 'asc']);
  await lists.at(-1).finish({ members: [member('10007', 'Right Filter')] });
  assert.match(textOf(panel), /Right Filter/);
});

test('Members restores sort and filters from its URL and discards the cursor on sort', async () => {
  const queries = [];
  const h = harness(async url => {
    if (url.endsWith('/member-sync')) return response({ status: 'complete' });
    queries.push(searchParams(url));
    return response({ members: [{ user_id: '41' }], next_cursor: 'next-member' });
  });
  h.location.search = `?list=members&guild=${OTHER_GUILD}&sort=name&dir=desc&status=all&q=example&to=2026-11-16`;
  h.app.restoreWorkspace();
  assert.deepEqual([h.app.state.guildId, h.app.state.tab], [OTHER_GUILD, 'members']);
  const panel = memberView(h);
  await settle();
  assert.deepEqual(['Search', 'Status', 'Joined to (UTC)'].map(label => memberLabelled(panel, label).value), ['example', 'all', '2026-11-16']);
  const descending = panel.querySelector('th[aria-sort="descending"] button');
  assert.equal(descending.textContent, 'Member');
  const down = descending.querySelector('svg path').getAttribute('d');
  await clickButton(panel, 'Next page');
  assert.equal(queries.at(-1).get('after'), 'next-member');
  await fire(descending, 'click');
  const ascending = panel.querySelector('th[aria-sort="ascending"] button');
  assert.notEqual(ascending.querySelector('svg path').getAttribute('d'), down);
  for (const params of [queries.at(-1), new URLSearchParams(h.location.search)]) {
    assert.deepEqual(['sort', 'dir', 'q', 'status', 'to', 'after'].map(key => params.get(key)), ['name', 'asc', 'example', 'all', '2026-11-16', null]);
  }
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

test('an older refresh cannot roll back an acknowledged mutation representation', async () => {
  let resolveRefresh;
  const { app } = harness(() => new Promise(resolve => { resolveRefresh = resolve; }));
  const stale = { rules: [{ rule_id: 'mention_spam', global: { enabled: true }, guild_override: null, effective: { enabled: true } }] };
  app.state.config = structuredClone(stale);
  const old = app.loadConfig();
  assert.equal(app.applyConfigPatch({ config_patch: { kind: 'rule', id: 'mention_spam', scope: 'guild', value: { enabled: false } } }), true);
  resolveRefresh(response(stale));
  await old;
  assert.equal(app.state.config.rules[0].effective.enabled, false);
  assert.equal(isLoading(app), false);
});

test('default-backed rule and template resets fall back instead of applying null', () => {
  const { app } = harness();
  const rule = { enabled: true };
  app.state.config = {
    rules: [{ rule_id: 'mention_spam', global: null, guild_override: rule, effective: rule }],
    templates: [{ event: 'member_join', global: null, guild_override: 'Guild text', effective: 'Guild text' }],
  };
  const reset = patch => app.applyConfigPatch({ config_patch: { ...patch, scope: 'guild', value: null } });
  assert.equal(reset({ kind: 'rule', id: 'mention_spam' }), false);
  assert.equal(app.state.config.rules[0].effective, rule);
  assert.equal(reset({ kind: 'template', event: 'member_join' }), false);
  assert.equal(app.state.config.templates[0].effective, 'Guild text');
});

test('bot-name settings patches replace stale nickname reconciliation status', () => {
  const { app } = harness();
  app.state.config = {
    settings: { prefix: '!', bot_name: 'Old' },
    settings_override: { bot_name: 'Old' },
    global_settings: { prefix: '/', bot_name: '' },
    nickname_reconcile: { state: 'terminal', last_error: 'old failure' },
  };
  assert.equal(app.applyConfigPatch({ config_patch: {
    kind: 'settings', scope: 'guild', settings: { prefix: '!', bot_name: 'New' },
    prefix_present: false, bot_name_present: true, bot_name: 'New', sync_nickname: false,
    nickname_reconcile: { state: 'pending', attempt_count: 0, next_attempt_at: 0, last_error_code: null, last_error: null, last_error_at: null },
  } }), true);
  assert.equal(app.state.config.settings.bot_name, 'New');
  assert.equal(app.state.config.nickname_reconcile.state, 'pending');
  assert.equal(app.state.config.nickname_reconcile.last_error, null);
});

test('failed refresh clears stale settings and exposes a retryable error', async () => {
  const { app } = harness(async () => { throw new Error('offline'); });
  app.state.config = { settings: { prefix: 'stale' } };
  assert.equal(await app.loadConfig(), undefined);
  assert.equal(app.state.config, null);
  assert.equal(app.state.configRead.error, 'offline');
  assert.equal(isLoading(app), false);
});

test('async actions block duplicate submissions and release after errors', async () => {
  const { app, toast } = harness();
  let reject, calls = 0;
  const run = () => { calls++; return new Promise((_, fail) => { reject = fail; }); };
  const pending = app.handleEvent(run, {});
  assert.equal(app.isBusy(), true);
  await app.handleEvent(run, {});
  assert.equal(calls, 1);
  reject(new Error('save refused'));
  await pending;
  assert.equal(app.isBusy(), false);
  await settle();
  assert.equal(toast().textContent, 'save refused');
});

// --- Settings, roles and recovered saves ---

const contentButton = (h, label) => h.elements.find(n => n.localName === 'button' && n.textContent === label);
const clickContent = (h, label) => fire(contentButton(h, label), 'click');
const inputWithValue = (h, value) => h.elements.find(n => n.localName === 'input' && n.value === value);

for (const [label, values, body] of [
  ['send only changed fields to the selected server', ['?'], { prefix: '?' }],
  ['keep clear-to-inherit and empty nickname distinct', ['', ''], { prefix: null, bot_name: '' }],
]) test(`settings patches ${label}`, async () => {
  const { calls, inputs, nodes, save } = settingsHarness();
  const settings = nodes.get('#content');
  assert.equal(settings.querySelector('[name="retention_days"]'), null);
  assert.ok(![...settings.querySelectorAll('label, [aria-label]')].some(node =>
    /\b(?:chat|message(?: history)?) retention\b/i.test(node.getAttribute('aria-label') ?? node.textContent)),
  'legacy retention values do not render an editable control');
  values.forEach((value, index) => { inputs[index].value = value; });
  await fire(save, 'click');
  assert.deepEqual(calls.filter(c => c.method === 'PUT'), [{ url: `/api/guilds/${GUILD}/settings`, method: 'PUT', body }]);
  assert.equal(calls.filter(c => c.url.endsWith('/config')).length, 0);
  assert.ok(calls.some(c => c.method === 'POST' && c.url.endsWith('/access-roles?include_case_delete_roles=true')));
});

test('partial settings actions preserve dirty sibling fields in the same card', async () => {
  const h = settingsHarness();
  h.app.renderTab();
  const [prefix, nickname] = h.document.querySelectorAll('input');
  await typeValue(prefix, '?');
  await typeValue(nickname, 'Draft nickname');
  await clickContent(h, 'Use global');
  assert.deepEqual([...h.document.querySelectorAll('input')].slice(0, 2).map(input => input.value), ['/', 'Draft nickname']);
  assert.equal(h.app.isDirty(), true);
});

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

for (const [status, code] of [[503, 'unavailable'], [401, 'auth_lost'], [403, 'guild_access_denied'], [409, 'guild_enrollment_changed']]) {
  test(`case-role reads on projected access-role error ${status}`, async () => {
    const { h, sent } = await rolesPage(route => ({
      [`POST ${ROLE_READ}`]: errResponse(status, { error: code, code }),
      'POST /case-delete-roles': response({ roles: ['777'], revision: 'case-revision' }),
      'PUT /case-delete-roles': response({ revision: 'saved-revision' }),
    })[route] ?? response({}));
    const caseReads = sent('POST /case-delete-roles');
    assert.equal(caseReads.length, status === 503 ? 1 : 0);
    if (status !== 503) return;
    assert.equal(caseRoles(h), '777');
    assert.match(h.document.querySelector('#content').textContent, /Couldn't load the roles\. Reload the page to try again\./);
    await setCaseRoles(h, '778');
    await clickContent(h, 'Save case-removal roles');
    const [save] = sent('PUT /case-delete-roles');
    assert.deepEqual(save.body, { roles: ['778'], revision: 'case-revision' });
    for (const { headers } of [caseReads[0], save]) assert.equal(headers['x-jmodguard-enrollment'], 'page-membership');
    assert.equal(h.app.isDirty(), false);
  });
}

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
const ignoreConfig = (users = []) => logConfig(logRow('message_edit', '111', { ignore: { users, channels: [] } }));
const logCard = (h, index = 0) => h.document.querySelectorAll('.log-channel-card')[index];
const logBox = (h, label, index) => pickerLabelled(logCard(h, index), label);
const lookups = puts => puts.map(({ headers }) => headers['x-jmodguard-save-lookup']);
const saveIds = puts => puts.map(({ headers }) => headers['x-jmodguard-save']);

// Each editor loses its first PUT acknowledgement. The server also holds a newer value than the one submitted.
const lostSaves = {
  ignore: {
    tab: 'logchannels', path: '/logfilters/message_edit', button: 'Save ignores', typed: '9007199254740993', current: '9007199254740995', initialReads: 0,
    config: () => ignoreConfig(),
    enter: (h, ids) => typeValue(logBox(h, 'Ignored members and bots'), ids),
    shown: h => pickerChips(logCard(h), 'Ignored members and bots').join().replace(/\D/g, ''),
    acknowledged: { ignore: { users: ['9007199254740993'], channels: [] } },
    read(url) {
      assert.ok(url.endsWith('/config'), url);
      return ignoreConfig(['9007199254740995']);
    },
  },
  role: {
    tab: 'settings', path: '/case-delete-roles', button: 'Save case-removal roles', typed: '2', current: '3', initialReads: 1,
    config: () => ({ enrollment_id: 'membership', settings: { prefix: '!', bot_name: '' }, settings_override: {}, global_settings: { prefix: '/' } }),
    enter: setCaseRoles,
    shown: caseRoles,
    acknowledged: { revision: 'revision-2' },
    read(url, first) {
      assert.ok(url.endsWith(first ? ROLE_READ : '/case-delete-roles'), url);
      return first ? { roles: [], case_delete_roles: ['1'], revision: 'revision-1' } : { roles: ['3'], revision: 'revision-3' };
    },
  },
};
for (const [kind, editor] of Object.entries(lostSaves)) for (const failRead of [false, true]) {
  test(`recovered ${kind} save reads the current value before settling (first read fails: ${failRead})`, async () => {
    const puts = [];
    let reads = 0, writes = 0, unavailable = failRead;
    const h = harness(async (url, { method, headers, body }) => {
      if (method === 'PUT') {
        puts.push({ url, headers, body: JSON.parse(body) });
        if (headers['x-jmodguard-save-lookup'] === '1') return response(editor.acknowledged);
        if (++writes === 1) throw new Error('acknowledgement lost');
        return response({ revision: 'revision-4' });
      }
      if (/\/server-names$/.test(url) || (kind === 'ignore' && /names$/.test(url))) return response({});
      const initial = ++reads <= editor.initialReads;
      const current = editor.read(url, initial);
      if (unavailable && !initial) throw new Error('current value unavailable');
      return response(current);
    });
    const heldSaves = () => [...h.session.keys()].filter(key => key.includes(':save:')).length;
    h.app.state.config = editor.config();
    h.app.state.tab = editor.tab;
    h.app.renderTab();
    await settle();
    if (kind === 'ignore') await fire(h.document.querySelectorAll('.sf-log-nav-btn')[1], 'click');
    await editor.enter(h, editor.typed);
    await clickContent(h, editor.button);
    await clickContent(h, editor.button);
    assert.deepEqual(lookups(puts), ['0', '1']);
    assert.equal(reads, editor.initialReads + 1, 'recovery must read the current value');
    if (failRead) {
      assert.equal(editor.shown(h), editor.typed);
      assert.equal(h.app.isDirty(), true);
      assert.match(h.toast().textContent, /current value unavailable/);
      assert.equal(heldSaves(), 1);
      unavailable = false;
      await clickContent(h, editor.button);
      assert.deepEqual(lookups(puts), ['0', '1', '1']);
    }
    assert.equal(new Set(saveIds(puts)).size, 1, 'every lookup names the original save');
    assert.ok(puts.every(({ url }) => url === `/api/guilds/${GUILD}${editor.path}`));
    assert.equal(writes, 1, 'reconciliation must never submit a new mutation');
    assert.equal(editor.shown(h), editor.current);
    assert.equal(h.app.isDirty(), false);
    assert.equal(heldSaves(), 0);
    if (kind === 'ignore') {
      assert.deepEqual([...h.app.state.config.log_channels[0].ignore.users], ['9007199254740995']);
      return;
    }
    await editor.enter(h, '4');
    await clickContent(h, editor.button);
    assert.equal(writes, 2);
    assert.equal(puts.at(-1).body.revision, 'revision-3', 'next mutation must use the reconciled revision');
    assert.equal(h.app.isDirty(), false);
  });
}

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

test('log channel ignore editor saves user and channel IDs as strings', async () => {
  const calls = [];
  const ignore = { users: ['9007199254740993', '9007199254740995'], channels: ['9007199254740997'] };
  const { h, row } = logPage((url, opts) => {
    if (/names$/.test(url)) return response({});
    calls.push({ url, opts });
    return response({ ignore });
  }, { config: ignoreConfig() });
  h.app.state.tab = 'logchannels';
  h.app.renderTab();
  await settle();
  const ignores = () => logCard(h).querySelector('details');
  assert.equal(ignores().open, false, 'the full list keeps ignores closed');
  assert.match(textOf(ignores()), /None/);
  await fire(h.document.querySelectorAll('.sf-log-nav-btn')[1], 'click');
  await typeValue(logBox(h, 'Ignored members and bots'), '9007199254740993 <@9007199254740995>, ');
  await typeValue(logBox(h, 'Ignored channels'), '<#9007199254740997>');
  await clickContent(h, 'Save ignores');
  assert.match(calls[0].url, /\/logfilters\/message_edit$/);
  assert.deepEqual(JSON.parse(calls[0].opts.body), ignore);
  assert.equal(calls[0].opts.headers['x-jmodguard-enrollment'], 'membership');
  assert.deepEqual(JSON.parse(JSON.stringify(row().ignore)), ignore);
  assert.match(textOf(ignores().querySelector('summary')), /2 members, 1 channel$/);
  await fire(h.document.querySelector('ul[aria-label="Ignored members and bots"] button'), 'click');
  assert.equal(h.app.isDirty(), true);
  await typeValue(logBox(h, 'Ignored members and bots'), `${ignore.users[0]}, `);
  await fire(logBox(h, 'Ignored members and bots'), 'keydown', { key: 'Enter' });
  assert.equal(h.app.isDirty(), false, 'a member taken out and put back is no change');
  for (const wrong of ['OtherBot', '<#9007199254740997>']) {
    await typeValue(logBox(h, 'Ignored members and bots'), wrong);
    await clickContent(h, 'Save ignores');
    assert.equal(calls.length, 1, `${wrong} must be rejected before calling the API`);
  }
});

test('queued log-channel receipts reconcile without a configuration refresh', async () => {
  const pending = queuedLogChannel();
  const { h, row } = logPage((url, options) => {
    assert.ok(isReceiptRead(url), url);
    assert.equal(options.method, 'POST', 'receipt reads must not use a cacheable GET');
    return response([{ ...pending, state: 'succeeded', outcome: 'log_channel_set' }]);
  }, { queued: [pending] });
  h.app.state.tab = 'analytics';
  await h.app.reconcileQueuedLogChannel(pending);
  assert.deepEqual([row().effective, row().pending_action], ['222', null]);
  assert.equal(h.toast().textContent, 'Log channel saved');
});

test('targeted log-channel watcher spans the default action lifetime and dispatch timeout', () => {
  const { app } = harness();
  assert.ok(app.actionReconcileDelays.reduce((sum, delay) => sum + delay, 0) >= 420_000);
  assert.ok(app.actionReconcileDelays[0] <= 1_000);
});

test('configuration reload preserves an admitted log-channel intent', async () => {
  const { h, row } = logPage(url => { assert.match(url, /\/config$/); return response(logConfig()); }, { queued: [queuedLogChannel()] });
  assert.equal(await h.app.loadConfig(), true);
  assert.deepEqual([row().effective, row().pending_action.id], ['222', 'log-job']);
});

test('terminal log receipt repaints while retaining an unrelated row draft', async () => {
  const pending = queuedLogChannel();
  let nameReads = 0;
  const { h } = logPage(url => {
    if (url.endsWith('/server-names')) nameReads += 1;
    if (url.endsWith('/config')) return response(logConfig(logRow('member_join', '777'), logRow('member_leave', '888')));
    return response([{ ...pending, state: 'succeeded', outcome: 'log_channel_set' }]);
  }, { config: logConfig(logRow(), logRow('member_leave', '444')), queued: [pending] });
  const queuedBadge = () => h.elements.find(n => n.localName === 'span' && n.textContent === 'queued');
  h.app.state.tab = 'logchannels';
  h.app.renderTab();
  await settle();
  assert.ok(queuedBadge(), 'the admitted row starts queued');
  await typeValue(logBox(h, 'Destination channel', 1), '555');
  await h.app.reconcileQueuedLogChannel(pending);
  await settle();
  assert.equal(logBox(h, 'Destination channel', 1).value, '555');
  assert.equal(h.app.isDirty(), true);
  assert.equal(queuedBadge(), undefined);
  assert.equal(nameReads, 1, 'one name read serves every card and later repaints');
  await clickContent(h, 'Refresh configuration');
  assert.equal(nameReads, 2, 'a refresh also reads new channel names');
  assert.deepEqual([logBox(h, 'Destination channel', 1).value, h.app.isDirty()], ['555', true]);
  assert.deepEqual([...h.document.querySelectorAll('.sf-log-nav-dest')].map(textOf), ['2/2 set', '777', '888']);
});

test('a member search kept across Refresh configuration runs again', async () => {
  const { h } = logPage(url => {
    if (/names$/.test(url)) return response({});
    return response(url.includes('/members?') ? { members: [{ user_id: '7', display_name: 'Helper' }] } : ignoreConfig());
  }, { config: ignoreConfig() });
  h.app.state.tab = 'logchannels';
  h.app.renderTab();
  await settle();
  const ignores = logCard(h).querySelector('details');
  ignores.open = true;
  await fire(ignores, 'toggle');
  await typeValue(logBox(h, 'Ignored members and bots'), 'help');
  await clickContent(h, 'Refresh configuration');
  assert.equal(logCard(h).querySelector('details').open, true, 'unsaved ignores stay in view');
  await settleMemberSearch(h);
  await settle();
  assert.equal(textOf(logCard(h).querySelector('ul.picker-results')), 'Helper7');
});

test('failed authoritative log read stays unresolved for retry', async () => {
  const pending = queuedLogChannel();
  const { h, row } = logPage(url => {
    if (isReceiptRead(url)) return response([{ ...pending, state: 'failed', outcome: 'invalid_channel' }]);
    throw new Error('temporary mapping read failure');
  }, { queued: [pending] });
  await h.app.reconcileQueuedLogChannel(pending);
  assert.deepEqual([row().effective, row().pending_action.id, row().pending_action.state], ['222', 'log-job', 'failed']);
});

for (const asyncRoot of [false, true]) test(`terminal request-key replay restores authoritative mapping (async React: ${asyncRoot})`, async () => {
  const { h, row } = logPage((url, options) => {
    if (/names$/.test(url)) return response({});
    if (options.method === 'PUT') return response({ ...queuedLogChannel(), state: 'failed', outcome: 'invalid_channel' });
    assert.ok(!isReceiptRead(url), 'terminal acknowledgment must not be rediscovered');
    return response(logRow());
  }, { asyncRoot });
  h.app.state.tab = 'logchannels';
  h.app.renderTab();
  await settle();
  await typeValue(logBox(h, 'Destination channel'), '222');
  await clickContent(h, 'Set');
  assert.deepEqual([h.app.isDirty(), row().effective, row().pending_action], [false, '111', null]);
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

test('an older terminal log receipt cannot roll back its queued replacement', async () => {
  const first = queuedLogChannel('first'), second = queuedLogChannel('second', '333');
  const superseded = { ...first, state: 'cancelled', outcome: 'superseded_by_newer_request' };
  const { h, row } = logPage(() => response([superseded, second]), { queued: [first, second, superseded] });
  assert.deepEqual([row().effective, row().pending_action.id], ['333', 'second']);
  await h.app.reconcileQueuedLogChannel(first);
  assert.deepEqual([row().effective, row().pending_action.id, row().pending_action.previous.effective], ['333', 'second', '111']);
});

test('known terminal log results are not labeled queued while mapping reconciliation retries', async () => {
  const terminal = { ...queuedLogChannel(), state: 'failed', outcome: 'invalid_channel' };
  const { h, row } = logPage(url => {
    assert.ok(!isReceiptRead(url), url);
    throw new Error('temporary mapping read failure');
  }, { queued: [terminal] });
  const badge = () => h.elements.find(n => n.localName === 'span' && n.classList.contains('badge')).textContent;
  h.app.state.tab = 'logchannels';
  h.app.renderTab();
  assert.equal(badge(), 'failed');
  await h.app.reconcileQueuedLogChannel(terminal);
  assert.equal(row().pending_action.state, 'failed');
  assert.equal(badge(), 'failed');
});

// --- Drafts across failed reads and membership changes ---

const templateFields = h => h.document.querySelectorAll('textarea');

async function templateDraft(draft) {
  let fail = true, membership = 'original';
  const config = () => ({ enrollment_id: membership, templates: [
    { event: 'join', name: 'Join', effective: 'Saved join', global: 'Saved join' },
    { event: 'leave', name: 'Leave', effective: 'Saved leave', global: 'Saved leave' },
  ] });
  const h = harness(async url => {
    if (url.endsWith('/config') && fail) throw new Error('offline');
    return response(url.endsWith('/config') ? config() : {});
  });
  h.app.state.config = config();
  h.app.state.tab = 'templates';
  h.app.renderTab();
  await typeValue(templateFields(h)[1], draft);
  assert.equal(h.app.isDirty(), true);
  return { ...h, recover(next = 'original') { fail = false; membership = next; } };
}

for (const [next, value] of [['original', 'Unsaved leave'], ['replacement', 'Saved leave']]) {
  test(`an unrelated draft survives failed Retries only within its bot membership (${next})`, async () => {
    const h = await templateDraft('Unsaved leave');
    const content = () => h.document.querySelector('#content').textContent;
    await clickContent(h, 'Save');
    assert.match(content(), /Configuration unavailable/);
    assert.equal(h.app.isDirty(), true);
    await clickContent(h, 'Retry');
    assert.match(content(), /Configuration unavailable/);
    h.recover(next);
    await clickContent(h, 'Retry');
    assert.equal(templateFields(h)[1].value, value);
    assert.equal(h.app.isDirty(), next === 'original');
  });
}

test('confirmed navigation clears pending drafts and prevents later replay', async () => {
  const h = await templateDraft('Unsaved leave');
  await clickContent(h, 'Save');
  h.app.navigate('templates');
  await settle();
  h.recover();
  await h.app.loadConfig();
  h.app.navigate('templates');
  assert.equal(templateFields(h)[1].value, 'Saved leave');
  assert.equal(h.app.isDirty(), false);
});

test('configuration reload discards live template drafts for a replacement membership', async () => {
  const h = await templateDraft('Old draft');
  h.recover('replacement');
  assert.equal(await h.app.loadConfig(), true);
  await settle();
  assert.equal(h.app.state.config.enrollment_id, 'replacement');
  assert.equal(h.app.isDirty(), false);
  assert.equal(templateFields(h)[1].value, 'Saved leave');
  assert.match(h.toast().textContent, /Bot membership changed/);
});

test('an async action cannot restore drafts into a replacement membership', async () => {
  const h = await templateDraft('Old draft');
  await h.app.handleEvent(async () => {
    h.app.state.config = { ...h.app.state.config, enrollment_id: 'replacement' };
    h.app.renderTab();
  }, {});
  await settle();
  assert.equal(templateFields(h)[1].value, 'Saved leave');
  assert.equal(h.app.isDirty(), false);
});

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

for (const kind of ['rule', 'command']) for (const action of ['add', 'remove']) {
  test(`${kind} structural ${action} marks the editor dirty`, async () => {
    const { app, elements } = harness();
    await (kind === 'rule' ? app.editRule(editorRule('flood', 'Flood')) : app.editCommand(null));
    assert.equal(app.isDirty(), false, 'opening the editor does not modify it');
    const panel = elements.find(n => n.classList.contains('sf-modal-shell'));
    assert.ok(panel?.closest('.mantine-Modal-content[role=dialog]'), 'the editor is placed inside the accessible dialog');
    await fire(elements.find(n => n.localName === 'button' && (action === 'add'
      ? /^\+ add (step|action)$/.test(n.textContent)
      : /^Remove (action|step) 1$/.test(n.getAttribute('aria-label')))), 'click');
    assert.equal(app.isDirty(), true);
  });
}

test('all six modal dialogs use Mantine Modal parts, sizes, and close/dirty-leave semantics', async () => {
  const confirms = [];
  let allowLeave = false;
  const caseId = 'a'.repeat(32);
  const summary = { action: 'ban', outcome: 'succeeded', subject_id: '10', actor_id: '20', occurred_at_ms: AS_OF };
  const routes = [
    ['/server-names', { roles: [{ id: '22', name: 'Trap' }], channels: [] }],
    ['/cases', { cases: [caseId], names: {}, summaries: { [caseId]: summary } }],
    [`/cases/${caseId}/history`, { history: [], names: {} }],
    [`/cases/${caseId}/evidence`, { evidence: [] }],
    [`/cases/${caseId}`, { id: caseId, case: { ...summary, reason: 'Test' }, can_delete: true, names: {} }],
    ['/bans', { bans: [], names: {} }],
  ];
  const h = harness(async url => {
    const { pathname } = new URL(url, 'https://ui.example.test');
    return response(routes.find(([suffix]) => pathname.endsWith(suffix))?.[1] ?? EMPTY_CONFIG);
  }, new Map(), new Map(), message => { confirms.push(message); return allowLeave; });
  h.app.state.config = { ...EMPTY_CONFIG, enrollment_id: 'membership', templates: [] };

  const openDialog = () => h.document.querySelector('.mantine-Modal-content');
  const verifyModal = (expectedTitle, expectedSize, closeLabel = 'Close') => {
    const dialog = openDialog();
    assert.ok(dialog, `${expectedTitle}: dialog mounted`);
    assert.equal(dialog.getAttribute('role'), 'dialog');
    assert.equal(dialog.getAttribute('aria-modal'), 'true');
    assert.equal(dialog.closest('.mantine-Modal-root').style.getPropertyValue('--modal-size'), expectedSize, `${expectedTitle}: size`);
    for (const part of ['.mantine-Modal-header', '.mantine-Modal-title', '.mantine-Modal-close', '.sf-modal-body', '.sf-modal-footer']) {
      assert.ok(dialog.querySelector(part), `${expectedTitle}: renders ${part}`);
    }
    const title = dialog.querySelector('.mantine-Modal-title');
    assert.deepEqual([title.localName, title.textContent], ['h2', expectedTitle]);
    assert.equal(dialog.getAttribute('aria-labelledby'), title.id, `${expectedTitle}: aria-labelledby links Modal.Title`);
    assert.equal(dialog.getAttribute('aria-describedby'), null, `${expectedTitle}: structured body is not wired as aria-describedby`);
    const closeBtn = dialog.querySelector('.mantine-Modal-close');
    assert.equal(closeBtn.getAttribute('aria-label'), closeLabel);
    assert.equal(dialog.querySelector('.modal-box, .modal-action, .modal-overlay'), null, `${expectedTitle}: no retired daisy modal classes`);
    assert.equal(dialog.classList.contains('modal-overlay'), false);
    return { dialog, close: () => fire(closeBtn, 'click'), escape: () => fire(dialog, 'keydown', { key: 'Escape' }) };
  };
  const leaveDirty = async (label, leave) => {
    h.app.markDirty();
    allowLeave = false;
    const before = confirms.length;
    await leave();
    assert.ok(openDialog(), `dirty ${label} stays open when leave is declined`);
    assert.equal(confirms.length, before + 1);
    allowLeave = true;
    await leave();
    assert.equal(openDialog(), null, `dirty ${label} closes when leave is confirmed`);
  };
  const closeClean = async (...expected) => {
    await verifyModal(...expected).close();
    assert.equal(openDialog(), null, `clean ${expected[0]} closes on CloseButton`);
  };

  // 1. RuleEditor: clean close via Modal.CloseButton and dirty close prompt.
  await h.app.editRule(editorRule('flood', 'Flood'));
  await closeClean('Edit rule: Flood', '56rem');
  assert.equal(confirms.length, 0, 'a clean close never prompts');
  await h.app.editRule(editorRule('flood', 'Flood'));
  await leaveDirty('RuleEditor', verifyModal('Edit rule: Flood', '56rem').close);

  // 2. CustomRuleEditor: Escape respects dirty-leave and closes clean dialog.
  await h.app.editRule(editorRule('custom:0123456789abcdef', 'Custom spam', {
    name: 'Custom spam', dry_run: true, params: { kind: 'pattern', pattern: 'x' }, actions: [{ at: 1, action: 'delete' }],
  }));
  const custom = verifyModal('Edit custom rule: Custom spam', '56rem');
  assert.ok(custom.dialog.querySelector('[data-autofocus="true"]'), 'FocusTrap.InitialFocus is mounted inside Modal.Content');
  await leaveDirty('CustomRuleEditor on Escape', custom.escape);

  // 3. OnboardingTrapEditor.
  await h.app.editRule(editorRule('onboarding_bot_trap', 'Onboarding bot trap', {
    enabled: false, dry_run: true, params: { role_id: null, join_window_minutes: 30, cleanup_window_minutes: 0 },
    actions: [{ at: 1, action: 'kick', reason: 'Trap' }],
  }));
  await closeClean('Onboarding bot trap', '56rem');

  // 4. CommandEditor.
  await h.app.editCommand(null);
  await closeClean('New custom command', '56rem');

  // 5. CaseView (60rem, Close case label).
  await fire(iconAction(await casesView(h), `Open case ${caseId}`), 'click');
  await settle();
  await closeClean(`Case ${caseId.slice(0, 8)}`, '60rem', 'Close case');

  // 6. BanDialog (34rem).
  await clickButton(await bansView(h), 'Ban user');
  await closeClean('Ban a user', '34rem');
});

// --- Rule and command saves ---

const methods = h => h.calls.map(c => c.method);
const disableAndSave = async h => { await setChecked(h.enabled, false); await fire(h.save, 'click'); };

test('recovered global rule save preserves a newer guild override without another mutation', async () => {
  const h = await ruleSaveHarness({ override: true });
  h.failures.lost = true;
  await disableAndSave(h);
  assert.equal(h.modal.isConnected, true);
  h.replaceOverride({ ...h.snapshot().rules[0].global, enabled: true, name: 'newer override' });
  await fire(h.save, 'click');
  assert.deepEqual(methods(h), ['PUT', 'PUT', 'POST']);
  assert.equal(h.calls[1].headers['x-jmodguard-save-lookup'], '1');
  assert.equal(h.calls[1].headers['x-jmodguard-save'], h.calls[0].headers['x-jmodguard-save']);
  assert.equal(h.app.state.config.rules[0].guild_override.name, 'newer override');
  assert.equal(h.app.state.config.rules[0].effective.enabled, true);
  assert.equal(h.app.isBusy(), false);
});

test('recovered global rule save with failed reconciliation stays unavailable through Retry', async () => {
  const h = await ruleSaveHarness();
  h.failures.lost = h.failures.refresh = true;
  await disableAndSave(h);
  await fire(h.save, 'click');
  assert.deepEqual(methods(h), ['PUT', 'PUT', 'POST']);
  assert.equal(h.app.state.config, null);
  assert.match(textOf(h.content), /Configuration unavailable/);
  assert.equal(h.app.isBusy(), false);
  h.failures.refresh = false;
  const retry = button(h.content, 'Retry');
  assertAccessible(retry);
  await fire(retry, 'click');
  assert.equal(h.app.state.config.rules[0].effective.enabled, false);
  assert.deepEqual(methods(h), ['PUT', 'PUT', 'POST', 'POST']);
});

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

// `enabled` lists the saved global, guild override and effective values.
for (const [label, options, sent, enabled] of [
  ['global rule save acknowledges both atomic effects without a config reload', { override: true }, ['PUT'], [false, null, false]],
  ['rule save without config_patch reloads authoritative configuration', { scope: 'guild', legacyAck: true }, ['PUT', 'POST'], [true, false, false]],
  ['guild-only rule save does not run global override cleanup', { scope: 'guild' }, ['PUT'], [true, false, false]],
]) test(`a ${label}`, async () => {
  const h = await ruleSaveHarness(options);
  await disableAndSave(h);
  assert.deepEqual(methods(h), sent);
  const { scope, clear_guild_override: clear } = h.calls[0].body;
  assert.deepEqual([scope, clear], options.scope === 'guild' ? ['guild', false] : ['global', true]);
  if (options.legacyAck) assert.ok(h.calls[1].url.endsWith('/config'));
  const [rule] = h.app.state.config.rules;
  assert.deepEqual([rule.global.enabled, rule.guild_override && rule.guild_override.enabled, rule.effective.enabled], enabled);
  assert.equal(h.modal.isConnected, false);
  assert.equal(h.toast().textContent, 'Rule saved');
});

test('a refused command save retains its checkbox value for the next save', async () => {
  const { h, writes } = commandEditorHarness({ refuse: 1 });
  const modal = await h.app.editCommand(null);
  await typeValue(findNode(modal, n => n.getAttribute('placeholder') === 'command name'), 'hello');
  await setChecked(modal.querySelector('input[type="checkbox"]'), false);
  await clickButton(modal, 'Save');
  assert.deepEqual([modal.isConnected, h.app.isBusy()], [true, false]);
  await clickButton(modal, 'Save');
  assert.deepEqual(writes.map(({ body }) => body.data.enabled), [false, false]);
  assert.equal(modal.isConnected, false);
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

test('retrieved save refreshes configuration instead of appending its old patch again', async () => {
  const first = identityPage(lostResponse);
  await assert.rejects(submitSave(first, { words: 'once', scope: 'guild', note: null }));
  const saved = word(7, 'once');
  const { configReads, saves, ids } = await badwordsPage(
    () => response({ ok: true, id: 7, config_patch: { kind: 'badword', operation: 'add', value: saved } }),
    { session: first.session, loaded: [saved], current: [saved] },
  );
  assert.deepEqual(lookups(saves), ['1']);
  assert.equal(configReads(), 1, 'a historical acknowledgement must refresh the current configuration');
  assert.deepEqual(ids(), [7]);
});

test('retrieved pre-apply expiry settles the save identity but uncertain failures retain it', async () => {
  const h = identityPage(number => {
    if (number === 1) return lostResponse();
    return number === 2 ? errResponse(409, { code: 'save_expired', error: 'Save expired before it was applied.' }) : response({ ok: true, id: 9 });
  });
  await assert.rejects(submitSave(h), /lost response/);
  assert.equal(h.session.size, 1);
  await assert.rejects(submitSave(h), /expired/);
  assert.equal(h.session.size, 0, 'the definitive non-applied result settles the identity');
  await submitSave(h);
  assert.deepEqual(lookups(h.calls), ['0', '1', '0']);
  const [original, lookup, fresh] = saveIds(h.calls);
  assert.equal(original, lookup);
  assert.notEqual(lookup, fresh);
});

test('an unclassified save failure retains identity even when its message says expired', async () => {
  const h = identityPage(() => errResponse(400, { error: 'request expired' }), { enrollment: null });
  await assert.rejects(submitSave(h), /expired/);
  await assert.rejects(submitSave(h), /expired/);
  assert.equal(h.session.size, 1);
  assert.deepEqual(lookups(h.calls), ['0', '1']);
  const [original, retry] = saveIds(h.calls);
  assert.equal(original, retry);
});

for (const [status, code] of [[410, 'action_request_expired'], [400, 'action_request_invalid'], [409, 'action_enrollment_changed']]) {
  test(`${code} recovery clears only after explicit acknowledgment`, async () => {
    const h = identityPage(() => errResponse(status, { error: 'rejected', code }));
    await assert.rejects(submitAction(h), /Saved request cleared/);
    assert.deepEqual([h.calls.length, h.session.size], [1, 0]);
  });
}

test('invalid action acknowledgments retain request identity', async () => {
  for (const job of [{}, ...['enrollment_id', 'guild_id', 'actor_id'].map(field => ({ ...queuedAction(), [field]: 'other' }))]) {
    const h = identityPage(() => response(job));
    await assert.rejects(submitAction(h), /acknowledgment was invalid/);
    assert.equal(h.session.size, 1);
  }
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

test('scoped reads send the loaded membership without rebinding global, foreign or unloaded scopes', async () => {
  const { app, calls } = identityPage(() => response({}), { enrollment: 'page-membership' });
  const scoped = [
    'events?event=member_ban&user=123', 'bans?limit=100', 'stats', 'cases', 'cases/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'case-delete-roles',
    'members?q=test-member-1', 'members/10002/history', 'member-sync',
    'rules/spam?probe=1', 'badwords', 'commands', 'commands/test', 'templates', 'templates/message_edit', 'logchannels', 'logchannels/message_edit',
  ];
  for (const route of scoped) {
    await app.api(`/api/guilds/${GUILD}/${route}`);
    assert.equal(enrollmentOf(calls.at(-1)), 'page-membership', route);
  }
  const unscoped = [`${OTHER_GUILD}/stats`, `${OTHER_GUILD}/commands`, '0/commands'];
  for (const route of unscoped) {
    await app.api(`/api/guilds/${route}`);
    assert.equal(enrollmentOf(calls.at(-1)), undefined, route);
  }
  app.state.config = null;
  for (const route of ['stats', 'commands']) {
    await app.api(`/api/guilds/${GUILD}/${route}`);
    assert.equal(enrollmentOf(calls.at(-1)), undefined, `${route} without a loaded page`);
  }
  assert.equal(calls.length, scoped.length + unscoped.length + 2, 'reads must not silently load a new membership');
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

for (const [id, params, fields, expected] of [
  ['mention_spam', { window_secs: 10, max_mentions_in_window: 5, max_everyone_mentions: 0 },
    [['Window (seconds)', '12'], ['Maximum mentions in window', '7']], { window_secs: 12, max_mentions_in_window: 7 }],
  ['new_member_url', { grace_secs: 120 }, [['Seconds after joining', '180']], { grace_secs: 180 }],
  ['badword', { legacy_setting: true }, [], { legacy_setting: true }],
  ['invite', { allowlist_codes: ['Old-Code'], allowlist_guilds: ['9007199254740993'] },
    [[INVITE_CODES, ' New-Code, second-code, , ']], { allowlist_codes: ['New-Code', 'second-code'] }],
  ['velocity', { window_secs: 10, max_messages: 8 },
    [['Window (seconds)', '15'], [MAX_MESSAGES, '1023']], { window_secs: 15, max_messages: 1023 }],
  ['account_age', { min_age_days: 3 }, [['Minimum account age (days)', '5']], { min_age_days: 5 }],
]) test(`built-in ${id} saves typed detection fields without a JSON editor`, async () => {
  const kept = {
    actions: [{ at: 1, action: 'warn', duration_minutes: 0, delete_days: 0, reason: 'Keep reason' }], skip_moderators: true,
    whitelist_roles: ['9007199254740993'], whitelist_channels: ['9007199254740995'],
    whitelist_users: ['9007199254740997'], include_channels: ['9007199254740999'],
  };
  const { h, modal, calls, field, type, save } = await ruleEditor(id, params, { effective: structuredClone(kept) });
  assert.doesNotMatch(textOf(modal), /Parameters \(JSON\)/);
  assert.equal(modal.querySelector('textarea'), null);
  assert.ok(modal.querySelector('.escalation-step'), 'escalation rules show strike rows');
  for (const [label, value] of fields) {
    assert.equal(field(label).type, id === 'invite' ? 'text' : 'number');
    if (label === MAX_MESSAGES) {
      assert.equal(field(label).max, '1023');
      await type(label, '1024');
      await save();
      assert.equal(calls.length, 0, 'oversized count must not reach the API');
      assert.match(textOf(h.document.body), /Maximum messages in window must be 0–1023/);
    }
    await type(label, value);
  }
  await setChecked(field('Enabled'), false);
  await setChecked(field('Dry-run (log only)'), false);
  await save();
  assert.equal(calls.length, 1);
  const [{ url, scope, data, replace_velocity_limit: replaced }] = calls;
  assert.deepEqual([url, scope, replaced], [`/api/guilds/${GUILD}/rules/${id}`, 'guild', id === 'velocity' ? true : undefined]);
  assert.deepEqual(data, { ...kept, params: expected, enabled: false, dry_run: false });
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

for (const [params, expected] of [
  [{ allowlist_guilds: ['9007199254740993'] }, []], [{ allowlist_codes: [] }, []],
  [{ allowlist_codes: 'broken' }, []], [{ allowlist_codes: true }, []], [{ allowlist_codes: { code: 'object' } }, []],
  [{ allowlist_codes: ['keep', 123, null, false, {}, ['nested'], 'second'] }, ['keep', 'second']],
]) test(`invite editor recovers its code list from ${JSON.stringify(params)}`, async () => {
  const { calls, field, save } = await ruleEditor('invite', params);
  assert.equal(field(INVITE_CODES).value, expected.join(', '), 'legacy guild IDs must never become invite codes');
  await save();
  assert.deepEqual(calls[0].data.params, { allowlist_codes: expected });
});

for (const id of ['mention_spam', 'velocity']) for (const [invalid, endpoint] of [['0', '1'], ['601', '600']]) {
  test(`built-in ${id} window rejects ${invalid} and accepts ${endpoint}`, async () => {
    const { h, calls, field, type, save } = await ruleEditor(id, {});
    assert.deepEqual([field('Window (seconds)').min, field('Window (seconds)').max], ['1', '600']);
    await type('Window (seconds)', invalid);
    await save();
    assert.equal(calls.length, 0, 'an invalid window must not reach the API');
    assert.match(textOf(h.document.body), /Window must be 1–600 seconds/);
    await type('Window (seconds)', endpoint);
    await save();
    assert.deepEqual(calls.map(({ data }) => data.params.window_secs), [Number(endpoint)]);
  });
}

test('built-in numeric detection fields reject empty, negative and fractional values', async () => {
  const label = 'Minimum account age (days)';
  const { calls, field, type, save } = await ruleEditor('account_age', {});
  assert.equal(field(label).value, '3', 'missing keys use the bot default');
  for (const value of ['', '-1', '1.5', '9007199254740992']) {
    await type(label, value);
    await save();
    assert.equal(calls.length, 0, `invalid numeric value ${value} must not be sent`);
  }
  await type(label, '0');
  await save();
  assert.deepEqual(calls[0].data.params, { min_age_days: 0 });
});

test('image rule UI can save test mode or delete-and-ban', async () => {
  const image = effective => editorRule('attachment_flood', 'Images', effective);
  const cardText = effective => textOf(h.app.ruleCard(image(effective)));
  const dryRun = modal => findNode(findNode(modal, n => n.localName === 'label' && textOf(n).includes('Dry-run (log only)')), n => n.localName === 'input');
  const outcome = ({ data }) => [data.dry_run, data.params.mode, data.actions.map(a => a.action)];
  const legacy = { params: { min_channels: 2, min_attachments: 2, window_secs: 60, min_messages: 2 }, actions: [{ at: 1, action: 'ban' }], dry_run: false };
  const { h, modal, calls, save } = await ruleEditor('attachment_flood', legacy.params, { effective: legacy });
  assert.match(cardText(legacy), /inactive/);
  assert.equal(modal.querySelector('.escalation-step'), null, 'no strike ladder');
  assert.equal(dryRun(modal).checked, true);
  await save();
  assert.equal(calls.length, 1);
  assert.deepEqual(outcome(calls[0]), [true, 'exact_image_test', ['log']]);
  assert.deepEqual(calls[0].data.params, { mode: 'exact_image_test', min_channels: 2, min_attachments: 2, window_secs: 60 });
  assert.equal(h.app.spamConfigured('attachment_flood', calls[0].data), true);
  assert.match(cardText(calls[0].data), /dry-run/);
  assert.doesNotMatch(cardText(calls[0].data), /log-only test/);
  calls[0].data.params.min_channels = 1;
  assert.equal(h.app.spamConfigured('attachment_flood', calls[0].data), false);

  const punish = await h.app.editRule(image({
    dry_run: true, params: { mode: 'exact_image_test', min_channels: 3, min_attachments: 2, window_secs: 60 }, actions: [{ action: 'log' }],
  }));
  dryRun(punish).checked = false;
  await clickButton(punish, 'Save');
  assert.deepEqual(outcome(calls.at(-1)), [false, 'exact_image', ['delete', 'ban']]);

  const back = await h.app.editRule(image(calls.at(-1).data));
  assert.equal(dryRun(back).checked, false);
  dryRun(back).checked = true;
  await clickButton(back, 'Save');
  assert.equal(calls.length, 3);
  assert.deepEqual(outcome(calls.at(-1)), [true, 'exact_image_test', ['log']]);
});
