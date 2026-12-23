import {
  findNode,
  fire,
  fixtureClockEpoch,
  harness,
  response,
  settle,
  textOf,
} from '../frontend-state-harness.mjs';
import assert from '../frontend-test-assert.mjs';

export async function runMemberPoll(h, delay = 10000) {
  const pending = [...h.timers].find(([, timer]) => timer.delay === delay);
  assert(pending, 'expected a visible Members status poll');
  h.timers.delete(pending[0]);
  h.advanceTime(pending[1].delay);
  await pending[1].fn();
  await settle();
}

// #871: a member picker search starts once typing settles for the list search delay.
export const memberSearchTimers = h => [...h.timers].filter(([, timer]) => timer.delay === 300);

export async function settleMemberSearch(h) {
  const pending = memberSearchTimers(h);
  assert.equal(pending.length, 1, 'one member search waits for typing to settle');
  const [[id, timer]] = pending;
  h.timers.delete(id);
  h.advanceTime(timer.delay);
  // The read may be held open by the test, so start it without waiting for it.
  timer.fn();
  await settle();
}

// #625: the Bans page opens the way the sidebar does, so its dialog has the application view.
export async function bansView(h) {
  h.app.state.config ??= { enrollment_id: 'membership' };
  h.app.navigate('bans');
  await settle();
  return h.document.querySelector('#content');
}

export const banRows = () => ({
  bans: [
    { id: 3, user_id: '9007199254740993', user_name: 'test-user-1', user_display_name: 'Test-User-1', moderator_id: '9007199254740995', moderator_name: 'test-mod-1', active: true, reason: 'Spamming invites', created_at: '2020-01-01T12:00:00Z',
      edited_reason: 'Spamming invite links in #general', reason_edited_by: '9007199254740995', reason_edited_at: '2020-01-03T12:00:00Z' },
    { id: 2, user_id: '9007199254740997', user_name: null, user_display_name: null, moderator_id: null, moderator_name: null, active: true, reason: '[automod:spam_burst] Repeated messages', created_at: '2020-01-02T12:00:00Z' },
    { id: 1, user_id: '9007199254740999', user_name: null, user_display_name: null, moderator_id: null, moderator_name: null, active: false, reason: 'No reason provided', created_at: '2020-01-02T12:00:00Z' },
  ],
  names: { '9007199254740997': { display_name: 'Directory-Name', username: 'directory-user' } },
});

// This server has one enabled rule, one enabled command and one routed log channel.
export const configuredDashboard = () => ({
  settings: { prefix: '!', bot_name: 'Guard' },
  rules: [{ rule_id: 'mention_spam', effective: { enabled: true, dry_run: false } }, { rule_id: 'invites', effective: { enabled: false, dry_run: true } }],
  commands: [{ name: 'ban', effective: { enabled: true } }, { name: 'warn', effective: { enabled: false } }],
  log_channels: [{ event: 'message_delete', effective: '123456789012345678' }, { event: 'member_join', effective: '0' }],
  badwords: [{ pattern: 'a' }, { pattern: 'b' }, { pattern: 'c' }],
});

export const ANALYTICS_CONFIG = { settings: { prefix: '!', bot_name: '' }, rules: [{ rule_id: 'spam', name: 'Spam filter' }], commands: [], log_channels: [], badwords: [], enrollment_id: 'enroll-token' };

export function analyticsDays(count, fill = () => ({})) {
  const today = new Date(fixtureClockEpoch());
  return Array.from({ length: count }, (_, i) => {
    const day = new Date(Date.UTC(today.getUTCFullYear(), today.getUTCMonth(), today.getUTCDate() - (count - 1 - i))).toISOString().slice(0, 10);
    return { day, warns: 0, bans: 0, automod: 0, mod_actions: 0, timeouts: 0, joins: 0, leaves: 0, ...fill(i) };
  });
}

