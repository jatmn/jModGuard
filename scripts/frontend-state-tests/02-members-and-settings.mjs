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
  caseDialog,
  casesView,
  chooseOption,
  configuredDashboard,
  flushMembers,
  iconAction,
  memberLabelled,
  memberView,
  queuedAction,
  ruleSaveHarness,
  runMemberPoll,
  settingsHarness,
  visibility,
} from './shared.mjs';
import fs from 'node:fs';

function memberTimers() {
  const active = new Map();
  let next = 0;
  return { active, setTimeout(fn, delay) { const id = ++next; active.set(id, { fn, delay }); return id; }, clearTimeout(id) { active.delete(id); } };
}

const memberImport = (panel) => findNode(panel, n => n.getAttribute?.('aria-label') === 'Member import status');

const memberImportStatus = (panel) => findNode(memberImport(panel), n => n.getAttribute?.('role') === 'status');

const memberCoverage = (panel) => findNode(panel, n => n.id === 'member-coverage-notice');

for (const completed of [false, true]) test(`Members reads status after success before releasing controls (${completed ? 'already completed' : 'pause applied'})`, async () => {
  const requests = [];
  const timers = memberTimers();
  const h = harness((url, opts) => new Promise(resolve => requests.push({ url, opts, resolve })), new Map(), new Map(), undefined, timers);
  const panel = memberView(h);
  const syncReads = () => requests.filter(r => r.url.endsWith('/member-sync'));
  syncReads()[0].resolve(response({ run_id: 'run', status: 'running', phase: 'members', progress_revision: 10 }));
  requests.find(r => r.url.includes('/members?')).resolve(response({ members: [] }));
  await flushMembers();
  const click = fire(findNode(panel, n => n.localName === 'button' && n.textContent === 'Pause'), 'click', {});
  requests.find(r => r.url.endsWith('/member-sync/actions')).resolve(response(queuedAction('pending')));
  await click;
  // This primary read began before the worker completed; its old status is legitimate.
  syncReads()[1].resolve(response({ run_id: 'run', status: 'running', phase: 'members', progress_revision: 10 }));
  await flushMembers();
  requests.find(r => r.url === `/api/guilds/${h.app.state.guildId}/actions`).resolve(response([{ ...queuedAction('succeeded'), outcome: completed ? 'member_sync_already_completed' : 'member_sync_updated' }]));
  await flushMembers();
  assert.equal(syncReads().length, 3, 'success must issue a fresh status request');
  assert.match(textOf(panel), /Waiting for the import status to reflect it/);
  assert.equal(findNode(panel, n => n.localName === 'button' && n.textContent === 'Pause').disabled, true);
  assert.equal([...timers.active.values()].filter(t => t.delay === 10000).length, 0, 'the causal status read is already in flight; no parallel poll');
  // A completed-import no-op succeeds without incrementing progress_revision.
  syncReads()[2].resolve(response({ run_id: 'run', status: completed ? 'complete' : 'paused', phase: completed ? 'complete' : 'members', progress_revision: completed ? 10 : 11 }));
  await flushMembers();
  assert.doesNotMatch(textOf(panel), /Waiting for the import status to reflect it/);
  assert.equal(textOf(memberImportStatus(panel)), completed ? 'Initial member import complete' : 'PausedInitial member import · Stage: Members');
  assert.equal([...timers.active.values()].filter(t => t.delay === 10000).length, 0);
  for (const request of requests) assert.equal(request.opts.headers['x-jmodguard-enrollment'], 'membership');
});

for (const code of ['member_sync_missing_job', 'member_sync_invalid_operation']) test(`Members shows ${code} inline and refreshes rejected controls`, async () => {
  const calls = [];
  const message = code === 'member_sync_missing_job' ? 'Import job is unavailable.' : 'This control is no longer available.';
  const h = harness(async (url, opts) => {
    calls.push({ url, opts });
    if (url.endsWith('/member-sync/actions')) return { ok: false, status: 409, headers: { get: () => null }, text: async () => JSON.stringify({ code, error: message }) };
    if (url.endsWith('/member-sync')) return response(calls.some(c => c.url.endsWith('/member-sync/actions'))
      ? { run_id: code === 'member_sync_missing_job' ? null : 'run', status: code === 'member_sync_missing_job' ? 'needs_attention' : 'paused' }
      : { run_id: 'run', status: 'running', phase: 'members' });
    return response({ members: [] });
  });
  const panel = memberView(h);
  await flushMembers();
  await fire(findNode(panel, n => n.localName === 'button' && n.textContent === 'Pause'), 'click', {});
  await flushMembers();
  assert.ok(textOf(panel).includes(message), `expected panel text to include: ${message}`);
  assert.equal(findNode(panel, n => n.localName === 'button' && n.textContent === 'Pause'), null, 'the refreshed state no longer offers Pause');
  assert.equal(calls.filter(c => c.url.endsWith('/member-sync')).length, 2);
  assert.equal(calls.filter(c => c.url.endsWith('/member-sync/actions')).length, 1);
  assert.equal(h.session.size, 1, 'denial must preserve the submitted request identity');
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
  const originalGuild = h.app.state.guildId;
  await flushMembers();
  await fire(findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === 'View history'), 'click', {});
  await flushMembers();
  const jump = findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === `Open case ${CASE_ID}`);
  if (route === 'late callback') h.app.state.guildId = h.app.state.guilds[1].id;
  if (route === 'cancelled navigation') h.app.markDirty();
  await fire(jump, 'click', {});
  await flushMembers();
  if (route === 'same guild') {
    assert.ok(calls.includes(`/api/guilds/${originalGuild}/cases/${CASE_ID}`));
    assert.equal(h.app.state.tab, 'cases');
    assert.ok(h.document.querySelector('.case-view'), 'the handoff opens the case file dialog');
    assert.equal(new URLSearchParams(h.location.search).get('case'), CASE_ID, 'the opened case has a shareable URL');
    await fire(iconAction(caseDialog(h), 'Close case'), 'click');
    await fire(h.document.querySelector('#content thead button'), 'click');
    const linked = new URLSearchParams(h.location.search);
    assert.equal(linked.get('list'), 'cases');
    assert.equal(linked.get('guild'), originalGuild);
    assert.equal(linked.get('sort'), 'case');
    assert.equal(linked.has('case'), false, 'sorting after dismissal keeps the list URL');
    h.app.navigate('members');
    assert.equal(new URLSearchParams(h.location.search).has('case'), false, 'the case link stays in Cases');
  } else {
    h.app.state.guildId = h.app.state.guilds[1].id;
    h.app.tabCases();
    await flushMembers();
    assert.equal(calls.filter(url => url.includes(`/cases/${CASE_ID}`)).length, 0, 'old case intent must not follow a changed/cancelled view');
  }
});

test('Members empty copy follows status completion without refetching the directory', async () => {
  const timers = memberTimers();
  const calls = [];
  let sync = { run_id: 'run', status: 'running', phase: 'members', progress_revision: 1 };
  const h = harness(async url => { calls.push(url); return response(url.endsWith('/member-sync') ? sync : { members: [] }); }, new Map(), new Map(), undefined, timers);
  const panel = memberView(h);
  await flushMembers();
  const membersBody = () => [...panel.querySelectorAll('tbody')].at(-1);
  assert.match(textOf(membersBody()), /Import may still be incomplete/);
  const [id, poll] = [...timers.active].find(([, timer]) => timer.delay === 10000);
  timers.active.delete(id);
  sync = { run_id: 'run', status: 'complete', phase: 'complete', progress_revision: 2 };
  h.advanceTime(poll.delay);
  await poll.fn();
  await settle();
  assert.equal(textOf(memberImportStatus(panel)), 'Initial member import complete');
  assert.equal(textOf(memberCoverage(panel)), 'Member list: up to date');
  assert.equal(textOf(membersBody()), 'No members match these filters.');
  assert.equal(calls.filter(url => url.includes('/members?')).length, 1);
});

test('Members uses saved identity, keeps large IDs exact and labels partial import', async () => {
  const calls = [];
  const h = harness(async (url, opts) => {
    calls.push({ url, opts });
    if (url.endsWith('/member-sync')) return response({ status: 'running', phase: 'members', run_id: 'one', progress_revision: 2, processed: 42, total_estimate: 100, percent: 42, as_of: 1790000000000 });
    return response({ members: [{ user_id: '9007199254740993', display_name: 'Test Member 1', username: 'test-member-1', is_current: true, is_banned: false, ever_banned: false, joined_at_ms: null }], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  assert.match(textOf(panel), /Test Member 1/);
  assert.match(textOf(panel), /9007199254740993/);
  assert.match(textOf(panel), /Member list: partial/);
  assert.match(textOf(memberCoverage(panel)), /^Member list: partial\b/);
  // The explanation is reachable from the keyboard, not only by hovering the label.
  const trigger = memberCoverage(panel).querySelector('button[aria-label="About partial results"]');
  assert.ok(trigger, 'expected an info button beside the partial badge');
  assert.equal(trigger.tagName, 'BUTTON');
  assert.notEqual(trigger.tabIndex, -1, 'keyboard focusable');
  assert.equal(trigger.getAttribute('aria-describedby'), null);
  const tip = await openTooltip(trigger);
  assert.equal(tip.textContent, 'Results stay partial until the import finishes. Older join or ban dates may be missing.');
  // Opening the explanation must not re-announce the status line.
  assert.equal(trigger.closest('[aria-live]')?.getAttribute('aria-live'), 'off');
  assert.match(textOf(panel), /Unknown/);
  assert.equal(calls.length, 2);
  assert(calls.every(call => call.opts.method === 'POST' && call.opts.headers['x-jmodguard-enrollment'] === 'member-enrollment'));
});

test('Members separates current ban reason from an unresolved Gateway action', async () => {
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) return response({ status: 'complete', phase: 'complete', progress_revision: 3, initial_completed_at: 1790000000000 });
    if (url.includes('/history')) return response({ entries: [{ kind: 'ban', occurred_at_ms: 1790000000000, source_kind: 'gateway_observation_unlinked', case_id: 'case-1' }], next_cursor: null });
    return response({ members: [{ user_id: '10002', display_name: 'Test Member 1', is_current: false, is_banned: true, ever_banned: true, current_ban_reason: 'Current rule' }], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  assert.match(textOf(panel), /Current reason: Current rule/);
  fire(findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === 'View history'), 'click');
  await settle();
  assert.match(textOf(panel), /Gateway observation; action time unconfirmed/);
  assert.match(textOf(panel), /Case case-1/);
});

test('Members renders a dated unresolved Discord audit entry, then its exact case link', async () => {
  let linked = false;
  const reason = '<img src=x onerror=alert(1)>';
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) return response({ status: 'complete', phase: 'complete', progress_revision: 3, initial_completed_at: 1790000000000 });
    if (url.includes('/history')) return response({ entries: [linked
      ? { kind: 'ban', occurred_at_ms: 1790000000000, source_kind: 'application_audit_linked', case_id: 'case-linked', observation_id: null, moderator_id: '42', reason, outcome: 'succeeded' }
      : { kind: 'ban', occurred_at_ms: 1790000000000, source_kind: 'discord_audit_unresolved', case_id: null, observation_id: '123456789012345678', moderator_id: '42', reason, outcome: 'succeeded' }], next_cursor: null });
    return response({ members: [{ user_id: '10002', display_name: 'Test Member 1', is_current: false, is_banned: false, ever_banned: true }], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  const historyButton = findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === 'View history');
  fire(historyButton, 'click');
  await settle();
  assert.match(textOf(panel), /Ban audit entry · /);
  assert.doesNotMatch(textOf(panel), /Ban audit entry · Unknown/);
  assert.match(textOf(panel), /Confirmed Discord audit action; local case association unresolved/);
  assert.match(textOf(panel), /Audit entry 123456789012345678/);
  assert.match(textOf(panel), /moderator 42/);
  assert.match(textOf(panel), /<img src=x onerror=alert\(1\)>/);
  assert.equal(findNode(panel, n => n.localName === 'button' && /^(Open case|Case )/.test(n.getAttribute('aria-label') || textOf(n))), null);
  assert.equal(findNode(panel, n => n.localName === 'img'), null, 'audit reason is text, not markup');

  linked = true;
  fire(historyButton, 'click');
  await settle();
  assert.doesNotMatch(textOf(panel), /local case association unresolved/);
  assert.doesNotMatch(textOf(panel), /Audit entry 123456789012345678/);
  assert.match(textOf(panel), /Bot action linked to Discord audit/);
  assert.match(textOf(panel), /Case case-linked/);
});

test('Members labels verified state changes with unknown event time and separate check time', async () => {
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) return response({ status: 'complete', phase: 'complete', progress_revision: 3, initial_completed_at: 1790000000000, reconciliation_needed: true, audit_recovery_status: 'waiting', audit_recovery_phase: 'unban', audit_recovery_processed: 3, audit_recovery_reason: 'rate_limited', audit_recovery_next_attempt_at: 1790000000000, audit_recovery_last_progress_at: 1789999990000 });
    if (url.includes('/history')) return response({ entries: [
      { kind: 'member_state_observation', occurred_at_ms: null, observed_at_ms: 1790000000000, source_kind: 'state_reconciliation', case_id: null },
      { kind: 'ban_absent_state_observation', occurred_at_ms: null, observed_at_ms: 1790000000000, source_kind: 'state_reconciliation', case_id: null },
      { kind: 'ban_present_state_observation', occurred_at_ms: null, observed_at_ms: 1790000000000, source_kind: 'state_reconciliation', case_id: null },
      { kind: 'membership_state_observation', occurred_at_ms: null, observed_at_ms: 1790000000000, source_kind: 'state_reconciliation', case_id: null },
    ], next_cursor: null });
    return response({ members: [{ user_id: '10002', display_name: 'Test Member 1', is_current: false, is_banned: false, ever_banned: true }], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  fire(findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === 'View history'), 'click');
  await settle();
  assert.match(textOf(panel), /Membership absence · Unknown/);
  assert.match(textOf(panel), /Membership state check · Unknown/);
  assert.match(textOf(panel), /Ban absent \(time unknown\) · Unknown/);
  assert.match(textOf(panel), /Ban present \(time unknown\) · Unknown/);
  assert.doesNotMatch(textOf(panel), /Ban present \(time unknown\) · \d{4}/);
  assert.match(textOf(panel), /Checked /);
  assert.match(textOf(panel), /Bounded audit recovery: Unban actions · waiting · 3 entries checked · rate_limited/);
  assert.match(textOf(panel), /Audit recovery next attempt:/);
  assert.match(textOf(panel), /Audit recovery last progressed:/);
  assert.doesNotMatch(textOf(panel), /Case /);
});

test('Members keeps polling audit-only recovery while visible and stops when it completes or hides', async () => {
  let statusReads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) {
      statusReads++;
      return response({ status: 'complete', phase: 'complete', progress_revision: 7, initial_completed_at: 1790000000000,
        audit_recovery_status: statusReads < 3 ? 'waiting' : 'complete', audit_recovery_phase: 'ban' });
    }
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  h.app.tabMembers();
  await settle();
  assert.equal(statusReads, 1);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 1);
  h.document.visibilityState = 'hidden';
  h.documentListeners.get('visibilitychange')();
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 0);
  h.document.visibilityState = 'visible';
  h.documentListeners.get('visibilitychange')();
  await settle();
  assert.equal(statusReads, 1, 'visibility must preserve the pending deadline');
  await runMemberPoll(h);
  assert.equal(statusReads, 2);
  await runMemberPoll(h, 20000);
  assert.equal(statusReads, 3);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 0);
});

test('Members follows a succeeded Resume receipt with a fresh primary status read', async () => {
  const guildId = '987654321098765432';
  const action = { id: 'sync-action-1', guild_id: guildId, actor_id: '123456789012345678', enrollment_id: 'member-enrollment', state: 'pending' };
  const statuses = [
    { status: 'paused', progress_revision: 5 },
    { status: 'paused', progress_revision: 5 },
    { status: 'queued', progress_revision: 6 },
    { status: 'complete', progress_revision: 7 },
  ];
  let statusReads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync/actions')) return response(action);
    if (url.endsWith('/member-sync')) return response({ phase: 'members', run_id: 'initial-1', initial_completed_at: null, ...statuses[statusReads++] });
    if (url.endsWith('/actions')) return response([action]);
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  assert.equal(statusReads, 1);
  await fire(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Resume'), 'click');
  await settle();
  assert.match(textOf(panel), /Resume requested · bot action pending/);
  assert.equal(statusReads, 2);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 1);
  action.state = 'succeeded';
  await runMemberPoll(h);
  assert.equal(statusReads, 4);
  assert.doesNotMatch(textOf(panel), /Resume requested/);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 0);
});

test('Members clears a Pause that lands after the import already completed', async () => {
  const guildId = '987654321098765432';
  const action = { id: 'sync-action-pause-late', guild_id: guildId, actor_id: '123456789012345678', enrollment_id: 'member-enrollment', state: 'pending' };
  let statusReads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync/actions')) return response(action);
    if (url.endsWith('/member-sync')) {
      statusReads++;
      return response(statusReads === 1
        ? { status: 'running', phase: 'members', run_id: 'initial-1', progress_revision: 4 }
        : { status: 'complete', phase: 'complete', run_id: 'initial-1', progress_revision: 4, initial_completed_at: 1790000000000 });
    }
    if (url.endsWith('/actions')) return response([{ ...action, outcome: 'member_sync_already_completed' }]);
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  await fire(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Pause'), 'click');
  await settle();
  assert.match(textOf(panel), /Pause requested/);
  action.state = 'succeeded';
  await runMemberPoll(h);
  assert.doesNotMatch(textOf(panel), /Pause requested/);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 0);
});

test('Members releases a reused successful Retry after reading current status', async () => {
  const guildId = '987654321098765432';
  const session = new Map();
  const receipt = { id: 'earlier-retry', guild_id: guildId, actor_id: '123456789012345678', enrollment_id: 'member-enrollment', state: 'succeeded' };
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync/actions')) return response(receipt);
    if (url.endsWith('/member-sync')) return response({ status: 'waiting', phase: 'members', run_id: 'initial-1', progress_revision: 8 });
    if (url.endsWith('/actions')) return response([receipt]);
    return response({ members: [], next_cursor: null });
  }, new Map(), session);
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const key = `${h.app.workspaceKey()}:action:POST:/api/guilds/${guildId}/member-sync/actions:{"operation":"retry"}`;
  session.set(key, JSON.stringify({ request_id: '1000_previous', enrollment_id: 'member-enrollment' }));
  const panel = h.app.tabMembers();
  await settle();
  const retry = findNode(panel, n => n.localName === 'button' && textOf(n) === 'Retry');
  assert(retry && !retry.disabled);
  await fire(retry, 'click');
  await settle();
  assert.doesNotMatch(textOf(panel), /Retry requested/);
  assert.equal(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Retry').disabled, false);
});