export function analyticsSummary(days = 30, overrides = {}) {
  return {
    window_days: days,
    series: analyticsDays(days, (i) => (i === days - 1 ? { warns: 3, bans: 1, automod: 5, mod_actions: 2, timeouts: 1, joins: 9, leaves: 4 } : {})),
    previous: { warns: 2, bans: 1, automod: 7, mod_actions: 2, timeouts: 0, joins: 4, leaves: 4 },
    top_rules: [{ key: 'spam', count: 4 }, { key: 'attachment_flood', count: 1 }],
    mod_action_kinds: [{ key: 'ban', count: 2 }],
    moderators: [{ moderator_id: '123', count: 1, name: 'Moderator One' }, { moderator_id: '9007199254740993', count: 1 }],
    heatmap: [[1, 14, 5], [3, 2, 1]],
    members: { current: 4321, banned: 12, known: 4500, coverage: 'complete' },
    ...overrides,
  };
}

export const kpi = (panel, label) => [...panel.querySelectorAll('.an-kpi')].find((tile) => tile.querySelector('.an-kpi-label').textContent === label);

export const kpiValue = (panel, label) => kpi(panel, label).querySelector('.an-kpi-value').textContent;

export function assertEnforcementScale(chart) {
  for (const row of chart.querySelectorAll('.an-row')) {
    const bars = [...row.querySelectorAll('.an-bar')];
    const max = row.querySelector('.an-axis-value');
    const zero = row.querySelector('.an-axis-min');
    if (!bars.length) {
      assert.equal(max, null);
      assert.equal(zero, null);
      continue;
    }
    const barTop = Math.min(...bars.map(bar => Number(bar.getAttribute('y'))));
    assert.ok(Math.abs(Number(max.getAttribute('y')) - barTop) < 0.01,
      `${row.querySelector('.an-axis-label').textContent}: maximum aligns with the top of the tallest bar`);
    assert.equal(zero.textContent, '0');
    assert.equal(Number(zero.getAttribute('y')), Number(row.querySelector('.an-baseline').getAttribute('y1')),
      'zero aligns with the baseline');
  }
}

export const flushMembers = settle;

export function memberView(h, enrollmentId = 'membership') {
  h.app.state.config = { enrollment_id: enrollmentId };
  h.app.state.tab = 'members';
  return h.app.tabMembers();
}

// A visible filter label must name its control through the DOM association.
export function memberLabelled(panel, text) {
  const label = findNode(panel, n => n.localName === 'label' && n.firstChild?.textContent === text);
  assert(label, `missing visible label ${text}`);
  const control = label.control;
  assert(control, `label ${text} is not associated with a control`);
  assert.equal(control.getAttribute('aria-labelledby')?.split(' ').includes(label.id) || control.labels?.[0] === label, true);
  return control;
}

export function settingsHarness() {
  const calls = [];
  const cfg = { settings: { prefix: '!', bot_name: 'Guard', retention_days: 30 }, settings_override: { prefix: '!', retention_days: 30 }, global_settings: { prefix: '/' } };
  const h = harness(async (url, options) => {
    const body = options.body ? JSON.parse(options.body) : null;
    calls.push({ url, method: options.method, body });
    if (options.method === 'PUT' && url.endsWith('/settings')) {
      if (Object.hasOwn(body, 'prefix')) cfg.settings.prefix = body.prefix ?? cfg.global_settings.prefix;
      if (Object.hasOwn(body, 'bot_name')) cfg.settings.bot_name = body.bot_name;
      return response({
        nickname_queued: false,
        config_patch: {
          kind: 'settings', scope: 'guild', settings: cfg.settings,
          prefix_present: Object.hasOwn(body, 'prefix'), prefix: body.prefix,
          bot_name_present: Object.hasOwn(body, 'bot_name'), bot_name: body.bot_name,
          sync_nickname: false,
          nickname_reconcile: Object.hasOwn(body, 'bot_name')
            ? { state: 'pending', attempt_count: 0, next_attempt_at: 0, last_error_code: null, last_error: null, last_error_at: null }
            : null,
        },
      });
    }
    if (url.endsWith('/access-roles?include_case_delete_roles=true')) return response({ roles: [], case_delete_roles: [], revision: 'r1' });
    return response(cfg);
  });
  h.app.state.config = cfg;
  h.app.state.tab = 'settings';
  h.app.tabSettings();
  const inputs = h.elements.filter(n => n.localName === 'input');
  const save = h.elements.find(n => n.localName === 'button' && n.textContent === 'Save');
  return { ...h, calls, inputs, save };
}

export async function ruleSaveHarness({ scope = 'global', override = false, legacyAck = false } = {}) {
  const calls = [];
  const failures = { put: false, lost: false, refresh: false };
  let receipt;
  let globalRule = { name: 'Mention spam', description: '', enabled: true, dry_run: true, params: {}, actions: [{ at: 1, action: 'warn', duration_minutes: 0, delete_days: 0, reason: '' }], whitelist_roles: [], whitelist_channels: [], whitelist_users: [], skip_moderators: false, include_channels: [], log_automod: true, open_case: true };
  let guildRule = override ? structuredClone(globalRule) : null;
  const snapshot = () => ({ rules: [{
    rule_id: 'mention_spam', name: 'Mention spam', global: globalRule,
    guild_override: guildRule, effective: guildRule || globalRule,
  }] });
  const h = harness(async (url, options) => {
    if (url.endsWith('/server-names')) return response({ roles: [], channels: [] });
    const body = options.body && JSON.parse(options.body);
    calls.push({ url, method: options.method, body, headers: options.headers });
    if (options.method === 'PUT') {
      if (options.headers['x-jmodguard-save-lookup'] === '1' && receipt) return response(receipt);
      if (failures.put) throw new Error('write refused');
      if (body.scope === 'global') globalRule = body.data;
      else guildRule = body.data;
      if (body.clear_guild_override) guildRule = null;
      receipt = legacyAck ? { ok: true } : { ok: true, config_patch: { kind: 'rule', id: 'mention_spam', scope: body.scope, value: body.data, cleared_guild_override: !!body.clear_guild_override } };
      if (failures.lost) throw new Error('lost acknowledgement');
      return response(receipt);
    } else if (options.method === 'DELETE') {
      guildRule = null;
      return response({ ok: true, config_patch: { kind: 'rule', id: 'mention_spam', scope: 'guild', value: null } });
    } else {
      if (failures.refresh) throw new Error('refresh unavailable');
      return response(snapshot());
    }
  });
  h.app.state.me.is_bot_owner = true;
  h.app.state.config = structuredClone(snapshot());
  h.app.navigate('rules');
  await h.app.editRule(h.app.state.config.rules[0]);
  const content = h.nodes.get('#content');
  const modal = h.document.querySelector('.mantine-Modal-content');
  const scopeInput = findNode(modal, (n) => n.localName === 'select' && Array.from(n.children).some((c) => c.getAttribute("value") === 'global'));
  scopeInput.value = scope;
  const enabled = findNode(modal, (n) => n.getAttribute("type") === 'checkbox');
  const save = findNode(modal, (n) => n.localName === 'button' && n.textContent === 'Save');
  const cancel = findNode(modal, (n) => n.textContent === 'Cancel');
  return { ...h, calls, failures, content, modal, enabled, save, cancel, snapshot, replaceOverride: rule => { guildRule = rule; } };
}

export function queuedAction(state = 'pending') {
  return { id: 'job', guild_id: '987654321098765432', actor_id: '123456789012345678', enrollment_id: 'membership', state, action: {kind:'unban',user_id:'99'} };
}

// #624: case details open in the shared dialog, outside the Cases list's own container.
export const caseDialog = h => h.document.querySelector('.case-view');

// The dialog belongs to the application's main view, so these tests open Cases the way the sidebar does.
export async function casesView(h) {
  h.app.state.config ??= { enrollment_id: 'membership' };
  h.app.navigate('cases');
  await settle();
  return h.document.querySelector('#content');
}

export const pickerLabelled = (modal, label) => findNode(modal, n => n.localName === 'label' && textOf(n) === label).control;

export const pickerChips = (root, label) => [...root.querySelectorAll(`ul.picker-chips[aria-label="${label}"] .picker-chip-text`)].map(textOf);