test('Members stops pending-control polling when the bot action fails', async () => {
  const action = { id: 'sync-action-failed', guild_id: '987654321098765432', actor_id: '123456789012345678', enrollment_id: 'member-enrollment' };
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync/actions')) return response({ ...action, state: 'pending' });
    if (url.endsWith('/member-sync')) return response({ status: 'paused', phase: 'members', run_id: 'initial-1', progress_revision: 5 });
    if (url.endsWith('/actions')) return response([{ ...action, state: 'failed' }]);
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  await fire(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Resume'), 'click');
  await settle();
  assert.match(textOf(panel), /resume action failed. Check Bot actions for details/);
  assert.doesNotMatch(textOf(panel), /Resume requested/);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 0);
});

test('Members retains an acknowledged control and retries after a status refresh error', async () => {
  let statusReads = 0;
  const action = { id: 'sync-action-delayed', guild_id: '987654321098765432', actor_id: '123456789012345678', enrollment_id: 'member-enrollment', state: 'pending' };
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync/actions')) return response(action);
    if (url.endsWith('/member-sync')) {
      statusReads++;
      if (statusReads > 1) throw new Error('temporary outage');
      return response({ status: 'paused', phase: 'members', run_id: 'initial-1', progress_revision: 5 });
    }
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  await fire(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Resume'), 'click');
  await settle();
  assert.match(textOf(panel), /Resume requested · bot action pending/);
  assert.match(textOf(panel), /Could not refresh import status/);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 1);
});

test('Members retries its first failed visible status read and renders the recovered status', async () => {
  let statusReads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) {
      statusReads++;
      if (statusReads === 1) throw new Error('temporary outage');
      return response({ status: 'complete', phase: 'complete', run_id: 'restored-run', progress_revision: 2,
        initial_completed_at: 1790000000000, processed: 12, total_estimate: 12, total_is_estimated: false, percent: 100 });
    }
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  assert.match(textOf(panel), /Could not load import status. Retrying shortly while visible/);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 1);
  await runMemberPoll(h);
  assert.equal(statusReads, 2);
  assert.match(textOf(panel), /12 records saved in this run/);
  assert.doesNotMatch(textOf(panel), /Could not load import status/);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 0);
});

for (const retryAfter of [null, '30']) {
  test(`Members retries a status 503 during audit backoff (Retry-After: ${retryAfter})`, async () => {
    const now = Date.UTC(2026, 10, 23, 12);
    const auditDelay = 3600000;
    const refreshAfter = 60000;
    const readRetryDelay = retryAfter ? 30000 : 10000;
    let reads = 0;
    const h = harness(async url => {
      if (!url.endsWith('/member-sync')) return response({ members: [] });
      reads++;
      if (reads === 2) return {
        ok: false, status: 503, headers: { get: name => name === 'retry-after' ? retryAfter : null },
        text: async () => JSON.stringify({ error: 'Member sync status temporarily unavailable' }),
      };
      return response({
        status: 'complete', phase: 'complete', progress_revision: 7,
        run_id: 'initial-1', run_kind: 'initial', initial_completed_at: now - 60000,
        coverage: 'uncertain', as_of: reads === 1 ? now : now + refreshAfter + readRetryDelay,
        reconciliation_needed: true, reconciliation_reason: 'bot restarted', gap_at: now, gap_auto_clear: true,
        automatic_reconcile_at: null, audit_recovery_status: 'needs_attention', audit_recovery_reason: 'permission_denied',
        audit_recovery_phase: 'ban', audit_recovery_next_attempt_at: now + auditDelay,
      });
    });
    h.app.state.tab = 'members';
    h.app.state.config = { enrollment_id: 'membership' };
    const panel = h.app.tabMembers();
    await settle();
    assert.equal(reads, 1);
    const hasPoll = delay => [...h.timers.values()].some(timer => timer.delay === delay);
    assert.ok(hasPoll(auditDelay));

    h.advanceTime(refreshAfter);
    await fire(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Refresh'), 'click');
    await settle();
    assert.equal(reads, 2);
    assert.match(textOf(panel), /Could not refresh import status/);
    await runMemberPoll(h, readRetryDelay);

    assert.equal(reads, 3);
    assert.doesNotMatch(textOf(panel), /Could not refresh import status/);
    assert.match(textOf(panel), /Member list may be out of date/);
    assert.ok(hasPoll(auditDelay - refreshAfter - readRetryDelay));
  });
}

test('Members accepts a later primary restore status but rejects an older in-flight response', async () => {
  let statusReads = 0;
  let resolveOldRequest;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) {
      statusReads++;
      if (statusReads === 2) return new Promise(resolve => { resolveOldRequest = resolve; });
      return response(statusReads === 1
        ? { status: 'complete', phase: 'complete', run_id: 'before-restore', progress_revision: 20, processed: 99 }
        : { status: 'complete', phase: 'complete', run_id: 'restored-run', progress_revision: 3, processed: 3,
            initial_completed_at: 1790000000000, reconciliation_needed: true });
    }
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  const refresh = findNode(panel, n => n.localName === 'button' && textOf(n) === 'Refresh');
  fire(refresh, 'click');
  fire(refresh, 'click');
  await settle();
  assert.equal(statusReads, 3);
  assert.match(textOf(panel), /3 records saved in this run/);
  assert.match(textOf(panel), /Member list may be out of date/);
  resolveOldRequest(response({ status: 'complete', phase: 'complete', run_id: 'before-restore', progress_revision: 21, processed: 777 }));
  await settle();
  assert.match(textOf(panel), /3 records saved in this run/);
  assert.doesNotMatch(textOf(panel), /777 records saved/);
});