export const pickerByName = (modal, label) => findNode(modal, n => n.getAttribute?.('aria-label') === label);

export async function chooseOption(select, label) {
  const option = Array.from(select.options).find(node => node.textContent === label);
  assert.ok(option, label);
  select.value = option.value;
  await fire(select, 'input');
  await fire(select, 'change');
}

export const switcherGuilds = [
  { id: '111111111111111111', name: 'Alpha', icon: 'a1b2c3', manage: true, access: 'manage' },
  { id: '222222222222222222', name: 'Bravo', icon: null, manage: true, access: 'manage' },
  { id: '333333333333333333', name: 'Charlie has a very long server name that cannot fit in the sidebar', icon: 'ffee00', manage: true, access: 'manage' },
];

export async function switcherHarness(guilds, confirm = () => true, read) {
  const calls = [];
  const h = harness(async (url, options) => {
    calls.push(`${options?.method || 'GET'} ${url}`);
    if (url.endsWith('/api/me')) return response({ user: { id: '123456789012345678' }, guilds });
    if (url.endsWith('/config')) return response({ enrollment_id: 'membership', settings: { prefix: '!' }, rules: [], commands: [], log_channels: [], badwords: [], templates: [] });
    return read?.(url, options) ?? response({});
  }, new Map(), new Map(), confirm);
  await h.app.init(); await settle();
  const railButtons = () => h.document.querySelectorAll('.sf-rail-guilds .sf-srv-btn');
  return { h, calls, railButtons };
}

export const iconUrl = guild => `https://cdn.discordapp.com/icons/${guild.id}/${guild.icon}.png`;

export function assertAccessible(node) {
  assert.ok(node, 'feedback/recovery control exists');
  for (let ancestor = node; ancestor; ancestor = ancestor.parentElement) {
    assert.notEqual(ancestor.getAttribute('aria-hidden'), 'true');
    assert.notEqual(ancestor.inert, true);
  }
}

// #623: the command editor is a form. These fixtures are the built-in commands as
// src/defaults.rs seeds them, with the saved wire shape of each behavior kind.
export const COMMAND_LOG_EVENTS = ['member_join', 'mod_action', 'plan_executed', 'system', 'voice_join'];

export const commandNames = {
  roles: [
    { id: '987654321098765432', name: '@everyone', color: 0, position: 0, managed: false },
    { id: '9007199254740993', name: 'Moderators', color: 0, position: 3, managed: false },
  ],
  channels: [{ id: '9007199254740995', name: 'mod-chat', kind: 'text', parent_id: null, position: 1 }],
};

export const SHIPPED_PERMISSION = (name) => ['setname', 'prefix', 'template', 'rule', 'logchannel', 'testregex', 'stats'].includes(name) ? 'admin' : ['help', 'about'].includes(name) ? 'everyone' : 'mod';

export const builtinRecord = (effective, extra = {}) => ({ name: effective.name, scope: 'global', builtin: true, min_permission: SHIPPED_PERMISSION(effective.name), guild_override: null, effective, ...extra });

export function commandFixture(name, behavior, extra = {}) {
  return { name, aliases: [], category: 'Moderation', description: `The ${name} command.`, usage: `!${name} <user>`, enabled: true, permission: 'mod',
    roles: [], channels: [], cooldown_secs: 0, behavior: structuredClone(behavior), response: '', log_event: 'mod_action', ...extra };
}

// `ack` answers a command write; `served` is the server's command list in the
// configuration read (crates/api command_config_rows).
export function commandEditorHarness({ owner = false, refuse = 0, commands = [], ack = (body, method) => response(method === 'POST' ? { ok: true, name: body.data.name } : { ok: true }), served = () => [], confirm } = {}) {
  const writes = [];
  const reads = [];
  let refusals = refuse;
  const h = harness(async (url, options) => {
    if (url.endsWith('/server-names')) return response(commandNames);
    if (url.includes('/commands')) {
      const body = JSON.parse(options.body);
      writes.push({ url, method: options.method, body });
      if (refusals > 0) { refusals--; throw new Error('command write refused'); }
      if (options.method === 'DELETE') return response({ ok: true });
      return ack(body, options.method);
    }
    if (url.endsWith('/config')) {
      reads.push(writes.length);
      return response({ enrollment_id: 'page-membership', settings: { prefix: '!' }, rules: [], commands: served(), badwords: [], templates: [], event_types: [], log_channels: COMMAND_LOG_EVENTS.map(event => ({ event })) });
    }
    return response({});
  }, new Map(), new Map(), confirm);
  h.app.state.me.is_bot_owner = owner;
  h.app.state.config = { enrollment_id: 'page-membership', commands, settings: { prefix: '!' }, event_types: [], log_channels: COMMAND_LOG_EVENTS.map(event => ({ event })) };
  h.app.state.tab = 'commands';
  return { h, writes, reads };
}

export function visibility(h, value) {
  h.document.visibilityState = value;
  h.document.dispatchEvent(new h.window.Event('visibilitychange'));
}

export const button = (root, label) => findNode(root, n => n.localName === 'button' && textOf(n) === label);

export const clickButton = (root, label) => fire(button(root, label), 'click');

export async function nav(h, tab) {
  h.app.navigate(tab);
  await settle();
}

export async function setControl(control, value, type = 'input') {
  control.value = value;
  await fire(control, type);
}

// The case-removal roles on Settings: chips with an ID box (#1457).
const caseRoleChips = h => [...h.document.querySelectorAll('ul.picker-chips[aria-label="Delegated case-removal roles"] > li')];
export const caseRoles = h => caseRoleChips(h).map(chip => chip.getAttribute('title')).join();
export async function setCaseRoles(h, ids) {
  for (const chip of caseRoleChips(h)) await fire(chip.querySelector('button'), 'click');
  const box = pickerLabelled(h.document.body, 'Delegated case-removal roles');
  await setControl(box, ids);
  await fire(box, 'keydown', { key: 'Enter' });
}

// #620: visible help is one short idea per line; longer notes wait in a collapsed Good to know.
export function visibleHelp(root) {
  return [...root.querySelectorAll('p')]
    .filter((p) => !p.closest('details:not([open]), [role="tooltip"], table'))
    .map((p) => p.textContent.trim())
    .filter(Boolean);
}

export function assertShortHelp(root, page, maxWords = 20) {
  for (const text of visibleHelp(root)) assert.ok(text.split(/\s+/).length <= maxWords, `${page}: "${text}"`);
  for (const notes of root.querySelectorAll('details.good-to-know')) {
    assert.equal(notes.open, false, `${page}: Good to know starts collapsed`);
    assert.ok(notes.querySelectorAll('li').length > 0, `${page}: Good to know has one note per line`);
  }
}

export const directoryServer = {
  guild_id: '111111111111111111',
  enrollment_id: 'enrollment-a',
  name: 'Alpha',
  icon_hash: 'hash01',
  member_count: 42,
  added_by: '222222222222222222',
  added_by_name: 'Admin Ada',
  joined_at_ns: '1790000000000000000',
  active: true,
};

export function ownerHarness(fetchImpl) {
  const h = harness(fetchImpl);
  h.app.state.me.is_bot_owner = true;
  h.app.state.config = null;
  return h;
}

export const iconAction = (root, label) => findNode(root, n => n.localName === 'button' && n.getAttribute('aria-label') === label);

// #624 case file: fixtures shared by the dialog tests.
export const CASE_ID = 'c'.repeat(32);

export const CASE_SUBJECT = '9007199254740993';

export const CASE_MODERATOR = '9007199254740995';

export const CASE_AUTHOR = '9007199254740997';

export const caseNames = {
  [CASE_SUBJECT]: { display_name: 'Spammy', username: 'spammer' },
  [CASE_MODERATOR]: { display_name: 'Kit Mod', username: 'kit.mod' },
  [CASE_AUTHOR]: { display_name: 'Witness', username: null },
};