test('Members explains a coverage gap and offers Reconcile inside the notice only when it is needed', async () => {
  const actions = [];
  const prompts = [];
  const reconcilePrompt = 'Request a full current-member and current-ban reconciliation from Discord? This can take a while.';
  let allowReconcile = false;
  let sync;
  const h = harness(async (url, init) => {
    if (url.endsWith('/member-sync/actions')) {
      actions.push({ url, method: init.method, operation: JSON.parse(init.body).operation });
      return response({
        id: 'action', state: 'pending', guild_id: h.app.state.guildId,
        actor_id: h.app.state.me.user.id, enrollment_id: 'member-enrollment',
      });
    }
    if (url.endsWith('/member-sync')) return response(sync);
    return response({ members: [], next_cursor: null });
  }, new Map(), new Map(), message => {
    prompts.push(message);
    return allowReconcile;
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const base = { status: 'complete', phase: 'complete', run_id: 'done', progress_revision: 3, initial_completed_at: 1790000000000,
    reconciliation_needed: true, gap_at: 1790000000000 };
  const reconcileButtons = (panel) => [...panel.querySelectorAll('button')].filter(n => textOf(n) === 'Reconcile from Discord');
  const notice = (panel) => findNode(panel, n => n.id === 'member-coverage-notice');

  sync = { ...base, reconciliation_reason: 'guild gateway unavailable', gap_auto_clear: false };
  let panel = h.app.tabMembers();
  await settle();
  assert.equal(notice(panel).className, 'alert alert-warning alert-wrap');
  assert.match(textOf(notice(panel)), /^Member list may be out of date/);
  assert.equal(memberImport(panel).contains(notice(panel)), false, 'live coverage is its own banner, not part of the import summary');
  assert.equal(notice(panel).contains(memberImport(panel)), false);
  assert.ok(notice(panel).compareDocumentPosition(memberImport(panel)) & h.window.Node.DOCUMENT_POSITION_FOLLOWING, 'coverage leads the status area');
  assert.match(textOf(notice(panel)), /reconnected at .+ \(Discord reported the server as unavailable\), so it may have missed some joins, leaves, or bans/);
  assert.equal(reconcileButtons(panel).length, 1, 'Reconcile moves into the notice instead of repeating in the controls row');
  assert.ok(findNode(notice(panel), n => n.localName === 'button' && textOf(n) === 'Reconcile from Discord'));
  await fire(reconcileButtons(panel)[0], 'click');
  assert.deepEqual(actions, [], 'declining sends no reconcile request');
  assert.deepEqual(prompts, [reconcilePrompt]);

  allowReconcile = true;
  await fire(reconcileButtons(panel)[0], 'click');
  assert.deepEqual(prompts, [reconcilePrompt, reconcilePrompt]);
  assert.deepEqual(actions, [{
    url: `/api/guilds/${h.app.state.guildId}/member-sync/actions`, method: 'POST', operation: 'reconcile',
  }]);

  sync = { ...base, reconciliation_reason: 'bot restarted', gap_auto_clear: true };
  panel = h.app.tabMembers();
  await settle();
  assert.equal(notice(panel).className, 'muted');
  assert.match(textOf(notice(panel)), /The bot restarted at .+ caught up automatically; no action is needed/);
  assert.equal(findNode(panel, n => /\balert-warning\b/.test(String(n.className))), null);
  assert.equal(findNode(notice(panel), n => n.localName === 'button'), null);
  assert.equal(reconcileButtons(panel).length, 1, 'Reconcile stays available in the controls row');

  sync = { ...base, reconciliation_reason: 'bot restarted', gap_auto_clear: true, audit_recovery_status: 'needs_attention', audit_recovery_reason: 'pagination_stalled' };
  panel = h.app.tabMembers();
  await settle();
  assert.equal(notice(panel).className, 'alert alert-warning alert-wrap', 'stalled recovery cannot clear the gap');
  assert.match(textOf(notice(panel)), /\(planned bot restart\)/);
  assert.equal(reconcileButtons(panel).length, 1);

  sync = { ...base, reconciliation_reason: 'ban audit case persistence unavailable', gap_auto_clear: false };
  panel = h.app.tabMembers();
  await settle();
  assert.match(textOf(notice(panel)), /The bot could not save a member or ban change at .+ \(ban audit case persistence unavailable\), so it may have missed/);
  assert.doesNotMatch(textOf(notice(panel)), /offline/);

  h.app.state.me = { ...(h.app.state.me || {}), preview: true };
  sync = { ...base, reconciliation_reason: 'gateway continuity interrupted', gap_auto_clear: false };
  panel = h.app.tabMembers();
  await settle();
  assert.match(textOf(notice(panel)), /Discord connection was interrupted/);
  assert.equal(reconcileButtons(panel).length, 0, 'a read-only preview cannot request Reconcile');
  h.app.renderTab();
  await settle();
  assert.equal(h.nodes.get('#preview-banner').className, 'preview-banner alert alert-warning');
});

test('Members shows automatic reconcile progress, cooldown, and a blocked run with its action', async () => {
  const gapAt = Date.UTC(2026, 10, 23, 12);
  const base = {
    status: 'complete', phase: 'complete', run_id: 'done', run_kind: 'initial',
    initial_completed_at: gapAt - 1000, reconciliation_needed: true,
    gap_at: gapAt, reconciliation_reason: 'bot stopped unexpectedly', as_of: gapAt,
  };
  for (const [sync, message, button] of [
    [{ ...base, coverage: 'reconciling', run_kind: 'reconcile', phase: 'members', status: 'queued' },
      /Member list reconciling.*bot stopped unexpectedly.*normal request pace/, 'Pause'],
    [{ ...base, coverage: 'uncertain', automatic_reconcile_at: gapAt },
      /Member list may be out of date.*can queue an automatic Reconcile/, 'Reconcile from Discord'],
    [{ ...base, coverage: 'uncertain', automatic_reconcile_at: gapAt + 3600000 },
      /Member list may be out of date.*Next automatic Reconcile: .+start sooner/, 'Reconcile from Discord'],
    [{ ...base, coverage: 'uncertain', gap_auto_clear: true, audit_recovery_status: 'needs_attention', audit_recovery_reason: 'permission_denied', audit_recovery_next_attempt_at: gapAt + 3600000 },
      /Member list may be out of date.*retry at the next attempt/, 'Reconcile from Discord'],
    [{ ...base, coverage: 'uncertain', run_kind: 'reconcile', phase: 'members', status: 'waiting', status_reason: 'permission_denied', next_attempt_at: gapAt + 60000 },
      /Member list may be out of date.*retry at the next attempt/, 'Retry'],
    [{ ...base, coverage: 'uncertain', run_kind: 'reconcile', phase: 'members', status: 'needs_attention', status_reason: 'pagination_stalled' },
      /Member list may be out of date.*Resolve the reported error and select Retry/, 'Retry'],
  ]) {
    const h = harness(async (url) => response(url.endsWith('/member-sync') ? sync : { members: [] }));
    h.app.state.tab = 'members';
    h.app.state.config = { enrollment_id: 'member-enrollment' };
    const panel = h.app.tabMembers();
    await settle();
    const notice = findNode(panel, n => n.id === 'member-coverage-notice');
    assert.match(textOf(notice), message);
    assert.ok([...panel.querySelectorAll('button')].some(n => n.textContent === button));
    if (sync.status_reason) assert.ok(textOf(memberImport(panel)).includes(sync.status_reason));
    if (sync.next_attempt_at) assert.match(textOf(memberImport(panel)), /Next attempt:/);
    if (sync.audit_recovery_reason) {
      assert.match(textOf(memberImport(panel)), /permission_denied.*Audit recovery next attempt:/);
    }
  }
});

test('Members shows stalled initial import and its saved reason and attempt', async () => {
  const asOf = Date.UTC(2026, 10, 23, 12);
  for (const next of [asOf + 60000, null]) {
    const sync = { status: 'queued', coverage: 'stalled', run_kind: 'initial', run_id: 'seed', phase: 'members',
      started_at: asOf - 7200000, status_reason: 'Import stopped progressing', next_attempt_at: next, as_of: asOf };
    const h = harness(async (url) => response(url.endsWith('/member-sync') ? sync : { members: [] }));
    h.app.state.tab = 'members';
    h.app.state.config = { enrollment_id: 'member-enrollment' };
    const panel = h.app.tabMembers();
    await settle();
    assert.match(textOf(memberImportStatus(panel)), /Stalled.*Import stopped progressing/);
    assert.match(textOf(memberImport(panel)), next ? /Next attempt: .+/ : /Next attempt: not scheduled/);
    assert.ok([...panel.querySelectorAll('button')].some(n => n.textContent === 'Pause'));
  }
});

test('Members keeps a restore-interrupted control unconfirmed rather than claiming it applied', async () => {
  const action = { id: 'sync-action-before-restore', guild_id: '987654321098765432', actor_id: '123456789012345678', enrollment_id: 'member-enrollment', state: 'pending' };
  let statusReads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync/actions')) return response(action);
    if (url.endsWith('/member-sync')) return response(statusReads++ === 0
      ? { status: 'paused', phase: 'members', run_id: 'before-restore', progress_revision: 10 }
      : { status: 'paused', phase: 'members', run_id: 'restored-run', progress_revision: 2, reconciliation_needed: true });
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  await fire(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Resume'), 'click');
  await settle();
  assert.match(textOf(panel), /Import status changed after a restore. Check Bot actions/);
  assert.doesNotMatch(textOf(panel), /Resume requested/);
  assert.equal([...h.timers.values()].filter(timer => timer.delay === 10000).length, 0);
});

test('Members replaces live progress with a one-line summary on completion and labels a live member ETA preliminary', async () => {
  let statusReads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) return response(statusReads++ === 0
      ? { status: 'queued', phase: 'members', run_id: 'initial-1', progress_revision: 1, processed: 10,
          total_estimate: 100, total_is_estimated: true, percent: 10, phase_remaining_seconds: 900,
          phase_finish_at: 1790000900000, estimate_reason: 'preliminary member-stage estimate; later stages have unknown totals' }
      : { status: 'complete', phase: 'complete', run_id: 'initial-1', progress_revision: 2, processed: 100,
          total_estimate: 100, total_is_estimated: false, percent: 100 });
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  assert.match(textOf(panel), /Preliminary member-stage estimate; later stages have unknown totals/);
  assert.match(textOf(panel), /10% of estimated member phase/);
  assert.ok(findNode(panel, n => n.localName === 'progress'), 'a running import shows its progress bar');
  await runMemberPoll(h);
  assert.ok(!findNode(panel, n => n.localName === 'progress'), 'a finished import has no full progress bar');
  assert.equal(textOf(memberImportStatus(panel)), 'Imported 100 members');
  assert.doesNotMatch(textOf(panel), /100%|99%|Preliminary/);
});

test('Members keeps completed phases done while local case history finishes and shows phase counts', async () => {
  const h = harness(async (url) => url.endsWith('/member-sync')
    ? response({ status: 'waiting', phase: 'complete', run_id: 'initial-1', progress_revision: 12,
        status_reason: 'finishing local case history', processed: 24, member_processed: 20,
        ban_processed: 3, verify_processed: 1, audit_processed: 2,
        local_history_complete: false, total_estimate: 20, total_is_estimated: false,
        percent: null, as_of: 1790000000000 })
    : response({ members: [], next_cursor: null }));
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  const copy = textOf(panel);
  const card = findNode(panel, n => n.getAttribute?.('aria-label') === 'Member import status');
  assert.deepEqual([...card.querySelectorAll('details tbody tr')].map(row => [...row.cells].map(cell => textOf(cell))), [
    ['Members', 'Done', '20'],
    ['Current bans', 'Done', '3'],
    ['Departure checks', 'Done', '1'],
    ['Audit log entries', 'Done', '2'],
    ['Local case history', 'Waiting', 'Not counted'],
    ['Total', '24 records saved in this run · 20 members counted'],
  ]);
  assert.equal(textOf(findNode(card, n => n.getAttribute?.('role') === 'status')), 'WaitingInitial member import · Stage: Local case historyfinishing local case history');
  assert.doesNotMatch(copy, /100% complete/);
  const bar = findNode(panel, n => n.localName === 'progress');
  assert.equal(bar.getAttribute("value"), null);
  assert.equal(bar.getAttribute('aria-valuetext'), 'Local case history stage; records not counted');
});

test('Members shows an unknown ETA without calling an unconfirmed paced worker offline', async () => {
  const h = harness(async (url) => url.endsWith('/member-sync')
    ? response({ status: 'queued', phase: 'bans', run_id: 'initial-1', progress_revision: 9, processed: 80, total_estimate: 80, total_is_estimated: false,
        estimate_reason: 'worker_unconfirmed', phase_remaining_seconds: null, phase_finish_at: 1790999999999, as_of: 1790000000000 })
    : response({ members: [], next_cursor: null }));
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  const copy = textOf(panel);
  assert.match(copy, /80 members counted/);
  const bans = [...panel.querySelectorAll('tbody tr')].find(row => textOf(row.cells[0]) === 'Current bans');
  assert.deepEqual([...bans.cells].map(cell => textOf(cell)), ['Current bans', 'Queued', 'Unknown']);
  assert.equal(findNode(panel, n => n.localName === 'progress').getAttribute('aria-valuetext'),
    'Unknown number of records committed in current phase; total unknown');
  assert.match(copy, /Remaining: Unknown until worker activity is confirmed · Expected finish: Unknown/);
  assert.match(copy, /bot may be between paced pages/);
  assert.doesNotMatch(copy, /worker is offline/i);
});

test('Members keeps controls unavailable until a real first job exists and after corrupt metadata loss', async () => {
  const statuses = [
    { status: 'queued', phase: 'members', run_kind: 'initial', run_id: null, progress_revision: 0,
      status_reason: 'awaiting first bot initialization' },
    { status: 'needs_attention', phase: null, run_id: null, progress_revision: 0,
      status_reason: 'member import metadata is missing' },
    { status: 'queued', phase: 'members', run_kind: 'initial', run_id: 'real-first-run', progress_revision: 1 },
  ];
  let reads = 0, actionPosts = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync/actions')) { actionPosts++; return response({ id: 'action', state: 'pending' }); }
    if (url.endsWith('/member-sync')) return response(statuses[reads++]);
    return response({ members: [], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  const controls = () => ['Pause', 'Resume', 'Retry', 'Reconcile from Discord']
    .map(label => findNode(panel, n => n.localName === 'button' && textOf(n) === label)).filter(Boolean);
  assert.match(textOf(panel), /bot will create the first import job when it is online/);
  assert.deepEqual(controls().map(button => [textOf(button), button.disabled]), [['Pause', true]]);
  await fire(controls()[0], 'click');
  assert.equal(actionPosts, 0, 'even a stale programmatic click cannot submit without a job');
  const refresh = findNode(panel, n => n.localName === 'button' && textOf(n) === 'Refresh');
  fire(refresh, 'click');
  await settle();
  assert.match(textOf(panel), /Import metadata is unavailable. Controls are disabled/);
  const metadataNotice = findNode(panel, n => n.localName === 'p' && /^Import metadata is unavailable/.test(textOf(n)));
  assert.equal(metadataNotice.className, 'alert alert-warning');
  assert.deepEqual(controls().map(button => [textOf(button), button.disabled]), [['Retry', true]]);
  await fire(controls()[0], 'click');
  assert.equal(actionPosts, 0);
  fire(refresh, 'click');
  await settle();
  assert.deepEqual(controls().map(button => [textOf(button), button.disabled]), [['Pause', false]],
    'Pause becomes available once the first run exists');
});

test('Members enables Retry when audit recovery pagination stalls after initial complete', async () => {
  const h = harness(async (url) => url.endsWith('/member-sync')
    ? response({
      status: 'complete',
      phase: 'complete',
      run_id: 'initial-done',
      progress_revision: 7,
      initial_completed_at: 1790000000000,
      audit_recovery_status: 'needs_attention',
      audit_recovery_reason: 'pagination_stalled',
    })
    : response({ members: [], next_cursor: null }));
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  const retry = findNode(panel, n => n.localName === 'button' && textOf(n) === 'Retry');
  assert.equal(retry.disabled, false);
  const reconcile = findNode(panel, n => n.localName === 'button' && textOf(n) === 'Reconcile from Discord');
  assert.equal(reconcile.disabled, false);
});

test('Members omits Retry after initial complete when audit recovery is healthy', async () => {
  const h = harness(async (url) => url.endsWith('/member-sync')
    ? response({
      status: 'complete',
      phase: 'complete',
      run_id: 'initial-done',
      progress_revision: 7,
      initial_completed_at: 1790000000000,
      audit_recovery_status: 'complete',
    })
    : response({ members: [], next_cursor: null }));
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  assert.equal(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Retry'), null);
  assert.equal(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Reconcile from Discord').disabled, false);
});

test('Members lays out a finished import as one summary line with its history behind collapsed Details', async () => {
  const asOf = 1790000000000;
  const finishedAt = asOf - 41 * 86400000;
  const statusReadsAsOf = [asOf, asOf + 86400000];
  let statusReads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) return response({
      status: 'complete', phase: 'complete', run_kind: 'initial', run_id: 'initial-done', progress_revision: 40,
      processed: 10749, member_processed: 10539, ban_processed: 192, verify_processed: 0, audit_processed: 18,
      local_history_complete: true, total_estimate: 10539, total_is_estimated: false, percent: 100,
      started_at: finishedAt - 49 * 60000, initial_completed_at: finishedAt, last_success_at: finishedAt,
      last_success_processed: 10749, last_progress_at: finishedAt, as_of: statusReadsAsOf[statusReads++],
    });
    if (url.includes('/history')) return response({ entries: [], next_cursor: null });
    return response({ members: [{ user_id: '10002', display_name: 'Test Member 1', is_current: true }], next_cursor: null });
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  const card = memberImport(panel);
  assert.equal(textOf(memberCoverage(panel)), 'Member list: up to date');
  assert.ok(memberCoverage(panel).compareDocumentPosition(card) & h.window.Node.DOCUMENT_POSITION_FOLLOWING);
  // One line: counts, completion date and duration.
  const summary = memberImportStatus(panel);
  assert.match(textOf(summary), /^Imported 10,539 members and 192 bans on .+ \(49 min\)$/);
  assert.equal(summary.querySelector('time').getAttribute('datetime'), new Date(finishedAt).toISOString());
  // No Complete status pill, full progress bar or "100% complete" triple.
  assert.ok(!panel.querySelector('progress'), 'no full progress bar');
  assert.doesNotMatch(textOf(panel), /100%|Complete\b/);
  // Phase rows, totals and secondary times sit in a native disclosure that starts collapsed.
  const details = card.querySelector('details');
  assert.ok(details, 'Details disclosure');
  assert.equal(details.open, false);
  assert.equal(textOf(details.querySelector('summary')), 'Details');
  assert.deepEqual([...details.querySelectorAll('tbody tr')].map(row => [...row.cells].map(cell => textOf(cell))), [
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
  const visible = textOf(card).replace(textOf(details), '');
  assert.equal(visible.match(/\b20\d\d\b/g)?.length, 1, `one visible timestamp in: ${visible}`);
  assert.ok(visible.length < 120, `status summary stays short: ${visible}`);
  assert.deepEqual([...card.querySelectorAll('button')].map(textOf), ['Reconcile from Discord']);
  const readAt = () => textOf(findNode(memberImport(panel), n => n.localName === 'dt' && textOf(n) === 'Status checked').nextElementSibling);
  const firstReadAt = readAt();
  h.advanceTime(86400000);
  fire(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Refresh'), 'click');
  await settle();
  assert.equal(statusReads, 2, 'Refresh reads the status again');
  assert.notEqual(readAt(), firstReadAt, 'Details render the later server read');
  assert.match(textOf(memberImportStatus(panel)), /\(49 min\)$/, 'a finished run keeps its duration');
  assert.equal(findNode(panel, n => n.getAttribute?.('aria-label') === 'Member history'), null, 'no empty history card');
  fire(findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === 'View history'), 'click');
  await settle();
  const history = findNode(panel, n => n.getAttribute?.('aria-label') === 'Member history');
  assert.ok(history && textOf(history).length > 0, 'Member history renders content');
});

test('Members keeps a running import compact but visible outside Details', async () => {
  const asOf = 1790000000000;
  const h = harness(async (url) => url.endsWith('/member-sync')
    ? response({ status: 'running', phase: 'members', run_kind: 'initial', run_id: 'initial-1', progress_revision: 4,
        processed: 4200, member_processed: 4200, total_estimate: 10000, total_is_estimated: true, percent: 42,
        started_at: asOf - 600000, last_progress_at: asOf - 15000, as_of: asOf })
    : response({ members: [], next_cursor: null }));
  const panel = memberView(h);
  await settle();
  const card = memberImport(panel);
  const details = card.querySelector('details');
  assert.ok(details, 'Details disclosure');
  assert.equal(details.open, false);
  assert.equal(textOf(memberImportStatus(panel)), 'RunningInitial member import · Stage: Members · 42% of estimated member phase');
  const bar = card.querySelector('progress');
  assert.ok(bar && !details.contains(bar), 'live progress is visible, not hidden in Details');
  assert.equal(bar.getAttribute('value'), '42');
  assert.match(textOf(card).replace(textOf(details), ''), /Elapsed: 10 minutes · Remaining: Unknown/);
  assert.equal(details.contains(findNode(card, n => n.localName === 'button' && textOf(n) === 'Pause')), false);
  assert.match(textOf(memberCoverage(panel)), /^Member list: partial/);
  const coverageTip = await openTooltip(memberCoverage(panel).querySelector('.tooltip-trigger'));
  assert.match(textOf(coverageTip), /^Results stay partial until the import finishes/);
  await fire(memberCoverage(panel).querySelector('.tooltip-trigger'), 'keydown', { key: 'Escape' });
  assert.match(textOf(details), /4,200 records saved in this run · approximately 10,000 members estimated/);
  details.open = true;
  await runMemberPoll(h);
  assert.equal(memberImport(panel).querySelector('details'), details, 'a status refresh keeps the same disclosure');
  assert.equal(details.open, true, 'an opened Details stays open across polling');
});

for (const [status, reason, label, control] of [
  ['needs_attention', 'discord page did not advance', 'Needs attention', 'Retry'],
  ['paused', 'paused by administrator', 'Paused', 'Resume'],
  ['waiting', 'discord_unavailable', 'Waiting', 'Pause'],
]) test(`Members keeps a ${status} import's state and reason visible outside Details`, async () => {
  const h = harness(async (url) => url.endsWith('/member-sync')
    ? response({ status, status_reason: reason, phase: 'bans', run_id: 'initial-1', progress_revision: 6,
        processed: 900, member_processed: 880, ban_processed: 20, as_of: 1790000000000 })
    : response({ members: [], next_cursor: null }));
  const panel = memberView(h);
  await settle();
  const card = memberImport(panel);
  const details = card.querySelector('details');
  const visible = textOf(card).replace(textOf(details), '');
  assert.equal(textOf(memberImportStatus(panel)), `${label}Initial member import · Stage: Current bans${reason}`);
  assert.equal(details.contains(memberImportStatus(panel)), false);
  assert.match(visible, new RegExp(reason));
  const stateLabel = findNode(memberImportStatus(panel), n => textOf(n) === label && n.children.length === 0);
  assert.ok(stateLabel && !details.contains(stateLabel), 'state label stays visible outside Details');
  assert.ok(card.querySelector('progress') && !details.contains(card.querySelector('progress')));
  assert.ok([...card.querySelectorAll('button')].some(n => textOf(n) === control && !details.contains(n)));
});

test('Members describes a server that was never imported in one line with no empty card', async () => {
  const h = harness(async (url) => url.endsWith('/member-sync')
    ? response({ status: 'queued', phase: 'members', run_kind: 'initial', run_id: null, progress_revision: 0,
        status_reason: 'awaiting first bot initialization' })
    : response({ members: [], next_cursor: null }));
  const panel = memberView(h);
  await settle();
  const card = memberImport(panel);
  assert.ok(!card.querySelector('details, table, dl, progress'), 'nothing to expand before a first run exists');
  assert.equal(textOf(memberImportStatus(panel)),
    'The bot will create the first import job when it is online. Import controls become available after that job exists.');
  assert.match(textOf(memberCoverage(panel)), /^Member list: partial/);
});

test('Members dates use one time zone label across a DST change', async () => {
  const savedTz = process.env.TZ;
  process.env.TZ = 'America/Los_Angeles';
  try {
    const summer = Date.UTC(2026, 6, 1, 16, 29); // PDT
    const winter = Date.UTC(2026, 11, 1, 17, 29); // PST
    const h = harness(async (url) => url.endsWith('/member-sync')
      ? response({ status: 'complete', phase: 'complete', run_id: 'done', progress_revision: 3, initial_completed_at: summer,
          started_at: summer - 2940000, last_success_at: summer, member_processed: 2, ban_processed: 0,
          reconciliation_needed: true, reconciliation_reason: 'gateway continuity interrupted', gap_at: winter, as_of: winter })
      : response({ members: [
        { user_id: '10002', display_name: 'Summer Join', is_current: true, joined_at_ms: summer },
        { user_id: '10003', display_name: 'Winter Join', is_current: true, joined_at_ms: winter },
      ], next_cursor: null }));
    const panel = memberView(h);
    await settle();
    const zone = (text) => text.match(/\d{1,2}:\d{2}(?:\s*[AP]M)?\s+(\S.*)$/)?.[1];
    const rows = [...[...panel.querySelectorAll('tbody')].at(-1).rows];
    const joined = rows.map(row => zone(textOf(row.cells[2])));
    assert.ok(joined[0], `zone label in ${textOf(rows[0].cells[2])}`);
    assert.equal(joined[1], joined[0], 'summer and winter joins share one zone label');
    const checked = findNode(memberImport(panel), n => n.localName === 'dt' && textOf(n) === 'Status checked');
    assert.ok(checked, 'status read time sits in Details');
    const labels = [...joined, zone(textOf(checked.nextElementSibling)), zone(textOf(memberCoverage(panel)).match(/at (.+?) \(/)[1])];
    assert.equal(new Set(labels).size, 1, `one zone label: ${labels.join(', ')}`);
    assert.doesNotMatch(textOf(panel), /\bP[DS]T\b/);
    assert.equal(textOf(memberImportStatus(panel)).match(/\(49 min\)$/)?.[0], '(49 min)');
  } finally {
    if (savedTz === undefined) delete process.env.TZ; else process.env.TZ = savedTz;
  }
});

test('Members coverage banner wraps its Reconcile action inside the box', () => {
  const css = fs.readFileSync(new URL('../../frontend/style.css', import.meta.url), 'utf8');
  const rule = (selector) => {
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

test('Members labels its filters and counts first, middle, last and empty pages', async () => {
  const calls = [];
  const people = (from, count) => Array.from({ length: count }, (_, i) => ({ user_id: String(20000 + from + i), display_name: `Person ${from + i}`, is_current: true }));
  const h = harness(async (url) => {
    calls.push(url);
    if (url.endsWith('/member-sync')) return response({ status: 'complete', phase: 'complete', run_id: 'done', progress_revision: 1 });
    const q = new URL(url, 'https://fixture.test').searchParams;
    if (q.get('status') === 'banned') return response({ members: [], next_cursor: null });
    return response({ c1: { members: people(50, 50), next_cursor: 'c2' }, c2: { members: people(100, 20), next_cursor: null } }[q.get('after')]
      ?? { members: people(0, 50), next_cursor: 'c1' });
  });
  const panel = memberView(h);
  await settle();
  const search = memberLabelled(panel, 'Search');
  const status = memberLabelled(panel, 'Status');
  assert.equal(search.localName, 'input');
  assert.equal(status.localName, 'select');
  assert.equal(memberLabelled(panel, 'Joined from (UTC)').type, 'date');
  assert.equal(memberLabelled(panel, 'Joined to (UTC)').type, 'date');
  assert.equal(status.selectedOptions[0].textContent, 'Current members');
  assert.match(textOf(panel), /Default order is newest join first/);
  assert.match(panel.querySelector('th[aria-sort="descending"]').textContent, /JoinedNewest first/);
  assert.deepEqual([...panel.querySelectorAll('thead button')].map(node => node.firstChild.textContent),
    ['Member', 'User ID', 'Joined', 'Status']);
  const count = () => textOf(findNode(panel, n => n.getAttribute?.('aria-live') === 'polite'));
  const button = (label) => findNode(panel, n => n.localName === 'button' && textOf(n) === label);
  assert.equal(count(), 'Page 1 · 1–50');
  await fire(button('Next page'), 'click');
  assert.equal(count(), 'Page 2 · 51–100');
  await fire(button('Next page'), 'click');
  assert.equal(count(), 'Page 3 · 101–120 of 120');
  assert.equal(button('Next page').disabled, true);
  await fire(button('First page'), 'click');
  assert.equal(count(), 'Page 1 · 1–50');
  status.value = 'banned';
  await fire(status, 'change');
  assert.equal(count(), 'No results');
  assert.deepEqual(calls.filter(url => url.includes('/members?')).map(url => new URL(url, 'https://fixture.test').searchParams.get('after')),
    [null, 'c1', 'c2', null, null]);
});

test('Members updates the live rate-limit countdown without rendering directory rows', async () => {
  const asOf = 1790000000000;
  const statuses = [
    { status: 'waiting', status_reason: 'rate_limited', estimate_reason: 'rate_limited',
      next_attempt_at: asOf + 90000, phase_remaining_seconds: 240, phase_finish_at: asOf + 240000,
      processed: 0, last_progress_at: asOf - 60000, as_of: asOf,
      last_success_at: asOf - 120000, last_success_processed: 11000, last_success_inserted: 10900,
      last_success_updated: 50, last_success_unchanged: 50 },
    { status: 'waiting', status_reason: 'discord_unavailable', estimate_reason: 'discord_unavailable',
      next_attempt_at: asOf + 90000, phase_remaining_seconds: 240, phase_finish_at: asOf + 240000,
      last_progress_at: asOf - 60000, as_of: asOf },
    { status: 'paused', estimate_reason: 'paused', phase_remaining_seconds: 240,
      phase_finish_at: asOf + 240000, as_of: asOf },
    { status: 'queued', estimate_reason: 'worker_offline', phase_remaining_seconds: 240,
      phase_finish_at: asOf + 240000, as_of: asOf },
  ];
  let reads = 0, directoryReads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync'))
      return response({ phase: 'members', run_id: 'initial-1', progress_revision: reads + 1, ...statuses[reads++] });
    ++directoryReads;
    return response({ members: Array.from({ length: 50 }, (_, i) => ({
      user_id: String(20000 + i), display_name: `Directory read ${directoryReads}, member ${i + 1}`, is_current: true,
    })), next_cursor: null });
  });
  const rowRenders = h.measureMemberRowRenders();
  const panel = memberView(h);
  await settle();
  const initialRowRenders = rowRenders();
  assert.ok(initialRowRenders >= 50, 'the counter observes the populated directory');
  assert.match(textOf(panel), /Directory read 1, member 50/);
  let copy = textOf(panel);
  assert.match(copy, /Rate limit: retry in 1m 30s/);
  assert.match(copy, /Remaining: about 4 minutes for this phase · Expected finish: (?!Unknown)/);
  assert.match(copy, /0 records saved in this run/);
  assert.match(copy, /Last successful run.*11,000 processed · 10,900 inserted · 50 updated · 50 unchanged/);
  assert.match(copy, /Last progress/);
  assert.match(copy, /Status checked/);
  assert.doesNotMatch(copy, /Status updated/);
  const countdown = [...h.timers].find(([, timer]) => timer.delay === 1000);
  assert(countdown, 'known rate limit schedules a visible countdown');
  h.advanceTime(1500);
  h.timers.delete(countdown[0]);
  await countdown[1].fn();
  assert.match(textOf(panel), /Rate limit: retry in 1m 29s/);
  assert.equal(rowRenders() - initialRowRenders, 0, 'countdown tick renders zero directory rows');
  visibility(h, 'hidden');
  assert.equal([...h.timers.values()].some(timer => timer.delay === 1000), false);
  h.advanceTime(60000);
  assert.match(textOf(panel), /Rate limit: retry in 1m 29s/);
  visibility(h, 'visible');
  await settle();
  assert.match(textOf(panel), /Remaining: about 3 minutes for this phase/);
  assert.match(textOf(panel), /Rate limit: retry in 0m 29s/);
  h.advanceTime(190000);
  const expiredCountdown = [...h.timers].find(([, timer]) => timer.delay === 1000);
  assert(expiredCountdown);
  h.timers.delete(expiredCountdown[0]);
  await expiredCountdown[1].fn();
  assert.match(textOf(panel), /Remaining: Unknown · Expected finish: Unknown/);
  assert.match(textOf(panel), /Rate limit: retry due now/);
  assert.equal(rowRenders() - initialRowRenders, 0, 'visibility and retry-due updates render zero directory rows');
  assert.deepEqual([reads, directoryReads], [1, 1], 'the countdown makes no requests');
  const refresh = findNode(panel, n => n.localName === 'button' && textOf(n) === 'Refresh');
  for (const reason of ['discord_unavailable', 'paused', 'worker_offline']) {
    const before = rowRenders();
    await fire(refresh, 'click');
    copy = textOf(panel);
    assert.ok(rowRenders() > before, 'a fresh page renders updated directory rows');
    assert.match(copy, new RegExp(`Directory read ${directoryReads}, member 50`));
    assert.match(copy, /Remaining: Unknown · Expected finish: Unknown|Remaining: Unknown until worker activity is confirmed · Expected finish: Unknown/);
    assert.doesNotMatch(copy, /Rate limit: retry in/);
    assert.equal([...h.timers.values()].filter(timer => timer.delay === 1000).length, 0, reason);
  }
});

test('Members rejects a pending old search result before the debounce fires', async () => {
  const pending = [];
  const h = harness((url, opts) => url.endsWith('/member-sync')
    ? Promise.resolve(response({ status: 'complete', phase: 'complete' }))
    : new Promise(resolve => pending.push({ url, opts, resolve })));
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  assert.equal(pending.length, 1);
  const search = memberLabelled(panel, 'Search');
  search.value = 'New Query';
  fire(search, 'input');
  assert.equal(pending[0].opts.signal.aborted, true);
  pending[0].resolve(response({ members: [{ user_id: '10002', display_name: 'Old Result' }] }));
  await settle();
  assert.doesNotMatch(textOf(panel), /Old Result/);
  const debounce = [...h.timers].find(([, timer]) => timer.delay === 300);
  assert(debounce);
  h.timers.delete(debounce[0]);
  debounce[1].fn();
  assert.equal(pending.length, 2);
  assert.match(pending[1].url, /q=New\+Query/);
  pending[1].resolve(response({ members: [{ user_id: '10006', display_name: 'New Result' }] }));
  await settle();
  assert.match(textOf(panel), /New Result/);
  assert.doesNotMatch(textOf(panel), /Old Result/);
});

test('Members filter, date, and sort changes discard old history and list responses immediately', async () => {
  const pending = [];
  let listReads = 0;
  const h = harness((url, opts) => {
    if (url.endsWith('/member-sync')) return Promise.resolve(response({ status: 'complete', phase: 'complete' }));
    if (url.includes('/history')) return new Promise(resolve => pending.push({ type: 'history', url, opts, resolve }));
    if (listReads++ === 0) return Promise.resolve(response({ members: [{ user_id: '10002', display_name: 'Test Member 1' }] }));
    return new Promise(resolve => pending.push({ type: 'list', url, opts, resolve }));
  });
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'member-enrollment' };
  const panel = h.app.tabMembers();
  await settle();
  fire(findNode(panel, n => n.localName === 'button' && n.getAttribute('aria-label') === 'View history'), 'click');
  const history = pending.find(item => item.type === 'history');
  assert(history);
  const filter = memberLabelled(panel, 'Status');
  filter.value = 'banned';
  fire(filter, 'change');
  assert.equal(history.opts.signal.aborted, true);
  history.resolve(response({ entries: [{ kind: 'ban', occurred_at_ms: 1790000000000, source_kind: 'discord_audit' }] }));
  await settle();
  assert.doesNotMatch(textOf(panel), /Discord audit action/);
  const oldList = pending.find(item => item.type === 'list');
  assert.match(oldList.url, /status=banned/);
  const date = memberLabelled(panel, 'Joined from (UTC)');
  date.value = '2026-09-01';
  fire(date, 'change');
  assert.equal(oldList.opts.signal.aborted, true);
  oldList.resolve(response({ members: [{ user_id: '10002', display_name: 'Wrong Filter' }] }));
  await settle();
  assert.doesNotMatch(textOf(panel), /Wrong Filter/);
  const datedList = pending.filter(item => item.type === 'list').at(-1);
  fire(panel.querySelector('th[aria-sort="descending"] button'), 'click');
  assert.equal(datedList.opts.signal.aborted, true);
  assert.match(panel.querySelector('th[aria-sort="ascending"]').textContent, /JoinedOldest first/);
  const newList = pending.filter(item => item.type === 'list').at(-1);
  const query = new URLSearchParams(newList.url.split('?')[1]);
  for (const [key, value] of Object.entries({ from: '2026-09-01', status: 'banned', sort: 'joined', dir: 'asc' })) {
    assert.equal(query.get(key), value);
  }
  newList.resolve(response({ members: [{ user_id: '10007', display_name: 'Right Filter' }] }));
  await settle();
  assert.match(textOf(panel), /Right Filter/);
});

test('Members restores sort and filters from its URL and discards the cursor on sort', async () => {
  const queries = [];
  const h = harness(async (url) => {
    if (url.endsWith('/member-sync')) return response({ status: 'complete' });
    queries.push(new URLSearchParams(url.split('?')[1]));
    return response({ members: [{ user_id: '41' }], next_cursor: 'next-member' });
  });
  const guild = h.app.state.guilds[1].id;
  h.location.search = `?list=members&guild=${guild}&sort=name&dir=desc&status=all&q=example&to=2026-11-16`;
  h.app.restoreWorkspace();
  assert.equal(h.app.state.guildId, guild);
  assert.equal(h.app.state.tab, 'members');
  const panel = memberView(h);
  await settle();
  assert.equal(memberLabelled(panel, 'Search').value, 'example');
  assert.equal(memberLabelled(panel, 'Status').value, 'all');
  assert.equal(memberLabelled(panel, 'Joined to (UTC)').value, '2026-11-16');
  const descending = panel.querySelector('th[aria-sort="descending"] button');
  assert.equal(descending.textContent, 'Member');
  const down = descending.querySelector('svg path').getAttribute('d');
  await fire(findNode(panel, n => n.localName === 'button' && textOf(n) === 'Next page'), 'click');
  assert.equal(queries.at(-1).get('after'), 'next-member');
  await fire(descending, 'click');
  assert.equal(queries.at(-1).has('after'), false);
  const ascending = panel.querySelector('th[aria-sort="ascending"] button');
  assert.notEqual(ascending.querySelector('svg path').getAttribute('d'), down);
  const location = new URLSearchParams(h.location.search);
  for (const [key, value] of Object.entries({ sort: 'name', dir: 'asc', q: 'example', status: 'all', to: '2026-11-16' })) {
    assert.equal(queries.at(-1).get(key), value);
    assert.equal(location.get(key), value);
  }
  assert.equal(location.has('after'), false);
});

test('Members drops responses from a previous server and page enrollment', async () => {
  const pending = [];
  const h = harness((url) => new Promise(resolve => pending.push({ url, resolve })));
  h.app.state.tab = 'members';
  h.app.state.config = { enrollment_id: 'old-enrollment' };
  const panel = h.app.tabMembers();
  h.app.state.config = { enrollment_id: 'replacement-enrollment' };
  pending.find(item => item.url.endsWith('/member-sync')).resolve(response({ status: 'complete', phase: 'complete', progress_revision: 100, processed: 1 }));
  pending.find(item => item.url.includes('/members?')).resolve(response({ members: [{ user_id: '10002', display_name: 'Wrong server' }] }));
  await settle();
  assert.doesNotMatch(textOf(panel), /Wrong server/);
  assert.doesNotMatch(textOf(panel), /Initial member import/);
});

test('out-of-order server responses never overwrite the active server', async () => {
  const pending = [];
  const { app } = harness((url) => new Promise((resolve) => pending.push({ url, resolve })));
  app.state.config = { sentinel: 'old' };
  const first = app.loadConfig();
  app.state.guildId = app.state.guilds[1].id;
  const second = app.loadConfig();
  pending[1].resolve(response({ sentinel: 'second' }));
  await second;
  pending[0].resolve(response({ sentinel: 'first' }));
  await first;
  assert.equal(app.state.config.sentinel, 'second');
  assert.equal((app.state.configRead.activity === "loading"), false);
});

test('an older same-server refresh cannot roll back a newer saved snapshot', async () => {
  const pending = [];
  const { app } = harness(() => new Promise((resolve) => pending.push(resolve)));
  app.state.config = {};
  const old = app.loadConfig(), fresh = app.loadConfig();
  pending[1](response({ settings: { prefix: '?' } }));
  await fresh;
  pending[0](response({ settings: { prefix: '!' } }));
  await old;
  assert.equal(app.state.config.settings.prefix, '?');
});

test('an older refresh cannot roll back an acknowledged mutation representation', async () => {
  let resolveRefresh;
  const { app } = harness(() => new Promise((resolve) => { resolveRefresh = resolve; }));
  app.state.config = {
    rules: [{ rule_id: 'mention_spam', global: { enabled: true }, guild_override: null, effective: { enabled: true } }],
  };
  const old = app.loadConfig();
  assert.equal(app.applyConfigPatch({
    config_patch: {
      kind: 'rule', id: 'mention_spam', scope: 'guild', value: { enabled: false },
    },
  }), true);
  resolveRefresh(response({
    rules: [{ rule_id: 'mention_spam', global: { enabled: true }, guild_override: null, effective: { enabled: true } }],
  }));
  await old;
  assert.equal(app.state.config.rules[0].effective.enabled, false);
  assert.equal((app.state.configRead.activity === "loading"), false);
});

test('default-backed rule and template resets fall back instead of applying null', () => {
  const { app } = harness();
  const rule = { enabled: true };
  app.state.config = {
    rules: [{ rule_id: 'mention_spam', global: null, guild_override: rule, effective: rule }],
    templates: [{ event: 'member_join', global: null, guild_override: 'Guild text', effective: 'Guild text' }],
  };
  assert.equal(app.applyConfigPatch({
    config_patch: { kind: 'rule', id: 'mention_spam', scope: 'guild', value: null },
  }), false);
  assert.equal(app.state.config.rules[0].effective, rule);
  assert.equal(app.applyConfigPatch({
    config_patch: { kind: 'template', event: 'member_join', scope: 'guild', value: null },
  }), false);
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
  assert.equal(app.applyConfigPatch({
    config_patch: {
      kind: 'settings',
      scope: 'guild',
      settings: { prefix: '!', bot_name: 'New' },
      prefix_present: false,
      bot_name_present: true,
      bot_name: 'New',
      sync_nickname: false,
      nickname_reconcile: {
        state: 'pending', attempt_count: 0, next_attempt_at: 0,
        last_error_code: null, last_error: null, last_error_at: null,
      },
    },
  }), true);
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
  assert.equal((app.state.configRead.activity === "loading"), false);
});

test('async actions block duplicate submissions and release after errors', async () => {
  const { app, toast } = harness();
  let reject;
  let calls = 0;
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

test('settings patches send only changed fields to the selected server', async () => {
  const { calls, inputs, nodes, save } = settingsHarness();
  const settings = nodes.get('#content');
  assert.equal(settings.querySelector('[name="retention_days"]'), null);
  assert.ok(![...settings.querySelectorAll('label, [aria-label]')].some(label =>
    /\b(?:chat|message(?: history)?) retention\b/i.test(label.getAttribute('aria-label') ?? label.textContent)),
  'legacy retention values do not render an editable control');
  inputs[0].value = '?';
  await fire(save, 'click', {});
  const put = calls.find((c) => c.method === 'PUT' && c.url.endsWith('/settings'));
  assert.deepEqual(put, { url: '/api/guilds/987654321098765432/settings', method: 'PUT', body: { prefix: '?' } });
  assert.equal(calls.filter((c) => c.url.endsWith('/config')).length, 0);
  assert.ok(calls.some((c) => c.method === 'POST' && c.url.endsWith('/access-roles?include_case_delete_roles=true')));
});

test('legacy role reads keep each card paired with its own revision', async () => {
  const calls = [];
  let nextRevision = 3;
  let releaseCaseRoles;
  const cfg = { settings: { prefix: '!', bot_name: 'Guard' }, settings_override: {}, global_settings: { prefix: '/' } };
  const h = harness(async (url, options) => {
    const body = options.body ? JSON.parse(options.body) : null;
    calls.push({ url, method: options.method, body });
    if (url.endsWith('/access-roles?include_case_delete_roles=true') && options.method === 'POST') {
      return response({ roles: [], revision: 'revision-1' });
    }
    if (url.endsWith('/case-delete-roles') && options.method === 'POST') {
      return new Promise(resolve => { releaseCaseRoles = () => resolve(response({ roles: ['1'], revision: 'revision-2' })); });
    }
    if (/\/(case-delete-roles|access-roles)$/.test(url) && options.method === 'PUT') {
      if (body.revision !== `revision-${nextRevision - 1}`) {
        return { ok: false, status: 409, headers: { get: () => null }, text: async () => '{"error":"tenant settings changed"}' };
      }
      assert.ok(url.endsWith('/case-delete-roles'), 'stale access roles must not be accepted');
      return response({ revision: `revision-${nextRevision++}` });
    }
    return response(cfg);
  });
  h.app.state.config = cfg;
  h.app.state.tab = 'settings';
  h.app.renderTab();
  await settle();
  assert.ok(releaseCaseRoles, 'older APIs use the separate case-role read');
  assert.ok(!h.elements.some(n => n.localName === 'button' && n.textContent === 'Save access roles'));
  releaseCaseRoles();
  await settle();
  assert.ok(h.elements.some(n => n.localName === 'button' && n.textContent === 'Save access roles'));

  const roleInput = h.elements.find(n => n.localName === 'input' && /role id/i.test(n.getAttribute("placeholder") || ''));
  const saveRoles = h.elements.find(n => n.localName === 'button' && n.textContent === 'Save case-removal roles');
  assert.equal(Object.keys(h.app.currentDrafts()).length, 0, 'server-loaded roles must become the saved baseline');
  roleInput.value = '1, 2';
  await fire(roleInput, 'input');
  await fire(saveRoles, 'click', {});
  assert.equal(h.app.isDirty(), false, 'an acknowledged role save must not remain unsaved');
  const prefix = h.elements.find(n => n.localName === 'input' && n.value === '!');
  prefix.value = '?';
  await fire(prefix, 'input');
  roleInput.value = '2';
  await fire(roleInput, 'input');
  await fire(saveRoles, 'click', {});
  assert.equal(h.app.isDirty(), true, 'an unrelated settings draft must remain dirty');

  const puts = calls.filter(c => c.method === 'PUT' && c.url.endsWith('/case-delete-roles'));
  assert.deepEqual(puts.map(c => c.body.revision), ['revision-2', 'revision-3']);

  await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Add role'), 'click');
  const accessInput = h.elements.find(n => n.localName === 'input' && n.closest('.access-role-row'));
  accessInput.value = '555';
  await fire(accessInput, 'input');
  await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Save access roles'), 'click');
  assert.equal(calls.find(c => c.method === 'PUT' && c.url.endsWith('/access-roles')).body.revision, 'revision-1');
  assert.match(h.toast().textContent, /tenant settings changed/);
});

for (const [status, code] of [[503, 'unavailable'], [401, 'auth_lost'], [403, 'guild_access_denied'], [409, 'guild_enrollment_changed']]) {
  test(`case-role reads on projected access-role error ${status}`, async () => {
    const calls = [];
    const cfg = { enrollment_id: 'page-membership', settings: { prefix: '!', bot_name: '' }, settings_override: {}, global_settings: { prefix: '/' } };
    const h = harness(async (url, options) => {
      const body = options.body ? JSON.parse(options.body) : null;
      calls.push({ url, method: options.method, body, enrollment: options.headers['x-jmodguard-enrollment'] });
      if (url.endsWith('/access-roles?include_case_delete_roles=true')) {
        return { ok: false, status, headers: { get: () => null }, text: async () => JSON.stringify({ error: code, code }) };
      }
      if (url.endsWith('/case-delete-roles') && options.method === 'POST') {
        return response({ roles: ['777'], revision: 'case-revision' });
      }
      if (url.endsWith('/case-delete-roles') && options.method === 'PUT') {
        return response({ revision: 'saved-revision' });
      }
      return response(cfg);
    });
    h.app.state.config = cfg;
    h.app.state.tab = 'settings';
    h.app.renderTab();
    await settle();
    const caseReads = calls.filter(c => c.url.endsWith('/case-delete-roles') && c.method === 'POST');
    assert.equal(caseReads.length, status === 503 ? 1 : 0);
    if (status !== 503) return;
    assert.equal(caseReads[0].enrollment, 'page-membership');
    const input = h.elements.find(n => n.localName === 'input' && /comma-separated/.test(n.getAttribute('placeholder') || ''));
    assert.equal(input.value, '777');
    input.value = '778';
    await fire(input, 'input');
    await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Save case-removal roles'), 'click');
    const save = calls.find(c => c.url.endsWith('/case-delete-roles') && c.method === 'PUT');
    assert.deepEqual(save.body, { roles: ['778'], revision: 'case-revision' });
    assert.equal(save.enrollment, 'page-membership');
    assert.equal(h.app.isDirty(), false);
  });
}

test('queued log-channel saves clear dirty state and survive in-app navigation', async () => {
  let confirmations = 0;
  let appRef;
  const h = harness(async (url, options) => {
    if (url.endsWith('/actions')) return response([{ id: 'log-job', state: 'succeeded' }]);
    if (options.method === 'PUT' && url.endsWith('/logchannels/member_join')) {
      return response({
        id: 'log-job', guild_id: appRef.state.guildId, actor_id: appRef.state.me.user.id,
        enrollment_id: 'membership', state: 'pending',
        action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
      });
    }
    return response([]);
  }, new Map(), new Map(), () => { confirmations += 1; return false; });
  appRef = h.app;
  h.app.state.config = {
    ...configuredDashboard(),
    enrollment_id: 'membership',
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  h.app.navigate('logchannels');
  const input = h.elements.find((node) => node.localName === 'input' && node.getAttribute("placeholder") === 'Channel ID, #mention or link');
  const set = h.elements.find((node) => node.localName === 'button' && node.textContent === 'Set');
  input.value = '222';
  h.app.markDirty();
  await fire(set, 'click', {});
  assert.equal(h.app.state.config.log_channels[0].effective, '222');
  assert.equal(h.app.state.config.log_channels[0].pending_action.id, 'log-job');
  assert.equal(h.app.isDirty(), false);
  h.app.navigate('dashboard');
  assert.equal(confirmations, 0);
  const guide = () => h.document.querySelector('.getting-started, .setup-guidance');
  assert.equal(h.document.querySelectorAll('.getting-started, .setup-guidance').length, 1);
  assert.equal(guide().querySelectorAll('.setup-link').length, 1, 'the dashboard links only to the pending change');
  assert.match(guide().textContent, /pending log channel change/i);
  await fire(guide().querySelector('button'), 'click');
  assert.equal(h.app.state.tab, 'logchannels');
  assert.match(textOf(h.nodes.get('#content')), /queued/);
  assert.equal(h.app.state.config.log_channels[0].effective, '222');
  const poll = [...h.timers.values()].find(timer => timer.delay === h.app.actionReconcileDelays[0]);
  h.advanceTime(poll.delay);
  await poll.fn();
  await settle();
  assert.equal(guide(), null);
});

test('log channel ignore editor saves user and channel IDs as strings', async () => {
  const calls = [];
  const h = harness(async (url, opts) => {
    calls.push({ url, opts });
    return response({ ignore: { users: ['9007199254740993', '9007199254740995'], channels: ['9007199254740997'] } });
  });
  h.app.state.config = {
    enrollment_id: 'membership', rules: [], commands: [], badwords: [],
    settings: { prefix: '!', bot_name: '' },
    log_channels: [{ event: 'message_edit', effective: '111', guild_override: '111', global: null, ignore: { users: [], channels: [] } }],
  };
  h.app.state.tab = 'logchannels';
  h.nodes.get('#content').append(h.app.tabLogChannels());
  const fields = h.elements.filter((node) => node.localName === 'textarea');
  fields[0].value = '9007199254740993\n<@9007199254740995>';
  fields[1].value = '<#9007199254740997>';
  const save = h.elements.find((node) => node.localName === 'button' && node.textContent === 'Save ignores');
  await fire(save, 'click', {});
  assert.match(calls[0].url, /\/logfilters\/message_edit$/);
  assert.deepEqual(JSON.parse(calls[0].opts.body), { users: ['9007199254740993', '9007199254740995'], channels: ['9007199254740997'] });
  assert.deepEqual(JSON.parse(JSON.stringify(h.app.state.config.log_channels[0].ignore)), { users: ['9007199254740993', '9007199254740995'], channels: ['9007199254740997'] });
  fields[0].value = 'OtherBot';
  await fire(save, 'click', {});
  assert.equal(calls.length, 1, 'names must be rejected before calling the API');
});

for (const failRead of [false, true]) {
  test(`recovered ignore save reads current values and retains failed reconciliation (${failRead})`, async () => {
    const calls = [];
    const oldUser = '9007199254740993', currentUser = '9007199254740995';
    const cfg = {
      enrollment_id: 'membership', rules: [], commands: [], badwords: [],
      settings: { prefix: '!', bot_name: '' },
      log_channels: [{ event: 'message_edit', effective: '111', guild_override: '111', global: null, ignore: { users: [], channels: [] } }],
    };
    let writes = 0, reads = 0, unavailable = failRead;
    const h = harness(async (url, opts) => {
      calls.push({ url, opts });
      if (opts.method === 'PUT') {
        if (opts.headers['x-jmodguard-save-lookup'] === '0') {
          writes++;
          throw new Error('acknowledgement lost');
        }
        return response({ ignore: { users: [oldUser], channels: [] } });
      }
      assert.ok(url.endsWith('/config'));
      reads++;
      if (unavailable) throw new Error('current configuration unavailable');
      return response({ ...cfg, log_channels: [{ ...cfg.log_channels[0], ignore: { users: [currentUser], channels: [] } }] });
    });
    h.app.state.config = cfg;
    h.app.state.tab = 'logchannels';
    h.app.renderTab();
    const userField = () => h.elements.find(n => n.localName === 'textarea');
    const save = () => h.elements.find(n => n.localName === 'button' && n.textContent === 'Save ignores');
    userField().value = oldUser;
    await fire(userField(), 'input');
    await fire(save(), 'click');
    await fire(save(), 'click');
    const puts = () => calls.filter(c => c.opts.method === 'PUT');
    assert.deepEqual(puts().map(c => c.opts.headers['x-jmodguard-save-lookup']), ['0', '1']);
    assert.equal(puts()[0].opts.headers['x-jmodguard-save'], puts()[1].opts.headers['x-jmodguard-save']);
    assert.equal(reads, 1, 'recovery must read current ignores');
    if (failRead) {
      assert.equal(userField().value, oldUser);
      assert.equal(h.app.isDirty(), true);
      assert.match(h.toast().textContent, /current configuration unavailable/);
      assert.equal([...h.session.keys()].filter(k => k.includes(':save:')).length, 1);
      unavailable = false;
      await fire(save(), 'click');
      assert.equal(puts()[2].opts.headers['x-jmodguard-save-lookup'], '1');
      assert.equal(puts()[2].opts.headers['x-jmodguard-save'], puts()[0].opts.headers['x-jmodguard-save']);
    }
    assert.equal(writes, 1, 'reconciliation must never submit a new mutation');
    assert.equal(userField().value, currentUser);
    assert.equal(h.app.state.config.log_channels[0].ignore.users[0], currentUser);
    assert.equal(h.app.isDirty(), false);
    assert.equal([...h.session.keys()].filter(k => k.includes(':save:')).length, 0);
  });

  test(`recovered role save reads current roles and revision before settling (${failRead})`, async () => {
    const calls = [];
    let reads = 0, writes = 0, unavailable = failRead;
    const h = harness(async (url, opts) => {
      if (url.endsWith('/access-roles?include_case_delete_roles=true') && opts.method === 'POST') {
        reads++;
        return response({ roles: [], case_delete_roles: ['1'], revision: 'revision-1' });
      }
      assert.ok(url.endsWith('/case-delete-roles'));
      const body = opts.body ? JSON.parse(opts.body) : null;
      calls.push({ opts, body });
      if (opts.method === 'POST') {
        reads++;
        if (unavailable) throw new Error('current roles unavailable');
        return response({ roles: ['3'], revision: 'revision-3' });
      }
      if (opts.headers['x-jmodguard-save-lookup'] === '1') return response({ revision: 'revision-2' });
      writes++;
      if (writes === 1) throw new Error('acknowledgement lost');
      assert.equal(body.revision, 'revision-3', 'next mutation must use the reconciled revision');
      return response({ revision: 'revision-4' });
    });
    h.app.state.config = { enrollment_id: 'membership', settings: { prefix: '!', bot_name: '' }, settings_override: {}, global_settings: { prefix: '/' } };
    h.app.state.tab = 'settings';
    h.app.renderTab();
    await settle();
    const input = h.elements.find(n => n.localName === 'input' && /role id/i.test(n.getAttribute('placeholder') || ''));
    const save = h.elements.find(n => n.localName === 'button' && n.textContent === 'Save case-removal roles');
    input.value = '2';
    await fire(input, 'input');
    await fire(save, 'click');
    await fire(save, 'click');
    const puts = () => calls.filter(c => c.opts.method === 'PUT');
    assert.deepEqual(puts().map(c => c.opts.headers['x-jmodguard-save-lookup']), ['0', '1']);
    assert.equal(puts()[0].opts.headers['x-jmodguard-save'], puts()[1].opts.headers['x-jmodguard-save']);
    assert.equal(reads, 2, 'recovery must reread roles and their revision');
    if (failRead) {
      assert.equal(input.value, '2');
      assert.equal(h.app.isDirty(), true);
      assert.match(h.toast().textContent, /current roles unavailable/);
      assert.equal([...h.session.keys()].filter(k => k.includes(':save:')).length, 1);
      unavailable = false;
      await fire(save, 'click');
      assert.equal(puts()[2].opts.headers['x-jmodguard-save-lookup'], '1');
      assert.equal(puts()[2].opts.headers['x-jmodguard-save'], puts()[0].opts.headers['x-jmodguard-save']);
    }
    assert.equal(writes, 1);
    assert.equal(input.value, '3');
    assert.equal(h.app.isDirty(), false);
    input.value = '4';
    await fire(input, 'input');
    await fire(save, 'click');
    assert.equal(writes, 2);
    assert.equal(puts().at(-1).body.revision, 'revision-3');
    assert.equal(h.app.isDirty(), false);
  });
}

test('queued log-channel receipts reconcile without a configuration refresh', async () => {
  const pending = {
    id: 'log-job', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'pending',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
  };
  const h = harness(async (url, options) => {
    assert.match(url, /\/actions$/);
    assert.equal(options.method, 'POST', 'receipt reads must not use a cacheable GET');
    return response([{ ...pending, state: 'succeeded', outcome: 'log_channel_set' }]);
  });
  h.app.state.config = {
    enrollment_id: 'membership',
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  h.app.state.tab = 'dashboard';
  assert.equal(h.app.applyQueuedLogChannel(pending), true);
  await h.app.reconcileQueuedLogChannel(pending);
  assert.equal(h.app.state.config.log_channels[0].effective, '222');
  assert.equal(h.app.state.config.log_channels[0].pending_action, null);
  assert.equal(h.toast().textContent, 'Log channel saved');
});

test('targeted log-channel watcher spans the default action lifetime and dispatch timeout', () => {
  const { app } = harness();
  assert.ok(app.actionReconcileDelays.reduce((sum, delay) => sum + delay, 0) >= 420_000);
  assert.ok(app.actionReconcileDelays[0] <= 1_000);
});

test('configuration reload preserves an admitted log-channel intent', async () => {
  const pending = {
    id: 'log-job', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'pending',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
  };
  const h = harness(async (url) => {
    assert.match(url, /\/config$/);
    return response({
      enrollment_id: 'membership', rules: [], commands: [], badwords: [],
      settings: { prefix: '!', bot_name: '' },
      log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
    });
  });
  h.app.state.config = {
    enrollment_id: 'membership',
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  h.app.applyQueuedLogChannel(pending);
  assert.equal(await h.app.loadConfig(), true);
  assert.equal(h.app.state.config.log_channels[0].effective, '222');
  assert.equal(h.app.state.config.log_channels[0].pending_action.id, 'log-job');
});

test('terminal log receipt repaints while retaining an unrelated row draft', async () => {
  const pending = {
    id: 'log-job', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'pending',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
  };
  const h = harness(async () => response([{ ...pending, state: 'succeeded', outcome: 'log_channel_set' }]));
  h.app.state.config = {
    enrollment_id: 'membership', rules: [], commands: [], badwords: [],
    settings: { prefix: '!', bot_name: '' },
    log_channels: [
      { event: 'member_join', effective: '111', guild_override: '111', global: null },
      { event: 'member_leave', effective: '444', guild_override: '444', global: null },
    ],
  };
  h.app.state.tab = 'logchannels';
  h.app.applyQueuedLogChannel(pending);
  h.app.renderTab();
  const inputs = Array.from(h.nodes.get('#content').querySelectorAll('input, select, textarea')).filter((node) => node.getAttribute("placeholder") === 'Channel ID, #mention or link');
  inputs[1].value = '555';
  await fire(inputs[1], 'input');

  await h.app.reconcileQueuedLogChannel(pending);
  await settle();

  const renderedInputs = Array.from(h.nodes.get('#content').querySelectorAll('input, select, textarea')).filter((node) => node.getAttribute("placeholder") === 'Channel ID, #mention or link');
  assert.equal(renderedInputs[1].value, '555');
  assert.equal(h.app.isDirty(), true);
  assert.equal(findNode(h.nodes.get('#content'), (node) => node.localName === 'span' && node.textContent === 'queued'), null);
});

test('failed authoritative log read stays unresolved for retry', async () => {
  const pending = {
    id: 'log-job', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'pending',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
  };
  const h = harness(async (url) => {
    if (url.endsWith('/actions')) return response([{ ...pending, state: 'failed', outcome: 'invalid_channel' }]);
    throw new Error('temporary mapping read failure');
  });
  h.app.state.config = {
    enrollment_id: 'membership',
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  h.app.applyQueuedLogChannel(pending);
  await h.app.reconcileQueuedLogChannel(pending);
  assert.equal(h.app.state.config.log_channels[0].effective, '222');
  assert.equal(h.app.state.config.log_channels[0].pending_action.id, 'log-job');
  assert.equal(h.app.state.config.log_channels[0].pending_action.state, 'failed');
});

for (const asyncRoot of [false, true]) test(`terminal request-key replay restores authoritative mapping (async React: ${asyncRoot})`, async () => {
  let appRef;
  const terminal = {
    id: 'log-job', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'failed', outcome: 'invalid_channel',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
  };
  const h = harness(async (url, options) => {
    if (options.method === 'PUT') return response(terminal);
    if (url.endsWith('/actions')) throw new Error('terminal acknowledgment must not be rediscovered');
    return response({ effective: '111', guild_override: '111', global: null });
  }, new Map(), new Map(), () => true, null, asyncRoot);
  appRef = h.app;
  appRef.state.config = {
    enrollment_id: 'membership', rules: [], commands: [], badwords: [],
    settings: { prefix: '!', bot_name: '' },
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  appRef.state.tab = 'logchannels';
  appRef.renderTab();
  await settle();
  const input = Array.from(h.nodes.get('#content').querySelectorAll('input, select, textarea')).find((node) => node.getAttribute("placeholder") === 'Channel ID, #mention or link');
  input.value = '222';
  appRef.markDirty();
  const set = findNode(h.nodes.get('#content'), (node) => node.localName === 'button' && node.textContent === 'Set');
  await fire(set, 'click', {});
  assert.equal(appRef.isDirty(), false);
  assert.equal(appRef.state.config.log_channels[0].effective, '111');
  assert.equal(appRef.state.config.log_channels[0].pending_action, null);
});

test('failed queued clears restore the authoritative mapping', async () => {
  const pending = {
    id: 'clear-job', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'pending',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: null },
  };
  const h = harness(async (url, options) => {
    assert.equal(options.method, 'POST', 'receipt reads must not use a cacheable GET');
    if (url.endsWith('/actions')) {
      return response([{ ...pending, state: 'failed', outcome: 'invalid_channel' }]);
    }
    assert.match(url, /\/logchannels\/member_join$/);
    return response({ effective: '111', guild_override: '111', global: null });
  });
  h.app.state.config = {
    enrollment_id: 'membership',
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  assert.equal(h.app.applyQueuedLogChannel(pending), true);
  assert.equal(h.app.state.config.log_channels[0].effective, null);
  await h.app.reconcileQueuedLogChannel(pending);
  assert.equal(h.app.state.config.log_channels[0].effective, '111');
  assert.equal(h.app.state.config.log_channels[0].pending_action, null);
  assert.match(h.toast().textContent, /failed: invalid_channel/);
});

test('failed queued sets preserve authoritative null mappings', async () => {
  const pending = {
    id: 'set-job', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'pending',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
  };
  const h = harness(async (url) => {
    if (url.endsWith('/actions')) {
      return response([{ ...pending, state: 'failed', outcome: 'invalid_channel' }]);
    }
    assert.match(url, /\/logchannels\/member_join$/);
    return response({ effective: null, guild_override: null, global: null });
  });
  h.app.state.config = {
    enrollment_id: 'membership',
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  assert.equal(h.app.applyQueuedLogChannel(pending), true);
  assert.equal(h.app.state.config.log_channels[0].effective, '222');
  await h.app.reconcileQueuedLogChannel(pending);
  assert.equal(h.app.state.config.log_channels[0].effective, null);
  assert.equal(h.app.state.config.log_channels[0].guild_override, null);
  assert.equal(h.app.state.config.log_channels[0].pending_action, null);
});

test('an older terminal log receipt cannot roll back its queued replacement', async () => {
  const first = {
    id: 'first', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'pending',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
  };
  const second = { ...first, id: 'second', action: { ...first.action, channel_id: '333' } };
  const h = harness(async () => response([{ ...first, state: 'cancelled', outcome: 'superseded_by_newer_request' }, second]));
  h.app.state.config = {
    enrollment_id: 'membership',
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  h.app.applyQueuedLogChannel(first);
  h.app.applyQueuedLogChannel(second);
  assert.equal(h.app.applyQueuedLogChannel({ ...first, state: 'cancelled', outcome: 'superseded_by_newer_request' }), true);
  assert.equal(h.app.state.config.log_channels[0].effective, '333');
  assert.equal(h.app.state.config.log_channels[0].pending_action.id, 'second');
  await h.app.reconcileQueuedLogChannel(first);
  assert.equal(h.app.state.config.log_channels[0].effective, '333');
  assert.equal(h.app.state.config.log_channels[0].pending_action.id, 'second');
  assert.equal(h.app.state.config.log_channels[0].pending_action.previous.effective, '111');
});

test('known terminal log results are not labeled queued while mapping reconciliation retries', async () => {
  const terminal = {
    id: 'log-job', guild_id: '987654321098765432', actor_id: '123456789012345678',
    enrollment_id: 'membership', state: 'failed', outcome: 'invalid_channel',
    action: { kind: 'set_log_channel', event: 'member_join', channel_id: '222' },
  };
  const h = harness(async (url) => {
    assert.doesNotMatch(url, /\/actions$/);
    throw new Error('temporary mapping read failure');
  });
  h.app.state.config = {
    enrollment_id: 'membership', rules: [], commands: [], badwords: [],
    settings: { prefix: '!', bot_name: '' },
    log_channels: [{ event: 'member_join', effective: '111', guild_override: '111', global: null }],
  };
  h.app.state.tab = 'logchannels';
  h.app.applyQueuedLogChannel(terminal);
  h.app.renderTab();
  let status = findNode(h.nodes.get('#content'), (node) => node.localName === 'span' && String(node.className).split(/\s+/).includes('badge'));
  assert.equal(status.textContent, 'failed');

  await h.app.reconcileQueuedLogChannel(terminal);
  assert.equal(h.app.state.config.log_channels[0].pending_action.state, 'failed');
  status = findNode(h.nodes.get('#content'), (node) => node.localName === 'span' && String(node.className).split(/\s+/).includes('badge'));
  assert.equal(status.textContent, 'failed');
});

test('case-delete-role save rejects invalid IDs instead of clearing roles', async () => {
  const calls = [];
  const cfg = { settings: { prefix: '!', bot_name: 'Guard' }, settings_override: {}, global_settings: { prefix: '/' } };
  const h = harness(async (url, options) => {
    const body = options.body ? JSON.parse(options.body) : null;
    calls.push({ url, method: options.method, body });
    if (url.endsWith('/access-roles?include_case_delete_roles=true') && options.method === 'POST') {
      return response({ roles: [], case_delete_roles: ['1'], revision: 'revision-1' });
    }
    if (url.endsWith('/case-delete-roles') && options.method === 'PUT') {
      return response({ revision: 'revision-2' });
    }
    return response(cfg);
  });
  h.app.state.config = cfg;
  h.app.state.tab = 'settings';
  h.app.tabSettings();
  await settle();

  const roleInput = h.elements.find(n => n.localName === 'input' && /role id/i.test(n.getAttribute("placeholder") || ''));
  const saveRoles = h.elements.find(n => n.localName === 'button' && n.textContent === 'Save case-removal roles');
  roleInput.value = 'moderators';
  await fire(saveRoles, 'click', {});
  assert.equal(calls.filter(c => c.method === 'PUT' && c.url.endsWith('/case-delete-roles')).length, 0);
  assert.match(h.toast().textContent, /digits, mentions, or channel URLs/);
});

test('settings keep clear-to-inherit and empty nickname distinct', async () => {
  const { calls, inputs, save } = settingsHarness();
  inputs[0].value = '';
  inputs[1].value = '';
  await fire(save, 'click', {});
  const put = calls.find((c) => c.method === 'PUT' && c.url.endsWith('/settings'));
  assert.deepEqual(put.body, { prefix: null, bot_name: '' });
});

test('partial settings actions preserve dirty sibling fields in the same card', async () => {
  const h = settingsHarness();
  h.app.renderTab();
  const prefix = h.document.querySelector('input');
  const nickname = h.document.querySelectorAll('input')[1];
  prefix.value = '?'; await fire(prefix, 'input');
  nickname.value = 'Draft nickname'; await fire(nickname, 'input');
  const inherit = h.elements.find(n => n.localName === 'button' && n.textContent === 'Use global');
  await fire(inherit, 'click');
  assert.equal(h.document.querySelectorAll('input')[1].value, 'Draft nickname');
  assert.equal(h.document.querySelector('input').value, '/');
  assert.equal(h.app.isDirty(), true);
});

function templateDraftHarness() {
  let fail = true;
  let membership = 'original';
  const config = () => ({ enrollment_id: membership, templates: [
    { event: 'join', name: 'Join', effective: 'Saved join', global: 'Saved join' },
    { event: 'leave', name: 'Leave', effective: 'Saved leave', global: 'Saved leave' },
  ] });
  const h = harness(async (url, options) => {
    if (url.endsWith('/config') && fail) throw new Error('offline');
    if (url.endsWith('/config')) return response(config());
    if (options.method === 'PUT') return response({});
    return response({});
  });
  h.app.state.config = config(); h.app.state.tab = 'templates'; h.app.renderTab();
  return { ...h, recover(next = 'original') { fail = false; membership = next; } };
}

test('unrelated drafts survive the unavailable screen and restore after Retry', async () => {
  const h = templateDraftHarness();
  const fields = h.document.querySelectorAll('textarea');
  fields[1].value = 'Unsaved leave'; await fire(fields[1], 'input');
  await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  assert.match(h.document.querySelector('#content').textContent, /Configuration unavailable/);
  assert.equal(h.app.isDirty(), true);
  await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Retry'), 'click');
  assert.match(h.document.querySelector('#content').textContent, /Configuration unavailable/);
  h.recover();
  await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Retry'), 'click');
  assert.equal(h.document.querySelectorAll('textarea')[1].value, 'Unsaved leave');
  assert.equal(h.app.isDirty(), true);
});

test('confirmed navigation clears pending drafts and prevents later replay', async () => {
  const h = templateDraftHarness();
  const draft = h.document.querySelectorAll('textarea')[1];
  draft.value = 'Unsaved leave'; await fire(draft, 'input');
  await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  h.app.navigate('templates');
  await settle();
  h.recover(); await h.app.loadConfig();
  h.app.navigate('templates');
  assert.equal(h.document.querySelectorAll('textarea')[1].value, 'Saved leave');
  assert.equal(h.app.isDirty(), false);
});

for (const kind of ['rule', 'command']) {
  for (const action of ['add', 'remove']) {
    test(`${kind} structural ${action} marks the editor dirty`, async () => {
      const { app, elements } = harness();
      if (kind === 'rule') await app.editRule({ name: 'Flood', rule_id: 'flood', effective: { params: {}, actions: [{ at: 1, action: 'warn' }] } });
      else await app.editCommand(null);
      assert.equal(app.isDirty(), false, 'opening the editor does not modify it');
      const panel = elements.find(n => n.classList.contains('sf-modal-shell'));
      assert.equal(Boolean(panel?.closest('.mantine-Modal-content[role=dialog]')), true,
        'the editor is placed inside the accessible dialog');
      const button = action === 'add'
        ? elements.find(n => n.localName === 'button' && (n.textContent === '+ add step' || n.textContent === '+ add action'))
        : elements.find(n => n.localName === 'button' && /^Remove (action|step) 1$/.test(n.getAttribute('aria-label')));
      assert.ok(button);
      await fire(button, 'click', {});
      assert.equal(app.isDirty(), true);
    });
  }
}

test('all six modal dialogs use Mantine Modal parts, sizes, and close/dirty-leave semantics', async () => {
  const confirms = [];
  let allowLeave = false;
  const caseId = 'a'.repeat(32);
  const h = harness(async (url) => {
    const pathname = new URL(url, 'https://ui.example.test').pathname;
    if (pathname.endsWith('/server-names')) return response({ roles: [{ id: '22', name: 'Trap' }], channels: [] });
    if (pathname.endsWith('/cases')) return response({ cases: [caseId], names: {}, summaries: { [caseId]: { action: 'ban', outcome: 'succeeded', subject_id: '10', actor_id: '20', occurred_at_ms: 1790000000000 } } });
    if (pathname.endsWith(`/cases/${caseId}/history`)) return response({ history: [], names: {} });
    if (pathname.endsWith(`/cases/${caseId}/evidence`)) return response({ evidence: [] });
    if (pathname.endsWith(`/cases/${caseId}`)) return response({ id: caseId, case: { action: 'ban', outcome: 'succeeded', subject_id: '10', actor_id: '20', occurred_at_ms: 1790000000000, reason: 'Test' }, can_delete: true, names: {} });
    if (pathname.endsWith('/bans')) return response({ bans: [], names: {} });
    return response({ settings: {}, rules: [], commands: [], log_channels: [], badwords: [] });
  }, new Map(), new Map(), (message) => {
    confirms.push(message);
    return allowLeave;
  });
  h.app.state.config = {
    enrollment_id: 'membership',
    rules: [],
    commands: [],
    badwords: [],
    templates: [],
    log_channels: [],
  };

  const verifyModal = (expectedTitle, expectedSize, closeLabel = 'Close') => {
    const dialog = h.document.querySelector('.mantine-Modal-content');
    assert.ok(dialog, `${expectedTitle}: dialog mounted`);
    assert.equal(dialog.getAttribute('role'), 'dialog');
    assert.equal(dialog.getAttribute('aria-modal'), 'true');
    assert.equal(dialog.closest('.mantine-Modal-root').style.getPropertyValue('--modal-size'), expectedSize, `${expectedTitle}: size`);
    const header = dialog.querySelector('.mantine-Modal-header');
    const title = dialog.querySelector('.mantine-Modal-title');
    const closeBtn = dialog.querySelector('.mantine-Modal-close');
    const body = dialog.querySelector('.sf-modal-body');
    const footer = dialog.querySelector('.sf-modal-footer');
    assert.ok(header && title && closeBtn && body && footer, `${expectedTitle}: renders Mantine Header/Title/CloseButton with shared body and footer`);
    assert.equal(title.localName, 'h2');
    assert.equal(title.textContent, expectedTitle);
    assert.equal(dialog.getAttribute('aria-labelledby'), title.id, `${expectedTitle}: aria-labelledby links Modal.Title`);
    assert.equal(dialog.getAttribute('aria-describedby'), null, `${expectedTitle}: structured body is not wired as aria-describedby`);
    assert.equal(closeBtn.getAttribute('aria-label'), closeLabel);
    assert.equal(dialog.querySelector('.modal-box, .modal-action, .modal-overlay'), null, `${expectedTitle}: no retired daisy modal classes`);
    assert.equal(dialog.classList.contains('modal-overlay'), false);
    return { dialog, closeBtn };
  };

  // 1. RuleEditor: clean close via Modal.CloseButton and dirty close prompt.
  await h.app.editRule({ name: 'Flood', rule_id: 'flood', effective: { enabled: true, dry_run: false, params: {}, actions: [{ at: 1, action: 'warn' }] } });
  let { closeBtn } = verifyModal('Edit rule: Flood', '56rem');
  await fire(closeBtn, 'click');
  assert.equal(h.document.querySelector('.mantine-Modal-content'), null, 'clean RuleEditor closes on CloseButton');

  await h.app.editRule({ name: 'Flood', rule_id: 'flood', effective: { enabled: true, dry_run: false, params: {}, actions: [{ at: 1, action: 'warn' }] } });
  ({ closeBtn } = verifyModal('Edit rule: Flood', '56rem'));
  h.app.markDirty();
  allowLeave = false;
  await fire(closeBtn, 'click');
  assert.ok(h.document.querySelector('.mantine-Modal-content'), 'dirty RuleEditor stays open when leave is declined');
  assert.equal(confirms.length, 1);
  allowLeave = true;
  await fire(closeBtn, 'click');
  assert.equal(h.document.querySelector('.mantine-Modal-content'), null, 'dirty RuleEditor closes when leave is confirmed');

  // 2. CustomRuleEditor: Escape respects dirty-leave and closes clean dialog.
  await h.app.editRule({ name: 'Custom spam', rule_id: 'custom:0123456789abcdef', effective: { name: 'Custom spam', enabled: true, dry_run: true, params: { kind: 'pattern', pattern: 'x' }, actions: [{ at: 1, action: 'delete' }] } });
  const { dialog: customDialog } = verifyModal('Edit custom rule: Custom spam', '56rem');
  assert.ok(customDialog.querySelector('[data-autofocus="true"]'), 'FocusTrap.InitialFocus is mounted inside Modal.Content');
  h.app.markDirty();
  allowLeave = false;
  await fire(customDialog, 'keydown', { key: 'Escape' });
  assert.ok(h.document.querySelector('.mantine-Modal-content'), 'dirty CustomRuleEditor stays open on Escape when leave is declined');
  allowLeave = true;
  await fire(customDialog, 'keydown', { key: 'Escape' });
  assert.equal(h.document.querySelector('.mantine-Modal-content'), null, 'dirty CustomRuleEditor closes on Escape when leave is confirmed');

  // 3. OnboardingTrapEditor.
  await h.app.editRule({ name: 'Onboarding bot trap', rule_id: 'onboarding_bot_trap', effective: { enabled: false, dry_run: true, params: { role_id: null, join_window_minutes: 30, cleanup_window_minutes: 0 }, actions: [{ at: 1, action: 'kick', reason: 'Trap' }] } });
  ({ closeBtn } = verifyModal('Onboarding bot trap', '56rem'));
  await fire(closeBtn, 'click');
  assert.equal(h.document.querySelector('.mantine-Modal-content'), null);

  // 4. CommandEditor.
  await h.app.editCommand(null);
  ({ closeBtn } = verifyModal('New custom command', '56rem'));
  await fire(closeBtn, 'click');
  assert.equal(h.document.querySelector('.mantine-Modal-content'), null);

  // 5. CaseView (60rem, Close case label).
  const casesRoot = await casesView(h);
  await settle();
  await fire(findNode(casesRoot, n => n.getAttribute?.('aria-label') === `Open case ${caseId}`), 'click');
  await settle();
  ({ closeBtn } = verifyModal(`Case ${caseId.slice(0, 8)}`, '60rem', 'Close case'));
  await fire(closeBtn, 'click');
  assert.equal(h.document.querySelector('.mantine-Modal-content'), null);

  // 6. BanDialog (34rem).
  const bansRoot = await bansView(h);
  await fire(findNode(bansRoot, n => n.localName === 'button' && n.textContent === 'Ban user'), 'click');
  ({ closeBtn } = verifyModal('Ban a user', '34rem'));
  await fire(closeBtn, 'click');
  assert.equal(h.document.querySelector('.mantine-Modal-content'), null);
});

test('recovered global rule save preserves a newer guild override without another mutation', async () => {
  const h = await ruleSaveHarness({override: true});
  h.failures.lost = true;
  await fire(h.enabled, 'change', { target: { checked: false } });
  await fire(h.save, 'click');
  assert.equal(h.modal.isConnected, true);
  const newer = {...h.snapshot().rules[0].global, enabled: true, name: 'newer override'};
  h.replaceOverride(newer);
  await fire(h.save, 'click');
  assert.deepEqual(h.calls.map(c => c.method), ['PUT', 'PUT', 'POST']);
  assert.equal(h.calls[1].headers['x-jmodguard-save-lookup'], '1');
  assert.equal(h.calls[1].headers['x-jmodguard-save'], h.calls[0].headers['x-jmodguard-save']);
  assert.equal(h.app.state.config.rules[0].guild_override.name, 'newer override');
  assert.equal(h.app.state.config.rules[0].effective.enabled, true);
  assert.equal(h.app.isBusy(), false);
});

test('recovered global rule save with failed reconciliation stays unavailable through Retry', async () => {
  const h = await ruleSaveHarness();
  h.failures.lost = h.failures.refresh = true;
  await fire(h.enabled, 'change', { target: { checked: false } });
  await fire(h.save, 'click');
  await fire(h.save, 'click');
  assert.deepEqual(h.calls.map(c => c.method), ['PUT', 'PUT', 'POST']);
  assert.equal(h.app.state.config, null);
  assert.match(textOf(h.content), /Configuration unavailable/);
  assert.equal(h.app.isBusy(), false);
  h.failures.refresh = false;
  const retry = findNode(h.content, n => n.textContent === 'Retry');
  assertAccessible(retry);
  await fire(retry, 'click');
  assert.equal(h.app.state.config.rules[0].effective.enabled, false);
  assert.deepEqual(h.calls.map(c => c.method), ['PUT', 'PUT', 'POST', 'POST']);
});

test('a refused rule PUT retains the checkbox draft and never deletes an override', async () => {
  const h = await ruleSaveHarness();
  h.failures.put = true;
  await fire(h.enabled, 'change', { target: { checked: false } });
  await fire(h.save, 'click', {});
  assert.deepEqual(h.calls.map((c) => c.method), ['PUT']);
  assert.equal(h.modal.isConnected, true);
  assert.match(h.toast().textContent, /write refused/);
  assertAccessible(h.toast());
  assert.equal(h.app.state.config.rules[0].effective.enabled, true);
  assert.equal(h.app.isBusy(), false);
  h.failures.put = false;
  await fire(h.save, 'click', {});
  assert.equal(h.calls.filter((c) => c.method === 'PUT')[1].body.data.enabled, false);
  assert.equal(h.app.state.config.rules[0].effective.enabled, false);
});

test('a successful global rule save acknowledges both atomic effects without a config reload', async () => {
  const h = await ruleSaveHarness({ override: true });
  await fire(h.enabled, 'change', { target: { checked: false } });
  await fire(h.save, 'click', {});
  assert.deepEqual(h.calls.map((c) => c.method), ['PUT']);
  assert.equal(h.calls[0].body.scope, 'global');
  assert.equal(h.calls[0].body.clear_guild_override, true);
  assert.equal(h.app.state.config.rules[0].guild_override, null);
  assert.equal(h.app.state.config.rules[0].effective.enabled, false);
  assert.equal(h.modal.isConnected, false);
  assert.equal(h.toast().textContent, 'Rule saved');
});

test('a rule save without config_patch reloads authoritative configuration', async () => {
  const h = await ruleSaveHarness({ scope: 'guild', legacyAck: true });
  await fire(h.enabled, 'change', { target: { checked: false } });
  await fire(h.save, 'click', {});
  assert.deepEqual(h.calls.map((c) => c.method), ['PUT', 'POST']);
  assert.ok(h.calls[1].url.endsWith('/config'));
  assert.equal(h.app.state.config.rules[0].guild_override.enabled, false);
  assert.equal(h.app.state.config.rules[0].effective.enabled, false);
  assert.equal(h.modal.isConnected, false);
  assert.equal(h.toast().textContent, 'Rule saved');
});

test('a guild-only rule save does not run global override cleanup', async () => {
  const h = await ruleSaveHarness({ scope: 'guild' });
  await fire(h.enabled, 'change', { target: { checked: false } });
  await fire(h.save, 'click', {});
  assert.deepEqual(h.calls.map((c) => c.method), ['PUT']);
  assert.equal(h.calls[0].body.scope, 'guild');
  assert.equal(h.app.state.config.rules[0].global.enabled, true);
  assert.equal(h.app.state.config.rules[0].effective.enabled, false);
});

test('a refused command save retains its checkbox value for the next save', async () => {
  const calls = [];
  let refuse = true;
  const h = harness(async (url, options) => {
    if (String(url).includes('/config') || options.method === 'GET') return response({ commands: [] });
    if (String(url).endsWith('/server-names')) return response({ roles: [], channels: [] });
    calls.push(JSON.parse(options.body));
    if (refuse) throw new Error('write refused');
    return response({ ok: true });
  });
  h.app.state.config = { commands: [] };
  h.app.navigate('commands');
  await h.app.editCommand(null);
  const content = h.nodes.get('#content');
  const modal = h.document.querySelector('.mantine-Modal-content');
  const name = findNode(modal, (n) => n.getAttribute("placeholder") === 'command name');
  name.value = 'hello';
  await fire(name, 'input');
  const enabled = findNode(modal, (n) => n.getAttribute("type") === 'checkbox');
  const save = findNode(modal, (n) => n.localName === 'button' && n.textContent === 'Save');
  await fire(enabled, 'change', { target: { checked: false } });
  await fire(save, 'click', {});
  assert.equal(modal.isConnected, true);
  assert.equal(h.app.isBusy(), false);
  refuse = false;
  await fire(save, 'click', {});
  assert.equal(calls.length, 2);
  assert.equal(calls[0].data.enabled, false);
  assert.equal(calls[1].data.enabled, false);
  assert.equal(modal.isConnected, false);
});

test('configuration mutations retain the loaded membership without refreshing or retrying', async () => {
  const calls = [];
  const { app } = harness(async (url, opts) => {
    calls.push({ url, opts });
    return { ok: false, status: 409, headers: { get: () => null }, text: async () => JSON.stringify({ error: 'Membership changed' }) };
  });
  app.state.config = { enrollment_id: 'old-membership' };
  for (const [method, suffix] of [['PUT', 'settings'], ['PUT', 'rules/flood'], ['DELETE', 'rules/flood'], ['POST', 'badwords'], ['DELETE', 'badwords/1'], ['POST', 'commands'], ['PUT', 'commands/test'], ['DELETE', 'commands/test'], ['PUT', 'templates/edit'], ['DELETE', 'templates/edit'], ['POST', 'copy'], ['PUT', 'case-delete-roles'], ['DELETE', 'cases/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa']]) {
    const count = calls.length;
    const body = suffix === 'case-delete-roles' ? {roles: [], revision: '1'.repeat(32)} : {};
    await assert.rejects(app.api(`/api/guilds/${app.state.guildId}/${suffix}`, method, body), /Membership changed/);
    assert.equal(calls.length, count + 1);
    assert.equal(calls.at(-1).opts.headers['x-jmodguard-enrollment'], 'old-membership');
  }
  for (const path of ['/api/guilds/0/settings', `/api/guilds/${app.state.guilds[1].id}/settings`]) {
    await assert.rejects(app.api(path, 'PUT', {}));
    assert.equal(calls.at(-1).opts.headers['x-jmodguard-enrollment'], undefined);
  }
});

test('drafts survive retries only within the captured bot membership', async () => {
  for (const next of ['original', 'replacement']) {
    const h = templateDraftHarness();
    const draft = h.document.querySelectorAll('textarea')[1];
    draft.value = 'Old draft'; await fire(draft, 'input');
    await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Save'), 'click');
    h.recover(next);
    await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Retry'), 'click');
    assert.equal(h.document.querySelectorAll('textarea')[1].value, next === 'original' ? 'Old draft' : 'Saved leave');
    assert.equal(h.app.isDirty(), next === 'original');
  }
});

test('configuration reload discards live template drafts for a replacement membership', async () => {
  const h = templateDraftHarness();
  const draft = h.document.querySelectorAll('textarea')[1];
  draft.value = 'Old draft';
  await fire(draft, 'input');
  assert.equal(h.app.isDirty(), true);

  h.recover('replacement');
  assert.equal(await h.app.loadConfig(), true);
  await settle();

  assert.equal(h.app.state.config.enrollment_id, 'replacement');
  assert.equal(h.app.isDirty(), false);
  assert.equal(h.document.querySelectorAll('textarea')[1].value, 'Saved leave');
  assert.match(h.toast().textContent, /Bot membership changed/);
});

test('an async action cannot restore drafts into a replacement membership', async () => {
  const h = templateDraftHarness();
  const input = h.document.querySelectorAll('textarea')[1];
  input.value = 'Old draft'; await fire(input, 'input');
  await h.app.handleEvent(async () => {
    h.app.state.config = { ...h.app.state.config, enrollment_id: 'replacement' };
    h.app.renderTab();
  }, {});
  await settle();
  assert.equal(h.document.querySelectorAll('textarea')[1].value, 'Saved leave');
  assert.equal(h.app.isDirty(), false);
});

test('copy confirms the selected source and section before sending both page scopes', async () => {
  const calls = [];
  const prompts = [];
  let allowCopy = false;
  const cfg = { enrollment_id: 'destination', settings: { prefix: '!', bot_name: '' }, settings_override: {}, global_settings: { prefix: '!' } };
  const { app, elements } = harness(async (url, opts) => {
    calls.push({ url, opts });
    if (url.endsWith('/copy') && opts.method === 'POST') return response({ copied: ['settings'] });
    return response(url.includes('987654321098765433') ? { enrollment_id: 'selected-source' } : cfg);
  }, new Map(), new Map(), message => {
    prompts.push(message);
    return allowCopy;
  });
  app.state.config = cfg;
  app.state.tab = 'settings';
  app.renderTab();
  const source = elements.find(n => n.localName === 'select' && Array.from(n.options).some(option => option.textContent === 'Select a source server'));
  let copy = elements.find(n => n.localName === 'button' && n.textContent === 'Copy');
  source.value = app.state.guilds[1].id;
  await fire(copy, 'click', {});
  assert.equal(calls.filter((c) => c.url.endsWith('/copy')).length, 0, 'copy waits for an explicitly loaded source');
  await chooseOption(source, 'Second');
  assert.equal(calls.filter((c) => c.url.includes(app.state.guilds[1].id)).length, 1);
  const section = elements.find(n => n.localName === 'select' && Array.from(n.options).some(option => option.value === 'all'));
  section.value = 'settings'; await fire(section, 'change');
  const prefix = elements.find(n => n.localName === 'input' && n.value === '!');
  prefix.value = '?'; await fire(prefix, 'input');
  await fire(elements.find(n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  const restoredSource = elements.find(n => n.localName === 'select' && Array.from(n.options).some(option => option.textContent === 'Select a source server'));
  const restoredSection = elements.find(n => n.localName === 'select' && Array.from(n.options).some(option => option.value === 'all'));
  assert.equal(restoredSource.value, app.state.guilds[1].id);
  assert.equal(restoredSection.value, 'settings', 'unrelated save must not broaden the selected copy scope');
  copy = elements.find(n => n.localName === 'button' && n.textContent === 'Copy');
  await fire(copy, 'click', {});
  assert.equal(calls.some(c => c.opts.method === 'POST' && c.url.endsWith('/copy')), false,
    'declining the confirmation must send no copy request');
  assert.deepEqual(prompts, ['Copy settings from Second?']);

  allowCopy = true;
  await fire(copy, 'click', {});
  const sent = calls.find(c => c.opts.method === 'POST' && c.url.endsWith('/copy'));
  assert.equal(JSON.parse(sent.opts.body).from_enrollment_id, 'selected-source');
  assert.deepEqual(JSON.parse(sent.opts.body).sections, ['settings']);
  assert.equal(sent.opts.headers['x-jmodguard-enrollment'], 'destination');
  assert.equal(calls.filter(c => c.url.includes('987654321098765433')).length, 1, 'copy must not refresh the selected source token');
});

const actionPath = '/api/guilds/987654321098765432/unban';

test('lost save acknowledgement retains identity across reload and only looks up the original save', async () => {
  const calls = [], session = new Map();
  const path = '/api/guilds/987654321098765432/badwords';
  const first = harness(async (_, opts) => { calls.push(opts); throw new Error('lost response'); }, new Map(), session);
  first.app.state.config = { enrollment_id: 'membership' };
  await assert.rejects(first.app.api(path, 'POST', {pattern: 'once', scope: 'guild'}), /lost response/);
  assert.equal(session.size, 1);
  const next = harness(async (_, opts) => { calls.push(opts); return response({ok: true, id: 7}); }, new Map(), session);
  next.app.state.config = { enrollment_id: 'membership' };
  const saved = await next.app.api(path, 'POST', {scope: 'guild', pattern: 'once'});
  assert.equal(saved.id, 7);
  assert.match(calls[0].headers['x-jmodguard-save'], /^[0-9a-f]{64}$/);
  assert.equal(calls[1].headers['x-jmodguard-save'], calls[0].headers['x-jmodguard-save']);
  assert.equal(calls[0].headers['x-jmodguard-save-lookup'], '0');
  assert.equal(calls[1].headers['x-jmodguard-save-lookup'], '1');
  assert.equal(session.size, 0);
});

test('pending save preserves the draft and retry queries the result', async () => {
  const calls = [];
  const word = {id: 8, guild_id: '987654321098765432', pattern: 'pending', note: null};
  const config = {enrollment_id: 'membership', settings: {}, rules: [], commands: [], log_channels: [], badwords: []};
  const h = harness(async (url, opts) => {
    if (url.endsWith('/config')) return response({...config, badwords: [word]});
    calls.push(opts);
    return calls.length === 1
      ? {ok: true, status: 202, headers: {get: () => null}, text: async () => JSON.stringify({code: 'save_pending', error: 'Save accepted and still pending. Retry to check its result.'})}
      : response({ok: true, id: 8});
  });
  h.app.state.config = config;
  h.app.state.tab = 'badwords';
  h.app.renderTab();
  const pattern = h.document.querySelector('textarea');
  pattern.value = 'pending'; await fire(pattern, 'input');
  const add = () => [...h.document.querySelectorAll('button')].find(button => button.textContent === 'Add');
  await fire(add(), 'click');
  assert.equal(h.document.querySelector('textarea').value, 'pending');
  assert.equal(h.app.isDirty(), true);
  assert.match(h.toast().textContent, /accepted and still pending/);
  assert.doesNotMatch(h.toast().textContent, /added|failed/i);
  assert.equal(h.session.size, 1);
  await fire(add(), 'click');
  assert.equal(h.app.state.config.badwords.length, 1);
  assert.equal(h.app.state.config.badwords[0].id, 8);
  assert.equal(calls[1].headers['x-jmodguard-save-lookup'], '1');
});

test('retrieved save refreshes configuration instead of appending its old patch again', async () => {
  const session = new Map(), path = '/api/guilds/987654321098765432/badwords';
  const first = harness(async () => {throw new Error('lost');}, new Map(), session);
  first.app.state.config = {enrollment_id: 'membership'};
  await assert.rejects(first.app.api(path, 'POST', {words: 'once', scope: 'guild', note: null}));
  const word = {id: 7, guild_id: '987654321098765432', pattern: 'once', note: null};
  const config = {enrollment_id: 'membership', settings: {}, rules: [], commands: [], log_channels: [], badwords: [word]};
  let reads = 0;
  const h = harness(async (url) => {
    if (url.endsWith('/config')) {reads++; return response(config);}
    return response({ok: true, id: 7, config_patch: {kind: 'badword', operation: 'add', value: word}});
  }, new Map(), session);
  h.app.state.config = structuredClone(config);
  h.app.state.tab = 'badwords';
  h.app.renderTab();
  const pattern = h.document.querySelector('textarea');
  pattern.value = 'once'; await fire(pattern, 'input');
  const add = [...h.document.querySelectorAll('button')].find(button => button.textContent === 'Add');
  await fire(add, 'click');
  await settle();
  assert.equal(reads, 1, 'a historical acknowledgement must refresh the current configuration');
  assert.equal(h.app.state.config.badwords.length, 1);
  assert.equal(h.app.state.config.badwords[0].id, 7);
});

test('retrieved pre-apply expiry settles the save identity but uncertain failures retain it', async () => {
  const calls = [], path = '/api/guilds/987654321098765432/badwords';
  const h = harness(async (_, opts) => {
    calls.push(opts);
    if (calls.length === 1) throw new Error('lost acknowledgement');
    if (calls.length === 2) return {ok: false, status: 409, headers: {get: () => null}, text: async () => JSON.stringify({code: 'save_expired', error: 'Save expired before it was applied.'})};
    return response({ok: true, id: 9});
  });
  h.app.state.config = {enrollment_id: 'membership'};
  const save = () => h.app.api(path, 'POST', {scope: 'guild', pattern: 'once'});
  await assert.rejects(save(), /lost acknowledgement/);
  assert.equal(h.session.size, 1);
  await assert.rejects(save(), /expired/);
  assert.equal(h.session.size, 0, 'the definitive non-applied result settles the identity');
  await save();
  assert.deepEqual(calls.map(c => c.headers['x-jmodguard-save-lookup']), ['0', '1', '0']);
  assert.equal(calls[0].headers['x-jmodguard-save'], calls[1].headers['x-jmodguard-save']);
  assert.notEqual(calls[1].headers['x-jmodguard-save'], calls[2].headers['x-jmodguard-save']);
});

test('an unclassified save failure retains identity even when its message says expired', async () => {
  const calls = [];
  const h = harness(async (_, opts) => {
    calls.push(opts);
    return {ok: false, status: 400, headers: {get: () => null}, text: async () => JSON.stringify({error: 'request expired'})};
  });
  const save = () => h.app.api('/api/guilds/987654321098765432/badwords', 'POST', {pattern: 'once'});
  await assert.rejects(save(), /expired/);
  await assert.rejects(save(), /expired/);
  assert.equal(h.session.size, 1);
  assert.deepEqual(calls.map(c => c.headers['x-jmodguard-save-lookup']), ['0', '1']);
  assert.equal(calls[0].headers['x-jmodguard-save'], calls[1].headers['x-jmodguard-save']);
});

test('save identity cannot move to a replacement membership or dispatch without storage', async () => {
  const session = new Map();
  const path = '/api/guilds/987654321098765432/badwords';
  const first = harness(async () => {throw new Error('lost');}, new Map(), session);
  first.app.state.config = {enrollment_id: 'old'};
  await assert.rejects(first.app.api(path, 'POST', {pattern: 'once'}));
  let calls = 0;
  const next = harness(async () => {calls++;}, new Map(), session, () => false);
  next.app.state.config = {enrollment_id: 'replacement'};
  await assert.rejects(next.app.api(path, 'POST', {pattern: 'once'}), /not submitted/);
  assert.equal(calls, 0);
  const blocked = harness(async () => {calls++;}, new Map(), {get() {throw new Error('disabled');}});
  blocked.app.state.config = {enrollment_id: 'membership'};
  await assert.rejects(blocked.app.api(path, 'POST', {pattern: 'once'}), /session storage/);
  assert.equal(calls, 0);
});

test('lost action acknowledgment reuses request and membership across reload', async () => {
  const calls = [], session = new Map();
  const first = harness(async (_,opts) => { calls.push(opts); throw new Error('lost response'); }, new Map(), session);
  first.app.state.config = { enrollment_id:'membership' };
  await assert.rejects(first.app.submitBotAction(actionPath, 'POST', {user_id:'99',reason:'test'}), /lost response/);
  assert.equal(session.size,1);
  const next = harness(async (_,opts) => { calls.push(opts); return response(queuedAction()); },new Map(),session);
  next.app.state.config = { enrollment_id:'membership' };
  await next.app.submitBotAction(actionPath,'POST',{reason:'test',user_id:'99'});
  assert.equal(JSON.parse(calls[0].body).request_id, JSON.parse(calls[1].body).request_id);
  assert.equal(calls[1].headers['x-jmodguard-enrollment'],'membership');
  assert.equal(session.size,0);
  assert.match(next.toast().textContent,/queued/);
  assert.doesNotMatch(next.toast().textContent,/completed|Unbanned/);
});

test('saved action cannot move to replacement membership; clearing never submits', async () => {
  const session = new Map();
  const first = harness(async () => { throw new Error('lost'); },new Map(),session);
  first.app.state.config = { enrollment_id:'old' };
  await assert.rejects(first.app.submitBotAction(actionPath,'POST',{user_id:'99'}));
  for (const accept of [false,true]) {
    let calls=0;
    const next=harness(async()=>{calls++; return response(queuedAction());},new Map(),session,()=>accept);
    next.app.state.config={enrollment_id:'replacement'};
    await assert.rejects(next.app.submitBotAction(actionPath,'POST',{user_id:'99'}),/not submitted/);
    assert.equal(calls,0);
    assert.equal(session.size,accept?0:1);
  }
});

test('expired or invalid action recovery clears only after explicit acknowledgment', async () => {
  for (const [status,code] of [[410,'action_request_expired'],[400,'action_request_invalid'],[409,'action_enrollment_changed']]) {
    let calls=0;
    const h=harness(async()=>{calls++;return {ok:false,status,headers:{get:()=>null},text:async()=>JSON.stringify({error:'rejected',code})};});
    h.app.state.config={enrollment_id:'membership'};
    await assert.rejects(h.app.submitBotAction(actionPath,'POST',{user_id:'99'}),/Saved request cleared/);
    assert.equal(calls,1);
    assert.equal(h.session.size,0);
  }
});

test('invalid action acknowledgments retain request identity; unavailable storage prevents dispatch', async () => {
  for (const job of [{}, {...queuedAction(),enrollment_id:'other'}, {...queuedAction(),guild_id:'other'}, {...queuedAction(),actor_id:'other'}]) {
    const h=harness(async()=>response(job));
    h.app.state.config={enrollment_id:'membership'};
    await assert.rejects(h.app.submitBotAction(actionPath,'POST',{user_id:'99'}),/acknowledgment was invalid/);
    assert.equal(h.session.size,1);
  }
  let calls=0;
  const h=harness(async()=>{calls++;},new Map(),{get(){throw new Error('disabled');}});
  h.app.state.config={enrollment_id:'membership'};
  await assert.rejects(h.app.submitBotAction(actionPath,'POST',{user_id:'99'}),/session storage/);
  assert.equal(calls,0);
});

test('actions refresh only on demand and cancellation includes membership', async () => {
  const calls=[];
  const h=harness(async(url,opts)=>{calls.push({url,opts});return response(opts.method==='DELETE'?{ok:true}:[queuedAction()]);});
  h.app.state.config={enrollment_id:'membership'};
  h.app.tabActions();
  await settle();
  assert.equal(calls.length,1);
  assert.equal(calls[0].opts.method,'POST');
  assert.equal(calls[0].opts.headers['x-jmodguard-enrollment'],'membership');
  const notes=h.elements.find(n=>n.localName==='details'&&n.classList.contains('good-to-know'));
  assert.equal(notes.open,false);
  assert.match(textOf(notes),/Cancel stops requests that haven't started/);
  assert.match(textOf(notes),/Force-cancel clears a stuck log-channel request/);
  const cancel=h.elements.find(n=>n.localName==='button'&&n.getAttribute('aria-label')==='Cancel');
  await fire(cancel, 'click', {});
  assert.equal(calls[1].opts.method,'DELETE');
  assert.equal(calls[1].opts.headers['x-jmodguard-enrollment'],'membership');
  assert.equal(calls[2].opts.method,'POST');
  const refresh=h.elements.find(n=>n.localName==='button'&&n.textContent==='Refresh');
  await fire(refresh, 'click', {});
  assert.equal(calls.length,4);
});

test('claimed and stuck log-channel actions expose recovery cancel', async () => {
  const jobs = [
    queuedAction('claimed'),
    { ...queuedAction('running'), id: 'unban-run', action: { kind: 'unban', user_id: '99' } },
    { ...queuedAction('running'), id: 'log-run', action: { kind: 'set_log_channel', event: 'member_join', channel_id: '1' } },
    { ...queuedAction('uncertain'), id: 'log-unk', action: { kind: 'set_log_channel', event: 'member_ban', channel_id: null } },
    { ...queuedAction('failed'), id: 'failed', action: { kind: 'set_log_channel', event: 'member_leave', channel_id: '1' } },
  ];
  let confirms = 0;
  const calls = [];
  const h = harness(
    async (url, opts) => { calls.push({ url, opts }); return response(opts.method === 'DELETE' ? { ok: true } : jobs); },
    new Map(),
    new Map(),
    () => { confirms += 1; return true; },
  );
  h.app.state.config = { enrollment_id: 'membership' };
  h.app.tabActions();
  await settle();
  const controls = h.elements.filter((n) => n.localName === 'button' && (n.getAttribute('aria-label') === 'Cancel' || n.getAttribute('aria-label') === 'Force cancel'));
  assert.deepEqual(controls.map((n) => n.getAttribute('aria-label')), ['Cancel', 'Force cancel', 'Force cancel']);
  await fire(controls[0], 'click', {});
  assert.equal(confirms, 0);
  assert.equal(calls[1].opts.method, 'DELETE');
  assert.match(calls[1].url, /\/actions\/job$/);
  await fire(controls[1], 'click', {});
  assert.equal(confirms, 1);
  assert.equal(calls[3].opts.method, 'DELETE');
  assert.match(calls[3].url, /\/actions\/log-run$/);
});

test('moderation and member reads send the loaded page membership including query-string routes', async () => {
  const calls = [];
  const h = harness(async (url, opts) => { calls.push({url,opts}); return response({}); });
  h.app.state.config = { enrollment_id: 'page-membership' };
  for (const suffix of ['events?event=member_ban&user=123', 'bans?limit=100', 'stats', 'cases', 'cases/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'case-delete-roles', 'members?q=test-member-1', 'members/10002/history', 'member-sync']) {
    await h.app.api(`/api/guilds/${h.app.state.guildId}/${suffix}`);
    assert.equal(calls.at(-1).opts.headers['x-jmodguard-enrollment'], 'page-membership');
  }
  await h.app.api('/api/guilds/987654321098765433/stats');
  assert.equal(calls.at(-1).opts.headers['x-jmodguard-enrollment'], undefined);
  h.app.state.config = null;
  await h.app.api(`/api/guilds/${h.app.state.guildId}/stats`);
  assert.equal(calls.at(-1).opts.headers['x-jmodguard-enrollment'], undefined);
  assert.equal(calls.length, 11, 'reads must not silently load a new membership');
});

test('individual configuration GETs retain loaded membership without rebinding global or foreign scopes', async () => {
  const calls = [];
  const h = harness(async (url, opts) => { calls.push({url, opts}); return response({}); });
  h.app.state.config = { enrollment_id: 'loaded-config-membership' };
  const routes = ['rules/spam?probe=1', 'badwords', 'commands', 'commands/test', 'templates', 'templates/message_edit', 'logchannels', 'logchannels/message_edit'];
  for (const route of routes) {
    await h.app.api(`/api/guilds/${h.app.state.guildId}/${route}`);
    assert.equal(calls.at(-1).opts.headers['x-jmodguard-enrollment'], 'loaded-config-membership');
  }
  for (const guild of ['0', '987654321098765433']) {
    await h.app.api(`/api/guilds/${guild}/commands`);
    assert.equal(calls.at(-1).opts.headers['x-jmodguard-enrollment'], undefined);
  }
  h.app.state.config = null;
  await h.app.api(`/api/guilds/${h.app.state.guildId}/commands`);
  assert.equal(calls.at(-1).opts.headers['x-jmodguard-enrollment'], undefined);
  assert.equal(calls.length, routes.length + 3);
});

test('log filter saves use the loaded guild enrollment', async () => {
  const calls = [];
  const h = harness(async (url, opts) => { calls.push({ url, opts }); return response({ ignore: { users: ['123'], channels: ['456'] } }); });
  h.app.state.config = { enrollment_id: 'loaded-config-membership' };
  await h.app.api(`/api/guilds/${h.app.state.guildId}/logfilters/message_edit`, 'PUT', { users: ['123'], channels: ['456'] });
  assert.equal(calls[0].opts.headers['x-jmodguard-enrollment'], 'loaded-config-membership');
  assert.deepEqual(JSON.parse(calls[0].opts.body), { users: ['123'], channels: ['456'] });
});

// Exercise the mounted production editor and inspect its actual configuration PUT.
for (const [id, params, fields, expected] of [
  ['mention_spam', {window_secs: 10, max_mentions_in_window: 5, max_everyone_mentions: 0},
    [['Window (seconds)', '12'], ['Maximum mentions in window', '7']],
    {window_secs: 12, max_mentions_in_window: 7}],
  ['new_member_url', {grace_secs: 120}, [['Seconds after joining', '180']], {grace_secs: 180}],
  ['badword', {legacy_setting: true}, [], {legacy_setting: true}],
  ['invite', {allowlist_codes: ['Old-Code'], allowlist_guilds: ['9007199254740993']},
    [['Allowed invite codes (comma-separated)', ' New-Code, second-code, , ']],
    {allowlist_codes: ['New-Code', 'second-code']}],
  ['velocity', {window_secs: 10, max_messages: 8},
    [['Window (seconds)', '15'], ['Maximum messages in window', '1023']],
    {window_secs: 15, max_messages: 1023}],
  ['account_age', {min_age_days: 3}, [['Minimum account age (days)', '5']], {min_age_days: 5}],
]) {
  test(`built-in ${id} saves typed detection fields without a JSON editor`, async () => {
    const calls = [];
    const h = harness(async (url, options) => {
      if (options.method === 'PUT') calls.push({url, body: JSON.parse(options.body)});
      return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: []});
    });
    const action = {at: 1, action: 'warn', duration_minutes: 0, delete_days: 0, reason: 'Keep reason'};
    const modal = await h.app.editRule({name: id, rule_id: id, effective: {
      enabled: true, dry_run: true, params, actions: [action], skip_moderators: true,
      whitelist_roles: ['9007199254740993'], whitelist_channels: ['9007199254740995'],
      whitelist_users: ['9007199254740997'], include_channels: ['9007199254740999'],
    }});
    assert.doesNotMatch(textOf(modal), /Parameters \(JSON\)/);
    assert.equal(modal.querySelector('textarea'), null);
    assert.ok(modal.querySelector('.escalation-step'), 'escalation rules show strike rows');
    const save = findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save');
    for (const [label, value] of fields) {
      const labelNode = findNode(modal, n => n.localName === 'label' && textOf(n) === label);
      const input = labelNode?.control;
      assert.ok(input, label);
      assert.equal(input.type, id === 'invite' ? 'text' : 'number');
      if (label === 'Maximum messages in window') {
        assert.equal(input.max, '1023');
        input.value = '1024';
        await fire(input, 'input');
        await fire(save, 'click');
        assert.equal(calls.length, 0, 'oversized count must not reach the API');
        assert.match(textOf(h.document.body), /Maximum messages in window must be 0–1023/);
      }
      input.value = value;
      await fire(input, 'input');
    }
    const enabled = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Enabled').control;
    await fire(enabled, 'change', {target: {checked: false}});
    const dryRun = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Dry-run (log only)').control;
    await fire(dryRun, 'change', {target: {checked: false}});
    await fire(save, 'click');
    assert.equal(calls.length, 1);
    assert.equal(calls[0].url, `/api/guilds/${h.app.state.guildId}/rules/${id}`);
    assert.equal(calls[0].body.scope, 'guild');
    assert.equal(calls[0].body.replace_velocity_limit, id === 'velocity' ? true : undefined);
    const saved = calls[0].body.data;
    assert.deepEqual(saved.params, expected);
    assert.deepEqual(saved.actions, [action]);
    assert.equal(saved.enabled, false);
    assert.equal(saved.dry_run, false);
    assert.equal(saved.skip_moderators, true);
    for (const key of ['whitelist_roles', 'whitelist_channels', 'whitelist_users', 'include_channels']) {
      assert.deepEqual(saved[key], {
        whitelist_roles: ['9007199254740993'], whitelist_channels: ['9007199254740995'],
        whitelist_users: ['9007199254740997'], include_channels: ['9007199254740999'],
      }[key]);
    }
  });
}

test('velocity editor keeps an unchanged legacy limit but refuses a new one above 1023', async () => {
  const calls = [];
  const h = harness(async (url, options) => {
    if (options.method === 'PUT') {
      calls.push({url, body: JSON.parse(options.body)});
      // The first save fails, so the server still stores the legacy limit.
      if (calls.length === 1) return {ok: false, status: 400, headers: {get: () => null}, text: async () => JSON.stringify({error: 'save failed'})};
    }
    return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: []});
  });
  const modal = await h.app.editRule({name: 'Message velocity', rule_id: 'velocity', effective: {
    enabled: true, dry_run: false, params: {window_secs: 10, max_messages: 5000},
    actions: [{at: 1, action: 'delete'}],
  }});
  const control = (label) => findNode(modal, n => n.localName === 'label' && textOf(n) === label).control;
  const save = findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save');
  const max = control('Maximum messages in window');
  max.value = '5001';
  await fire(max, 'input');
  await fire(save, 'click');
  assert.equal(calls.length, 0, 'a new oversized count must not reach the API');
  assert.match(textOf(h.document.body), /Maximum messages in window must be 0–1023/);

  // A failed save of a valid limit leaves the stored legacy limit in place.
  max.value = '1000';
  await fire(max, 'input');
  await fire(save, 'click');
  assert.equal(calls.length, 1);
  assert.equal(calls[0].body.data.params.max_messages, 1000);
  assert.equal(calls[0].body.replace_velocity_limit, true);

  max.value = '5000';
  await fire(max, 'input');
  const windowInput = control('Window (seconds)');
  windowInput.value = '15';
  await fire(windowInput, 'input');
  await fire(save, 'click');
  assert.equal(calls.length, 2);
  assert.deepEqual(calls[1].body.data.params, {window_secs: 15, max_messages: 5000});
  assert.equal(calls[1].body.replace_velocity_limit, undefined);
});

for (const legacy of [2 ** 53, 5000.5, '1', 1]) test(`velocity editor keeps an untouched legacy limit ${JSON.stringify(legacy)}`, async () => {
  const calls = [];
  const h = harness(async (url, options) => {
    if (options.method === 'PUT') calls.push({url, body: JSON.parse(options.body)});
    return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: []});
  });
  const modal = await h.app.editRule({name: 'Message velocity', rule_id: 'velocity', effective: {
    enabled: true, dry_run: false, params: {window_secs: 10, max_messages: legacy},
    actions: [{at: 1, action: 'delete'}],
  }});
  const control = (label) => findNode(modal, n => n.localName === 'label' && textOf(n) === label).control;
  const windowInput = control('Window (seconds)');
  windowInput.value = '15';
  await fire(windowInput, 'input');
  await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
  assert.equal(calls.length, 1);
  assert.deepEqual(calls[0].body.data.params, {window_secs: 15, max_messages: legacy});
  assert.equal(calls[0].body.replace_velocity_limit, undefined);
});

test('velocity promotion marks a replacement of the original browser number', async () => {
  let saved;
  const h = harness(async (_url, options) => {
    if (options.method === 'PUT') saved = JSON.parse(options.body);
    return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: []});
  });
  h.app.state.me.is_bot_owner = true;
  const effective = {
    enabled: true, dry_run: false, params: {window_secs: 10, max_messages: 1},
    actions: [{at: 1, action: 'delete'}],
  };
  const modal = await h.app.editRule({
    name: 'Message velocity', rule_id: 'velocity', effective, guild_override: effective,
  });
  const control = (label) => findNode(modal, n => n.localName === 'label' && textOf(n) === label).control;
  control('Applies to').value = 'global';
  const limit = control('Maximum messages in window');
  limit.value = '1';
  await fire(limit, 'input');
  await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
  assert.equal(saved.scope, 'global');
  assert.equal(saved.clear_guild_override, true);
  assert.equal(saved.replace_velocity_limit, true);
  assert.equal(saved.data.params.max_messages, 1);
});

for (const params of [{allowlist_guilds: ['9007199254740993']}, {allowlist_codes: []}]) {
  test(`invite editor saves an empty code list from ${Object.keys(params)[0]}`, async () => {
    let saved;
    const h = harness(async (_url, options) => {
      if (options.method === 'PUT') saved = JSON.parse(options.body).data;
      return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: []});
    });
    const modal = await h.app.editRule({name: 'Invite links', rule_id: 'invite', effective: {
      enabled: true, dry_run: true, params, actions: [{at: 1, action: 'delete'}],
    }});
    const input = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Allowed invite codes (comma-separated)')?.control;
    assert.ok(input);
    assert.equal(input.value, '', 'legacy guild IDs must never become invite codes');
    await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
    assert.deepEqual(saved.params, {allowlist_codes: []});
  });
}

for (const id of ['mention_spam', 'velocity']) {
  test(`built-in ${id} window bounds reject invalid saves and accept endpoints`, async () => {
    const calls = [];
    const h = harness(async (_url, options) => {
      if (options.method === 'PUT') calls.push(JSON.parse(options.body));
      return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: []});
    });
    for (const value of ['0', '601', '1', '600']) {
      const modal = await h.app.editRule({name: id, rule_id: id, effective: {
        enabled: true, dry_run: true, params: {}, actions: [{at: 1, action: 'log'}],
      }});
      const input = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Window (seconds)')?.control;
      assert.equal(input.min, '1');
      assert.equal(input.max, '600');
      input.value = value;
      await fire(input, 'input');
      const before = calls.length;
      await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
      if (['0', '601'].includes(value)) {
        assert.equal(calls.length, before, 'invalid window must not reach the API');
        assert.match(textOf(h.document.body), /1–600 seconds/);
        await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Cancel'), 'click');
      } else {
        assert.equal(calls.length, before + 1);
        assert.equal(calls.at(-1).data.params.window_secs, Number(value));
      }
    }
  });
}

for (const [stored, expected] of [
  ['broken', []], [true, []], [{code: 'object'}, []],
  [['keep', 123, null, false, {}, ['nested'], 'second'], ['keep', 'second']],
]) {
  test(`invite editor recovers malformed allowlist ${JSON.stringify(stored)}`, async () => {
    const calls = [];
    const h = harness(async (_url, options) => {
      if (options.method === 'PUT') calls.push(JSON.parse(options.body));
      return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: []});
    });
    const modal = await h.app.editRule({name: 'Invite links', rule_id: 'invite', effective: {
      enabled: true, dry_run: true, params: {allowlist_codes: stored}, actions: [{at: 1, action: 'log'}],
    }});
    const input = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Allowed invite codes (comma-separated)')?.control;
    assert.equal(input.value, expected.join(', '));
    await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
    assert.deepEqual(calls[0].data.params.allowlist_codes, expected);
  });
}

test('built-in numeric detection fields reject empty, negative and fractional values', async () => {
  const calls = [];
  const h = harness(async (_url, options) => {
    if (options.method === 'PUT') calls.push(JSON.parse(options.body));
    return response({settings: {}, rules: [], commands: [], log_channels: [], badwords: []});
  });
  const modal = await h.app.editRule({name: 'Account age', rule_id: 'account_age', effective: {
    enabled: true, dry_run: true, params: {}, actions: [{at: 1, action: 'log'}],
  }});
  const input = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Minimum account age (days)')?.control;
  assert.ok(input);
  assert.equal(input.value, '3', 'missing keys use the bot default');
  for (const value of ['', '-1', '1.5', '9007199254740992']) {
    input.value = value;
    await fire(input, 'input');
    await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
    assert.equal(calls.length, 0, `invalid numeric value ${value} must not be sent`);
  }
  input.value = '0';
  await fire(input, 'input');
  await fire(findNode(modal, n => n.localName === 'button' && textOf(n) === 'Save'), 'click');
  assert.deepEqual(calls[0].data.params, {min_age_days: 0});
});

test('image rule UI can save test mode or delete-and-ban', async () => {
  const calls=[];
  const h=harness(async (url, options) => {
    if (options.method === 'PUT') calls.push(JSON.parse(options.body));
    return response({ settings:{}, rules:[], commands:[], log_channels:[], badwords:[] });
  });
  const legacy={ name:'Images', rule_id:'attachment_flood', effective:{ enabled:true, dry_run:false, params:{min_channels:2,min_attachments:2,window_secs:60,min_messages:2}, actions:[{at:1,action:'ban'}] } };
  assert.match(textOf(h.app.ruleCard(legacy)), /inactive/);
  const modal=await h.app.editRule(legacy);
  assert.equal(modal.querySelector('.escalation-step'), null, 'no strike ladder');
  const dryRun = findNode(modal,n=>n.localName==='label' && textOf(n).includes('Dry-run (log only)'));
  assert.equal(findNode(dryRun,n=>n.localName==='input').checked,true);
  const save=findNode(modal,n=>n.textContent === 'Save');
  await fire(save, 'click', {});
  assert.equal(calls.length,1);
  assert.equal(calls[0].data.dry_run,true);
  assert.deepEqual(calls[0].data.params,{mode:'exact_image_test',min_channels:2,min_attachments:2,window_secs:60});
  assert.deepEqual(calls[0].data.actions.map(a=>a.action),['log']);
  assert.equal(h.app.spamConfigured('attachment_flood', calls[0].data),true);
  assert.match(textOf(h.app.ruleCard({name:'Images',rule_id:'attachment_flood',effective:calls[0].data})), /dry-run/);
  assert.doesNotMatch(textOf(h.app.ruleCard({name:'Images',rule_id:'attachment_flood',effective:calls[0].data})), /log-only test/);
  calls[0].data.params.min_channels=1;
  assert.equal(h.app.spamConfigured('attachment_flood', calls[0].data),false);
  const punish=await h.app.editRule({name:'Images',rule_id:'attachment_flood',effective:{enabled:true,dry_run:true,params:{mode:'exact_image_test',min_channels:3,min_attachments:2,window_secs:60},actions:[{action:'log'}]}});
  const dryRunToggle = findNode(punish,n=>n.localName==='label' && textOf(n).includes('Dry-run (log only)'));
  findNode(dryRunToggle,n=>n.localName==='input' && n.getAttribute("type")==='checkbox').checked = false;
  await fire(findNode(punish,n=>n.textContent === 'Save'), 'click', {});
  assert.equal(calls.at(-1).data.dry_run,false);
  assert.equal(calls.at(-1).data.params.mode,'exact_image');
  assert.deepEqual(calls.at(-1).data.actions.map(a=>a.action),['delete','ban']);
  const back=await h.app.editRule({name:'Images',rule_id:'attachment_flood',effective:calls.at(-1).data});
  const backToggle = findNode(back,n=>n.localName==='label' && textOf(n).includes('Dry-run (log only)'));
  assert.equal(findNode(backToggle,n=>n.localName==='input').checked,false);
  findNode(backToggle,n=>n.localName==='input').checked=true;
  await fire(findNode(back,n=>n.textContent==='Save'), 'click', {});
  assert.equal(calls.at(-1).data.dry_run,true);
  assert.equal(calls.at(-1).data.params.mode,'exact_image_test');
  assert.deepEqual(calls.at(-1).data.actions.map(a=>a.action),['log']);
});