export const caseRecord = (extra = {}) => ({
  source: { application: { operation_id: 'd'.repeat(32) } }, action: 'ban', outcome: 'succeeded',
  subject_id: CASE_SUBJECT, actor_id: CASE_MODERATOR, occurred_at_ms: 1790000000000, reason: 'Posted a phishing link',
  evidence: { text: [{ channel_id: '400', message_id: '500', author_id: CASE_AUTHOR, occurred_at_ms: 1789999990000, text: 'free nitro here' }] },
  ...extra,
});

export const caseHistory = [
  { id: 'h1', sequence: '1', entry: { actor_id: CASE_MODERATOR, recorded_at_ms: 1790000100000, body: { note: { text: 'Checked the link.' } } } },
  { id: 'h2', sequence: '2', entry: { actor_id: CASE_MODERATOR, recorded_at_ms: 1790000200000, body: { correction: { outcome: 'failed', reason: { set: 'Phishing' }, explanation: 'Discord refused.' } } } },
  { id: 'h3', sequence: '3', entry: { actor_id: null, recorded_at_ms: 1790000300000, body: { policy: { rule_id: 'invite_spam', revision: '7', description: 'Invite links in 4 channels' } } } },
];

export function caseFixture(overrides = {}) {
  const calls = [];
  const fetchImpl = async (url, options = {}) => {
    calls.push({ url, method: options.method, body: options.body });
    const u = new URL(url, 'https://fixture.test');
    for (const [suffix, handler] of Object.entries(overrides)) if (u.pathname.endsWith(suffix)) return handler(u, options, calls);
    if (u.pathname.endsWith('/server-names')) return response({ roles: [], channels: [{ id: '400', name: 'general', kind: 'text' }] });
    if (u.pathname.endsWith('/history')) return response({ history: caseHistory, names: { [CASE_MODERATOR]: caseNames[CASE_MODERATOR] } });
    if (u.pathname.endsWith('/evidence')) return response({ evidence: [{ id: 'e'.repeat(32), bytes: 2048, channel_id: '400', message_id: '500', attachment_id: '600' }] });
    if (u.pathname.endsWith(`/cases/${CASE_ID}`)) return response({ id: CASE_ID, case: caseRecord(), can_delete: true, names: caseNames });
    if (u.pathname.endsWith('/cases')) return response({ cases: [CASE_ID], can_delete: true, names: caseNames,
      summaries: { [CASE_ID]: { action: 'ban', outcome: 'succeeded', subject_id: CASE_SUBJECT, actor_id: CASE_MODERATOR, occurred_at_ms: 1790000000000 } } });
    return response({});
  };
  return { calls, fetchImpl };
}

export const readFailure = (status, error, code) => ({
  ok: false, status, headers: { get: () => null }, text: async () => JSON.stringify({ error, code }),
});

// #613: Database Usage and Platform analytics are Owner sections of the main
// workspace. Each database reads at a glance; diagnostics stay in Details.
export const USAGE_NOW = Math.floor(fixtureClockEpoch() / 1000);

export const USAGE_POLICY = { provider_hard_limit_bytes: 1e9, pressure_bytes: 7e8, capture_pause_bytes: 8e8, growth_stop_bytes: 9e8, snapshot_budget_bytes: 4e8, effective_snapshot_allowance_bytes: null };

export function usageDatabase({ id = 'core', kind = 'core', pages = 118, free = 20, status = 'normal', ...overrides } = {}) {
  const allocated = pages * 4096;
  const sampled = USAGE_NOW - 120;
  return {
    id, kind, role: kind, policy: kind === 'core' ? null : { kind: 'shared' }, availability: 'available', status,
    measurement: { source: 'sqlite_primary_pragma', sampled_at: sampled, last_success_at: sampled, capability: 'available', error_code: null },
    provider_usage: { bytes: null, source: 'unavailable' }, limit_bytes: 1e9, policy_limits: USAGE_POLICY,
    application_admission: { api_process_growth_paused: false, api_startup_deferred: false, bot_cross_process_guard: 'unknown' },
    snapshot_budget_bytes: 4e8, snapshot_usage_estimate_bytes: kind === 'core' ? null : 400000,
    headroom_bytes: 1e9 - allocated, percent_of_limit: allocated * 100 / 1e9,
    usage: { allocated_bytes: allocated, page_count: pages, page_size: 4096, freelist_count: free, sampled_at: sampled, breakdown_quality: 'unavailable', reusable_bytes: free * 4096 },
    capture_status: kind === 'core' ? 'unavailable' : 'active', cleanup_status: 'recent',
    capture: { status: 'active', reason: null, heartbeat_age_ms: 4000, configured_retention_hours: 24, epoch: 3, counters_reset_at_ms: null, retained_count: 12, lost_count: 0, expired_count: 5, evicted_count: 0, oldest_available_snapshot_at_ms: null },
    external_evidence_storage: { bytes: null, source: 'unavailable' },
    ...overrides,
  };
}

export const unknownDatabase = () => ({
  ...usageDatabase({ id: 'b'.repeat(32), kind: 'guild', status: 'unavailable' }),
  policy: { kind: 'dedicated', guild_id: '900000000000000001' }, availability: 'unavailable', usage: null,
  measurement: { source: 'sqlite_primary_pragma', sampled_at: null, last_success_at: null, capability: 'unavailable', error_code: 'timeout' },
  headroom_bytes: null, percent_of_limit: null, snapshot_usage_estimate_bytes: null,
});

export const usageOverview = (databases) => ({ generated_at: USAGE_NOW - 30, catalog_status: 'available', databases });

// #618: Platform analytics is the fleet-wide owner dashboard: every metric at
// once with changes, rankings, shares and a sortable, filterable server table.
export const PLATFORM_IDS = ['900000000000000001', '900000000000000002', '900000000000000003', '900000000000000004'];

export const platformPrevious = (fields = {}) => ({ warns: 0, bans: 0, automod: 0, mod_actions: 0, timeouts: 0, joins: 0, leaves: 0, ...fields });

export function platformGuild(index, fields = {}, previous = {}) {
  return { guild_id: PLATFORM_IDS[index], active: true, name: null, icon_hash: null,
    warns: 0, bans: 0, automod: 0, mod_actions: 0, timeouts: 0, joins: 0, leaves: 0, ...fields, previous: platformPrevious(previous) };
}

export function platformSnapshot(days = 30, overrides = {}) {
  return {
    window_days: days, servers: 3,
    series: analyticsDays(days, (i) => (i === days - 1 ? { warns: 5, bans: 4, automod: 7, mod_actions: 2, joins: 5, leaves: 3 } : {})),
    previous: platformPrevious({ warns: 1, bans: 1, automod: 7, mod_actions: 2, joins: 2, leaves: 0 }),
    guilds: [
      platformGuild(0, { name: 'Alpha', icon_hash: 'a1', warns: 4, bans: 3, automod: 6, mod_actions: 2, joins: 5, leaves: 1 }, { warns: 1, bans: 1, automod: 2, mod_actions: 1, joins: 2 }),
      platformGuild(1, { name: 'Beta', warns: 1, bans: 1, automod: 1, leaves: 2 }, { automod: 3, mod_actions: 1 }),
      platformGuild(2),
      platformGuild(3, { name: 'Delta', active: false }, { automod: 2 }),
    ],
    members: { status: 'partial', servers: 3, current: 40, banned: 1, known: 45, guilds_counted: 2, guilds_unavailable: 1, guilds_incomplete: 1,
      by_guild: { [PLATFORM_IDS[0]]: { current: 30, coverage: 'importing' }, [PLATFORM_IDS[1]]: { current: 10, coverage: 'complete' } } },
    ...overrides,
  };
}

export const platformMembersPath = '/api/platform/analytics/members';

export const platformPage = (h) => h.nodes.get('#content');

// Bot Resources (#652).
export const RESOURCE_NOW_MS = fixtureClockEpoch();

export const RESOURCE_TO = Math.floor(RESOURCE_NOW_MS / 1000 / 600) * 600 + 600;

export function resourcePoints(values) {
  return values.map((value, i) => value == null
    ? { t: RESOURCE_TO - 86400 + i * 600, minutes: 0 }
    : { t: RESOURCE_TO - 86400 + i * 600, minutes: 10, cpu_avg_tenths: value, cpu_max_tenths: value * 2, memory_avg_bytes: 200e6, memory_max_bytes: 300e6,
        rates: { gateway_events: 12, api_requests: 4 }, p95_ms: 100, gauges: { shard_latency_ms: 45 } });
}

export function resourceCurrent(overrides = {}) {
  return {
    availability: 'available', stale: false, age_ms: 2000, stale_after_ms: 15000, interval_ms: 5000, sampled_at_ms: RESOURCE_NOW_MS - 2000,
    uptime_ms: 3 * 3600e3, cpu_tenths: 125, memory: { program_bytes: 256e6, limit: { Bytes: 512e6 }, source: 'CgroupStat' },
    info: { version: '0.2.1', commit: '0123456789abcdef0123', started_at_ms: RESOURCE_NOW_MS - 3 * 3600e3, pod: 'pod-7', region: 'DE', ready: true, cpu_limit: { Millicores: 500 }, schedulable_cpus: 2 },
    disk: [
      { kind: 'container_root', path: '/', bytes: null, limit_bytes: null, complete: false, reason: 'host_filesystem' },
      { kind: 'tmp', path: '/tmp', bytes: 4096, limit_bytes: 64e6, complete: true, reason: null },
    ],
    gauges: { guilds: 3, shard_latency_ms: 45, shards: 1, shards_connected: 1, lease_generation: 9, lease_margin_ms: 50000, capture_queue_items: 2, capture_queue_bytes: 2048, sessions_active: 1 },
    ...overrides,
  };
}

export function resourceHistory(overrides = {}) {
  return {
    points: resourcePoints([100, 200, null, 300]), minutes: 30, coverage: 0.02, cpu_avg_tenths: 200, cpu_peak_tenths: 600,
    memory_avg_bytes: 200e6, memory_peak_bytes: 300e6,
    totals: { gateway_events: 360, discord_rest: 60, discord_429: 2, discord_rate_limit_events: 5, api_requests: 120, api_4xx: 3, oauth_429: 1, db_ops: 600, db_reads: 90, db_writes: 30, log_bytes: 30e3, api_bytes_out: 6e6 },
    per_minute: { gateway_events: 12, discord_rest: 2, api_requests: 4, db_ops: 20, db_reads: 3, db_writes: 1, log_bytes: 1000, api_bytes_out: 200e3 },
    p50_ms: 25, p95_ms: 100, latency_requests: 120,
    breakdowns: { gateway: [['message', 300], ['guild_member_addition', 60]], discord_rate_limits: [['Post /channels/{channel_id}/messages', 5]] },
    gauges_peak: {}, restarts: 1, starts: [RESOURCE_NOW_MS - 3 * 3600e3],
    ...overrides,
  };
}

export function resourceSnapshot({ bot = {}, api = {}, ...overrides } = {}) {
  return {
    generated_at_ms: RESOURCE_NOW_MS, range: '24h', span_secs: 60, bucket_secs: 600, from_secs: RESOURCE_TO - 86400, to_secs: RESOURCE_TO,
    history_status: 'available',
    cgroup_relation: { memory: 'disjoint', cpu: 'disjoint' },
    memory_billing: { block_mib: 64, rates: null },
    processes: {
      bot: { current: resourceCurrent({ interval_ms: 60000, stale_after_ms: 125000, age_ms: 20000 }), history: resourceHistory(), ...bot },
      api: {
        current: resourceCurrent(),
        history: resourceHistory({ breakdowns: { discord_rest_routes: [['/users/@me/guilds', 40], ['/users/@me', 20]], discord_429_routes: [['/users/@me/guilds', 2]] } }),
        ...api,
      },
    },
    rows_read: { status: 'unavailable', reason: 'not_reported_by_database_client' },
    provider: { status: 'not_configured', reason: 'no_scoped_read_only_key' },
    ...overrides,
  };
}
