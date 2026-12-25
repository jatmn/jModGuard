import { clipEmbedText, templateEmbedPreview } from '../../frontend/template-preview.js';
import {
  findNode,
  fire,
  harness,
  response,
  settle,
  test,
  textOf,
} from '../frontend-state-harness.mjs';
import assert from '../frontend-test-assert.mjs';
import {
  builtinRecord,
  button,
  caseRoles,
  chooseOption,
  clickButton,
  commandEditorHarness,
  commandFixture,
  iconAction,
  memberView,
  pickerLabelled,
  setCaseRoles,
} from './shared.mjs';
import fs from 'node:fs';

// Shared local helpers and fixtures for commands, rules, lists, polling and previews.
const errResponse = (status, body = {}, retryAfter = null) => ({
  ok: false,
  status,
  headers: { get: () => retryAfter },
  text: async () => (typeof body === 'string' ? body : JSON.stringify(body)),
});

const labelled = (root, label) => findNode(root, n => n.localName === 'label' && textOf(n) === label)?.control;
const clickSave = (modal) => clickButton(modal, 'Save');
const setChecked = (el, checked) => fire(el, 'change', { target: { checked } });
const timerDelays = (h) => [...h.timers.values()].map(t => t.delay);
const countDelays = (h, match) => timerDelays(h).filter(typeof match === 'function' ? match : d => d === match).length;

async function typeValue(control, value) {
  assert.ok(control, `control for ${value}`);
  control.value = value;
  await fire(control, 'input');
}

async function openTab(h, tab, config) {
  if (config !== undefined) h.app.state.config = config;
  h.app.state.tab = tab;
  h.app.renderTab();
  await settle();
  return h.nodes.get('#content');
}

const banCmd = (extra = {}) => commandFixture('ban', { kind: 'ban', params: { default_reason: 'r', delete_days: 0 } }, extra);
const greetCmd = (extra = {}) => commandFixture('greet', { kind: 'plan', params: { steps: [] } }, extra);

// --- Section 1: Commands tab and Command editor ---

function commandsTabHarness(commands, fetchImpl, { access = 'manage', owner = false } = {}) {
  const h = harness(fetchImpl);
  h.app.state.guilds[0].access = access;
  h.app.state.me.is_bot_owner = owner;
  h.app.state.config = { enrollment_id: 'page-membership', commands };
  h.app.state.tab = 'commands';
  h.app.renderTab();
  return { h, toggle: name => h.nodes.get(`input[role="switch"][aria-label="Enable /${name}"]`) };
}

test('command state stays read-only without the permission to change its scope, and only the bot owner gets global controls', async () => {
  const global = greetCmd({ enabled: false });
  const commands = [
    builtinRecord(banCmd()),
    { name: global.name, scope: 'global', effective: global, global, default: global, guild_override: null },
  ];
  const writes = [];
  const { h, toggle } = commandsTabHarness(commands, (url, options) => {
    if (url.endsWith('/config')) return response({ enrollment_id: 'page-membership', commands });
    writes.push({ url, options });
    return response({ ok: true });
  }, { access: 'settings' });
  assert.equal(h.nodes.get('input[role="switch"]'), null);
  assert.deepEqual([...h.document.querySelectorAll('.commands-table tbody tr')].map(r => r.cells[4].textContent), ['enabled', 'disabled']);
  assert.equal(writes.length, 0);

  h.app.state.guilds[0].access = 'manage';
  h.app.renderTab();
  await fire(iconAction(h.nodes.get('#content'), 'Inspect greet'), 'click');
  const admin = () => h.document.querySelector('.sf-wb-inspector section[aria-label="Administrator"]');
  assert.deepEqual([toggle('greet'), toggle('ban').disabled, admin()], [null, false, null], 'a switch in the list changes only this server');
  h.app.state.me.is_bot_owner = true;
  h.app.renderTab();
  assert.deepEqual([toggle('greet'), Boolean(admin())], [null, true]);
  const own = greetCmd();
  commands[1] = { ...commands[1], effective: own, guild_override: own };
  h.app.renderTab();
  const everywhere = admin().querySelector('input[role="switch"]');
  assert.deepEqual([toggle('greet').checked, everywhere.checked], [true, false], 'the global switch shows the global command, not this server\'s version');
  assert.match(textOf(admin()), /This server keeps its own version/);
  await setChecked(everywhere, true);
  await clickButton(admin(), 'Delete global command');
  assert.deepEqual(writes.map(({ options }) => [options.method, JSON.parse(options.body)]),
    [['PUT', { scope: 'global', enabled: true }], ['DELETE', { scope: 'global' }]]);
  h.app.state.me.preview = { profile: 'manage' };
  h.app.renderTab();
  assert.deepEqual([admin(), h.nodes.get('input[role="switch"]')], [null, null], 'a preview shows no control');
});

test('every behavior kind and plan step in src/types.rs has form fields for exactly its params', () => {
  const { app } = harness();
  const types = fs.readFileSync(new URL('../../src/types.rs', import.meta.url), 'utf8');
  const variants = (name) => {
    const body = types.match(new RegExp(`pub enum ${name} \\{\\n([\\s\\S]*?)\\n\\}`))[1];
    return new Map([...body.matchAll(/^ {4}(\w+)(?: \{([^}]*)\})?,$/gm)].map(([, variant, fields = '']) => [
      variant.replace(/([a-z0-9])([A-Z])/g, '$1_$2').toLowerCase(),
      [...fields.matchAll(/^\s*(\w+): [\w<>]+,$/gm)].map(m => m[1]).sort(),
    ]));
  };
  const behaviors = variants('Behavior');
  assert.ok(behaviors.size >= 24, 'parsed the Behavior enum');
  for (const [kind, fields] of behaviors) {
    if (kind === 'plan') { assert.deepEqual(fields, ['steps']); continue; }
    const spec = app.COMMAND_BEHAVIORS[kind];
    assert.ok(spec, `${kind} has a form entry`);
    assert.ok(typeof spec.does === 'string' && spec.does.length > 0, `${kind} has a summary phrase`);
    assert.deepEqual([...(spec.fields || []).map(f => f.key)].sort(), fields, `${kind} fields`);
  }
  assert.deepEqual(Object.keys(app.COMMAND_BEHAVIORS).sort(), [...behaviors.keys()].filter(k => k !== 'plan').sort());
  const steps = variants('PlanStep');
  assert.deepEqual(Object.keys(app.PLAN_STEP_LABELS).sort(), [...steps.keys()].sort());
  for (const [type, fields] of steps) {
    assert.deepEqual(Object.keys(app.planStepFor(type, {})).filter(k => k !== 'type').sort(), fields, `${type} step fields`);
  }
});

test('command deletion and reset send no request until confirmed', async () => {
  const setname = commandFixture('setname', { kind: 'setname' }, { permission: 'admin' });
  const greet = commandFixture('greet', { kind: 'plan', params: { steps: [{ type: 'reply', template: 'Hello' }] } });
  const own = "This discards this server's own settings for it.";
  for (const [record, label, prompt, toastMatch, inspector] of [
    [builtinRecord(setname, { guild_override: setname }), 'Reset to default', `Reset setname to its default? ${own}`, /reset to default/],
    [{ name: 'greet', scope: 'global', effective: greet, guild_override: greet, global: greet, default: greet }, 'Reset to global', `Reset greet to the global command? ${own}`, /reset to global/, true],
    [{ name: 'greet', scope: 'guild', effective: greet, guild_override: greet }, 'Delete', 'Delete command greet?', null],
  ]) {
    let allowed = false;
    const prompts = [];
    const { h, writes, reads } = commandEditorHarness({
      commands: [record], confirm(message) { prompts.push(message); return allowed; },
    });
    h.app.renderTab();
    const root = inspector ? h.document.querySelector('.sf-wb-inspector') : await h.app.editCommand(record);
    const action = button(root, label);
    assert.ok(action, label);
    const before = structuredClone(h.app.state.config.commands);
    await fire(action, 'click');
    assert.deepEqual({ prompts, writes, reads, open: root.isConnected, commands: h.app.state.config.commands },
      { prompts: [prompt], writes: [], reads: [], open: true, commands: before }, `declining ${label}`);

    allowed = true;
    await fire(action, 'click');
    assert.deepEqual(prompts, [prompt, prompt]);
    assert.deepEqual(writes, [{ url: `/api/guilds/${h.app.state.guildId}/commands/${record.name}`, method: 'DELETE', body: { scope: 'guild' } }]);
    if (toastMatch) assert.match(h.toast().textContent, toastMatch);
  }
});

test('a command save shows the server effective aliases of every command, not the saved row', async () => {
  const greet = (aliases) => commandFixture('greet', { kind: 'plan', params: { steps: [{ type: 'reply', template: 'hi' }] } },
    { category: 'Custom', permission: 'everyone', aliases });
  const banRow = (stored, effective) => builtinRecord(banCmd({ aliases: effective }), { guild_override: banCmd({ aliases: stored }) });
  const greetRow = (stored, effective) => ({
    name: 'greet', scope: 'guild', builtin: false, min_permission: null,
    global: null, guild_override: greet(stored), effective: greet(effective),
  });
  const row = (h, name) => h.app.state.config.commands.find(c => c.name === name);
  const aliases = (h, name, layer = 'effective') => [...row(h, name)[layer].aliases];
  // Both current ack and legacy raw-row config_patch must reload rather than applying the raw row.
  for (const [label, ack, fullSequence] of [
    ['current', (body, method) => response(method === 'POST' ? { ok: true, name: body.data.name } : { ok: true }), true],
    ['raw row', (body) => response({ ok: true, config_patch: { kind: 'command', name: body.data.name, scope: 'guild', value: body.data } }), false],
  ]) {
    let served = [banRow(['yeet', 'b', 'hammer'], ['yeet', 'b', 'hammer']), greetRow([], [])];
    const { h, writes, reads } = commandEditorHarness({ commands: structuredClone(served), ack, served: () => structuredClone(served) });
    const editSave = async (target, field, value, nextServed) => {
      const modal = await h.app.editCommand(target);
      await typeValue(labelled(modal, field), value);
      served = nextServed;
      await clickSave(modal);
      return modal;
    };
    const modal = await editSave(
      row(h, 'greet'), 'Aliases', 'hammer',
      [banRow(['yeet', 'b', 'hammer'], ['yeet', 'b', 'hammer']), greetRow(['hammer'], [])],
    );
    assert.deepEqual(
      {
        method: writes.at(-1).method, sent: writes.at(-1).body.data.aliases, reads,
        open: modal.isConnected, stored: aliases(h, 'greet', 'guild_override'), eff: aliases(h, 'greet'),
      },
      { method: 'PUT', sent: ['hammer'], reads: [1], open: false, stored: ['hammer'], eff: [] }, label,
    );
    if (!fullSequence) continue;

    await editSave(row(h, 'ban'), 'Aliases', 'yeet, b', [banRow(['yeet', 'b'], ['yeet', 'b']), greetRow(['hammer'], ['hammer'])]);
    assert.deepEqual({ reads, ban: aliases(h, 'ban'), greet: aliases(h, 'greet') }, { reads: [1, 2], ban: ['yeet', 'b'], greet: ['hammer'] }, label);

    served = [banRow(['yeet', 'b', 'mallet'], ['yeet', 'b', 'mallet']), greetRow(['hammer'], ['hammer'])];
    h.app.state.config.commands = structuredClone(served);
    const mallet = { ...greet([]), name: 'mallet' };
    await editSave(null, 'Name', 'mallet', [
      banRow(['yeet', 'b', 'mallet'], ['yeet', 'b']),
      greetRow(['hammer'], ['hammer']),
      { ...greetRow([], []), name: 'mallet', effective: mallet, guild_override: mallet },
    ]);
    assert.deepEqual(
      { method: writes.at(-1).method, reads, ban: aliases(h, 'ban'), hasMallet: Boolean(row(h, 'mallet')) },
      { method: 'POST', reads: [1, 2, 3], ban: ['yeet', 'b'], hasMallet: true }, label,
    );
  }
});

test('command edits preserve saved aliases while precedence hides them', async () => {
  const custom = commandFixture('greet', { kind: 'plan', params: { steps: [{ type: 'reply', template: 'hi' }] } }, { aliases: [], permission: 'everyone' });
  const ban = banCmd({ aliases: [], permission: 'mod' });
  const warn = commandFixture('warn', { kind: 'warn', params: { default_reason: 'r' } }, { aliases: [], permission: 'mod' });
  const cases = [
    ['custom guild', { name: 'greet', effective: custom, guild_override: { ...custom, aliases: ['hammer'] }, global: { ...custom, aliases: ['global-alias'] } }, ['hammer'], true],
    ['custom global fallback', { name: 'greet', effective: custom, guild_override: null, global: { ...custom, aliases: ['hammer'] } }, ['hammer'], false],
    [
      'builtin vs custom name',
      builtinRecord(ban, { guild_override: { ...ban, builtin_override: true, aliases: ['hammer'], permission: 'everyone', behavior: { kind: 'say' } } }),
      ['hammer'],
      false,
    ],
    ['builtin vs earlier builtin', builtinRecord(warn, { guild_override: { ...warn, builtin_override: true, aliases: ['hammer'] } }), ['hammer'], false],
    ['explicit empty guild aliases', { name: 'greet', effective: custom, guild_override: custom, global: { ...custom, aliases: ['global-alias'] } }, [], false],
    ['builtin ignores global seeds', builtinRecord({ ...ban, aliases: ['yeet', 'b'] }, { global: { ...ban, aliases: ['stale-global-alias'] } }), ['yeet', 'b'], false],
  ];
  for (const [label, record, expected, checkMutations] of cases) {
    const { h, writes } = commandEditorHarness();
    for (const edit of checkMutations ? [false, true] : [true]) {
      const modal = await h.app.editCommand(record);
      assert.deepEqual(labelled(modal, 'Aliases').value.split(',').map(s => s.trim()).filter(Boolean), expected, label);
      if (edit) await typeValue(labelled(modal, 'Description'), 'Changed description');
      await clickSave(modal);
      const saved = writes.at(-1).body.data;
      assert.deepEqual(
        [saved.aliases, saved.description, saved.permission, saved.behavior, record.effective.aliases],
        [
          expected,
          edit ? 'Changed description' : record.effective.description,
          record.effective.permission,
          record.effective.behavior,
          label === 'builtin ignores global seeds' ? ['yeet', 'b'] : [],
        ],
        label,
      );
    }
    if (!checkMutations) continue;
    for (const [input, expectedEdit] of [['replacement', ['replacement']], ['', []]]) {
      const modal = await h.app.editCommand(record);
      await typeValue(labelled(modal, 'Aliases'), input);
      await clickSave(modal);
      assert.deepEqual(writes.at(-1).body.data.aliases, expectedEdit, label);
    }
  }
});

// --- Section 3: Rules (rename, honeypot, onboarding trap, media preset, ban editor) ---

const patternRule = (name, dry_run = true) => ({
  name, enabled: true, dry_run, params: { kind: 'pattern', pattern: 'scam' },
  actions: [{ at: 1, action: 'delete', duration_minutes: 0, delete_days: 0, reason: '' }],
});

test('custom rule rename updates the card heading after save without reloading', async () => {
  const id = 'custom:0123456789abcdef';
  const calls = [];
  let acknowledge;
  const h = harness(async (url, options) => {
    calls.push({ url, method: options.method, body: JSON.parse(options.body) });
    assert.equal(options.method, 'PUT');
    assert.ok(url.endsWith(`/rules/${id}`));
    return new Promise(resolve => { acknowledge = resolve; });
  });
  const rule = patternRule('Original name');
  h.app.state.config = { enrollment_id: 'membership', rules: [{ rule_id: id, name: rule.name, effective: rule, guild_override: rule, global: null }] };
  h.app.navigate('rules');
  const heading = () => h.document.querySelector('#content .rule-heading h3').textContent;
  assert.equal(heading(), 'Original name');
  await fire(iconAction(h.nodes.get('#content'), 'Edit'), 'click');
  const modal = h.document.querySelector('.mantine-Modal-content');
  await typeValue(labelled(modal, 'Name'), 'Renamed rule');
  assert.equal(heading(), 'Original name');
  await clickSave(modal);
  assert.deepEqual([calls[0].body.data.name, heading()], ['Renamed rule', 'Original name']);
  acknowledge(response({ ok: true, config_patch: { kind: 'rule', id, scope: 'guild', value: calls[0].body.data } }));
  await settle();
  assert.deepEqual([h.document.querySelector('.mantine-Modal-content'), heading(), calls.length], [null, 'Renamed rule', 1]);
  await fire(iconAction(h.nodes.get('#content'), 'Edit'), 'click');
  assert.equal(h.document.querySelector('.mantine-Modal-content .mantine-Modal-title').textContent, 'Edit custom rule: Renamed rule');
});

const delegatedTrapRule = (enabled, dry_run) => ({
  enabled, dry_run, skip_moderators: true, log_automod: true, open_case: true,
  params: { role_id: '22', join_window_minutes: 30, remove_role_ids: ['23'] },
  actions: [{ at: 1, action: 'kick', reason: 'Fixture kick' }],
});

function onboardingHarness({ access = 'manage', effective, roles, onboardingTrap } = {}) {
  const id = 'onboarding_bot_trap';
  const writes = [];
  const record = { rule_id: id, name: 'Onboarding bot trap', description: 'Kick members who select the trap role in Discord Onboarding.', effective };
  const h = harness(async (url, options) => {
    if (url.endsWith('/server-names')) return response({ roles, channels: [], ...(onboardingTrap ? { onboarding_trap: onboardingTrap } : {}) });
    assert.equal(options.method, 'PUT');
    assert.ok(url.endsWith(`/rules/${id}`));
    const body = JSON.parse(options.body);
    writes.push(body);
    return response({ config_patch: { kind: 'rule', id, scope: 'guild', value: body.data } });
  });
  h.app.state.guilds[0].access = access;
  h.app.state.config = { enrollment_id: 'membership', rules: [record] };
  return {
    h, writes, record,
    async openFromRules() {
      h.app.navigate('rules');
      const card = h.nodes.get('#content');
      await fire(iconAction(card, 'Edit'), 'click');
      await settle();
      return { card, modal: h.document.querySelector('.mantine-Modal-content') };
    },
    async expectCleanupSave(modal, expectedRule) {
      await clickSave(modal);
      assert.equal(writes.length, 1);
      assert.deepEqual(
        { expected: writes[0].expected, data: writes[0].data },
        { expected: expectedRule, data: { ...expectedRule, params: { ...expectedRule.params, cleanup_window_minutes: 12 } } },
      );
    },
  };
}

test('delegated settings can edit cleanup while onboarding role removal stays locked', async () => {
  for (const [enabled, dryRun] of [[false, false], [true, true], [true, false]]) {
    const effective = delegatedTrapRule(enabled, dryRun);
    const { openFromRules, expectCleanupSave } = onboardingHarness({ access: 'settings', effective, roles: [{ id: '22', name: 'Anti-bot' }] });
    const { modal } = await openFromRules();
    assert.match(textOf(modal), /Manage Server to change or activate role removal/);
    assert.equal(labelled(modal, 'Roles to remove before kicking'), undefined);
    assert.deepEqual(
      [pickerLabelled(modal, 'Enabled').disabled, pickerLabelled(modal, 'Dry-run (log only)').disabled, pickerLabelled(modal, 'Join window (minutes)').disabled],
      [!enabled && !dryRun, enabled && dryRun, enabled && !dryRun],
    );
    await typeValue(pickerLabelled(modal, 'Recent-message cleanup (minutes)'), '12');
    await expectCleanupSave(modal, effective);
  }
});

// --- Section 4: Auth loss and transient errors ---

for (const failure of [
  { status: 401, error: 'authorization expired' },
  { status: 400, error: 'authorization expired', code: 'auth_lost' },
  { status: 400, error: 'discord authorization failed' },
]) test(`auth loss stops Members polling and returns to sign-in: ${JSON.stringify(failure)}`, async () => {
  let rejected = false, reads = 0;
  const h = harness(async url => {
    reads++;
    if (rejected) return errResponse(failure.status, failure);
    return response(url.endsWith('/member-sync') ? { status: 'running', phase: 'members', progress_revision: 1 } : { members: [] });
  });
  memberView(h, 'member-enrollment');
  await settle();
  assert.ok(countDelays(h, 10000) > 0);
  rejected = true;
  await assert.rejects(h.app.api('/api/me'));
  await settle();
  assert.deepEqual(
    [countDelays(h, d => d === 1000 || d === 10000), h.documentListeners.has('visibilitychange'), h.nodes.get('#login-view').classList.contains('hidden')],
    [0, false, false],
  );
  const afterLoss = reads;
  h.app.handleAuthLoss(Object.assign(new Error(failure.error), failure));
  await settle();
  assert.equal(reads, afterLoss);
});

// --- Section 6: Save idempotency and revision recovery ---

const roleSave = (h) => h.elements.find(n => n.localName === 'button' && n.textContent === 'Save case-removal roles');
const settingsRoleConfig = (enrollment_id = 'membership') => ({
  enrollment_id, settings: { prefix: '!', bot_name: '' }, settings_override: {}, global_settings: { prefix: '/' },
  rules: [], commands: [], badwords: [], log_channels: [],
});

async function openSettingsPage(fetchImpl, session, config) {
  const page = harness(fetchImpl, new Map(), session);
  await openTab(page, 'settings', structuredClone(config));
  return page;
}

function createRoleRevisionMock({ pendingInitial = false, failFirstWrite = true, onConflict } = {}) {
  const calls = [];
  const state = { roles: ['1'], revision: '1'.repeat(32), writes: 0, receipt: null, resolveInitial: null };
  const fetchRoles = async (url, opts) => {
    const body = opts.body ? JSON.parse(opts.body) : null;
    calls.push({ url, opts, body });
    if (url.endsWith('/access-roles?include_case_delete_roles=true') && opts.method === 'POST') {
      return pendingInitial ? new Promise(r => { state.resolveInitial = r; }) : response({ roles: [], case_delete_roles: state.roles, revision: state.revision });
    }
    if (url.endsWith('/settings')) {
      return response({ config_patch: { kind: 'settings', scope: 'guild', settings: { prefix: '?', bot_name: '' }, prefix_present: true, prefix: '?' } });
    }
    assert.ok(url.endsWith('/case-delete-roles'), `unexpected ${url}`);
    if (opts.method === 'POST') return response({ roles: state.roles, revision: state.revision });
    if (opts.headers['x-jmodguard-save-lookup'] === '1') {
      assert.deepEqual(body, { roles: ['2'], revision: '1'.repeat(32) }, 'lookup must hash the complete original operation');
      return response(state.receipt ?? { revision: '2'.repeat(32) });
    }
    if (body.revision !== state.revision) {
      if (onConflict) return onConflict(body);
      assert.equal(body.revision, state.revision, 'fixture must enforce the current role revision');
    }
    state.writes++;
    if (failFirstWrite && state.writes === 1) {
      state.roles = ['2'];
      state.revision = '2'.repeat(32);
      state.receipt = { revision: state.revision };
      throw new Error('acknowledgement lost');
    }
    state.roles = body.roles;
    state.revision = '4'.repeat(32);
    state.receipt = { revision: state.revision };
    return response(state.receipt);
  };
  const puts = () => calls.filter(c => c.url.endsWith('/case-delete-roles') && c.opts.method === 'PUT');
  const expectRecovered = (h, session) => {
    const list = puts();
    assert.deepEqual(
      [list[1].opts.headers['x-jmodguard-save-lookup'], list[1].opts.headers['x-jmodguard-save'], state.writes, state.roles, caseRoles(h), session.size],
      ['1', list[0].opts.headers['x-jmodguard-save'], 1, ['3'], '3', 0],
    );
  };
  return { fetchRoles, state, puts, expectRecovered };
}

for (const recovering of [false, true]) {
  test(`role save with a pending initial read ${recovering ? 'recovers its accepted revision' : 'waits before capturing a new revision'}`, async () => {
    const session = new Map(), config = settingsRoleConfig();
    const originalRevision = '1'.repeat(32), currentRevision = '3'.repeat(32);
    const mock = createRoleRevisionMock({
      pendingInitial: true, failFirstWrite: recovering,
      onConflict: () => errResponse(400, { error: 'tenant settings changed' }),
    });
    if (recovering) {
      const original = harness(mock.fetchRoles, new Map(), session);
      original.app.state.config = structuredClone(config);
      await assert.rejects(
        original.app.api(`/api/guilds/${original.app.state.guildId}/case-delete-roles`, 'PUT', { roles: ['2'], revision: originalRevision }),
        /acknowledgement lost/,
      );
    mock.state.roles = ['3'];
    mock.state.revision = currentRevision;
  }
  const h = await openSettingsPage(mock.fetchRoles, session, config);
  assert.equal(roleSave(h), undefined, 'roles picked before the stored ones load would replace them');
  if (!recovering) {
    const unread = h.app.api(`/api/guilds/${h.app.state.guildId}/case-delete-roles`, 'PUT', { roles: ['2'], revision: '' });
    await assert.rejects(unread, /Roles have not loaded yet/);
    assert.deepEqual([mock.puts().length, session.size], [0, 0]);
  }
  mock.state.resolveInitial(response({ roles: [], case_delete_roles: ['1'], revision: originalRevision }));
  await settle();
  await setCaseRoles(h, '2');
  await fire(roleSave(h), 'click');
  if (recovering) {
    mock.expectRecovered(h, session);
    await setCaseRoles(h, '4');
    await fire(roleSave(h), 'click');
  }
  const latest = mock.puts().at(-1);
    assert.deepEqual(
      [latest.opts.headers['x-jmodguard-save-lookup'], latest.body.revision, latest.body.roles, mock.state.writes, session.size, h.app.isDirty()],
      ['0', recovering ? currentRevision : originalRevision, recovering ? ['4'] : ['2'], recovering ? 2 : 1, 0, false],
    );
  });
}

// --- Section 9: Badwords, List pages, Known spam and Template preview ---

const knownSpamType = root => [...root.querySelectorAll('select')].find(s => [...s.options].some(o => o.textContent === 'URL pattern'));
const knownSpamScope = root => [...root.querySelectorAll('select')].find(s => [...s.options].some(o => o.textContent === 'This server'));

function knownSpamHarness({ owner = false, confirm, initialRows = [], onRequest } = {}) {
  let rows = structuredClone(initialRows), revision = '1'.repeat(32);
  const requests = [], posts = [];
  const config = () => ({ enrollment_id: 'fixture-membership', known_spam: structuredClone(rows), config_revision: revision, rules: [], log_channels: [] });
  const h = harness(async (url, options) => {
    requests.push({ url, options });
    if (onRequest) {
      const override = await onRequest(url, options, { config, posts });
      if (override !== undefined) return override;
    }
    if (url.endsWith('/config')) return response(config());
    if (!url.includes('/known-spam')) return response({});
    const prev = revision;
    revision = String(Number(prev[0]) + 1).repeat(32);
    if (options.method === 'POST') {
      const body = JSON.parse(options.body);
      posts.push(body);
      const row = {
        id: String(rows.length + 1), guild_id: body.scope === 'global' ? '0' : h.app.state.guildId,
        kind: body.kind, value: body.value.trim(), note: body.note?.trim() || null,
      };
      rows = [...rows, row];
      return response({ ok: true, id: rows.length, config_patch: { kind: 'known_spam', operation: 'add', value: row, previous_revision: prev, revision } });
    }
    const removed = rows.find(row => url.endsWith(`/${row.id}`));
    rows = rows.filter(row => row !== removed);
    return response({ ok: true, id: rows.length, config_patch: { kind: 'known_spam', operation: 'delete', value: removed.id, previous_revision: prev, revision } });
  }, new Map(), new Map(), confirm);
  h.app.state.me.is_bot_owner = owner;
  h.app.state.config = config();
  const root = () => h.document.querySelector('#app');
  return {
    h, requests, posts, config, root,
    scope: () => knownSpamScope(root()),
    type: () => knownSpamType(root()),
    alert: () => root().querySelector('.list-add [role="alert"]')?.textContent || '',
    draftKeys: () => Object.keys(h.app.currentDrafts()),
  };
}

test('known spam Global add keeps Global selected without an unsaved draft and keeps the other unsaved entry', async () => {
  const ks = knownSpamHarness({ owner: true });
  ks.h.app.navigate('known-spam');
  await chooseOption(ks.scope(), 'Global');
  await chooseOption(ks.type(), 'URL pattern');
  await typeValue(ks.root().querySelector('input[data-url]'), 'tinyurl.com/*');
  await chooseOption(ks.type(), 'Full message sample');
  await typeValue(ks.root().querySelector('textarea'), 'Join our stocks community');
  await clickButton(ks.root(), 'Add sample');
  assert.deepEqual([ks.posts[0].scope, ks.draftKeys(), ks.h.app.isDirty(), ks.scope().value], ['global', ['known-spam:url'], true, 'global']);
  await chooseOption(ks.type(), 'URL pattern');
  assert.equal(ks.root().querySelector('input[data-url]').value, 'tinyurl.com/*');
  await clickButton(ks.root(), 'Add URL pattern');
  assert.deepEqual(
    [ks.posts[1].scope, ks.posts[1].kind, ks.draftKeys(), ks.h.app.isDirty(), ks.scope().value, Boolean(ks.root().querySelector('input[data-url]'))],
    ['global', 'url', [], false, 'global', true],
  );
  assert.match(ks.root().textContent, /Join our stocks community/);
  assert.deepEqual(Array.from(ks.h.app.state.config.known_spam, r => [r.id, r.guild_id]), [['1', '0'], ['2', '0']]);
  ks.h.app.navigate('known-bad-images');
  await settle();
  ks.h.app.navigate('known-spam');
  await settle();
  assert.deepEqual([ks.scope().value, ks.type().value, ks.h.app.isDirty()], ['guild', 'sample', false]);
});

test('known spam acknowledged Global add keeps Global selected when the refresh fails', async () => {
  let configFails = false;
  const ks = knownSpamHarness({
    owner: true,
    onRequest: async (url, options, ctx) => {
      if (url.endsWith('/config')) {
        if (configFails) { configFails = false; return errResponse(500, { error: 'database unavailable' }); }
        return response(ctx.config());
      }
      ctx.posts.push(JSON.parse(options.body));
      configFails = true;
      return response({ ok: true, id: 1 });
    },
  });
  ks.h.app.navigate('known-spam');
  await chooseOption(ks.scope(), 'Global');
  await typeValue(ks.root().querySelector('textarea'), 'Join our stocks community');
  await clickButton(ks.root(), 'Add sample');
  assert.equal(ks.posts[0].scope, 'global');
  assert.match(ks.root().textContent, /Configuration unavailable/);
  await clickButton(ks.root(), 'Retry');
  assert.deepEqual([ks.scope().value, ks.alert(), ks.draftKeys(), ks.h.app.isDirty()], ['global', '', [], false]);
});

test('known spam add failure stays with its draft without claiming an outcome the browser cannot know', async () => {
  const lookups = [];
  const replies = [
    () => errResponse(400, { error: 'known spam entry already exists' }),
    () => errResponse(409, { code: 'save_unknown', error: 'Save outcome unavailable. Check the current configuration before saving again.' }),
    () => { throw new TypeError('Failed to fetch'); },
  ];
  const ks = knownSpamHarness({
    confirm: () => false,
    onRequest: async (url, options, ctx) => {
      if (url.endsWith('/config')) return response(ctx.config());
      if (JSON.parse(options.body).kind === 'url') return response({ ok: true, id: 1 });
      lookups.push(options.headers['x-jmodguard-save-lookup']);
      return replies[lookups.length - 1]();
    },
  });
  ks.h.app.navigate('known-spam');
  await typeValue(ks.root().querySelector('textarea'), 'Join our stocks community');
  await clickButton(ks.root(), 'Add sample');
  assert.deepEqual([ks.alert(), ks.h.app.currentDrafts()['known-spam:sample'].value],
    ['Sample not confirmed as added: known spam entry already exists', 'Join our stocks community']);
  await clickButton(ks.root(), 'Add sample');
  assert.equal(ks.alert(),
    'Sample not confirmed as added: Save outcome unavailable. Check the current configuration before saving again. Retrying the same entry, note and scope only looks up the earlier request; no new save was sent.');
  await clickButton(ks.root(), 'Add sample');
  const unconfirmed = 'Sample not confirmed as added: Failed to fetch Retrying the same entry, note and scope only looks up the earlier request; no new save was sent.';
  assert.deepEqual([ks.alert(), lookups], [unconfirmed, ['0', '1', '1']]);
  assert.doesNotMatch(ks.alert(), /checked|did not complete/);
  await chooseOption(ks.type(), 'URL pattern');
  assert.deepEqual([ks.alert(), ks.draftKeys()], ['', ['known-spam:sample']]);
  await typeValue(ks.root().querySelector('input[data-url]'), 'tinyurl.com/*');
  await clickButton(ks.root(), 'Add URL pattern');
  assert.deepEqual(ks.draftKeys(), ['known-spam:sample']);
  await chooseOption(ks.type(), 'Full message sample');
  assert.equal(ks.alert(), unconfirmed);
  await typeValue(ks.root().querySelector('textarea'), 'Join our stocks community today');
  assert.equal(ks.alert(), '');
});

test('embed preview applies dynamic action/removal accents, aggregate limits, and emoji-safe clipping', () => {
  assert.equal(
    templateEmbedPreview({ embed_style: { title: 'Log event', color: 0xffb347 } }, 'Unknown {constructor} {__proto__} {missing}', {}).description,
    'Unknown {constructor} {__proto__} {missing}',
  );
  const record = {
    shipped: 'Role changed\n\n**Action:** {action}',
    embed_style: { title: 'Role changed', color: 0xffb347, action_colors: { created: 0x77dd77, deleted: 0xff6666 } },
  };
  assert.deepEqual(['created', 'deleted', 'updated'].map(action => templateEmbedPreview(record, record.shipped, { action }).color), [0x77dd77, 0xff6666, 0xffb347]);
  record.embed_style.removal_color = 0xff6666;
  assert.equal(templateEmbedPreview(record, record.shipped, { removed: '<@&123>' }).color, 0xff6666);
  record.shipped = 'Role changed\n\n' + Array.from({ length: 30 }, (_, i) => `**Field ${i}:** {content}`).join('\n');
  const embed = templateEmbedPreview(record, record.shipped, { content: '🦀'.repeat(1000) });
  const total = embed.title.length + embed.description.length + embed.fields.reduce((sum, f) => sum + f.name.length + f.value.length, 0);
  assert.ok(embed.fields.length <= 25, 'field count stays within 25');
  assert.ok(embed.fields.every(f => f.name.length <= 256 && f.value.length <= 1024), 'field name/value bounds');
  assert.ok(total <= 6000, 'aggregate embed text stays within 6000');
  assert.deepEqual([embed.fields[0].value.length, embed.fields[0].value.at(-1)], [1023, '…']);

  for (const text of ['\u{1F9D1}\u200d\u2696\ufe0f Moderator', '\u2139\ufe0f Details', '\u23f1\ufe0f Timeout added', '\u{1F5D1}\ufe0f x']) {
    const lead = text.split(' ')[0];
    for (let limit = 0; limit <= text.length + 1; limit++) {
      const out = clipEmbedText(text, limit);
      assert.ok(out.length <= limit, `${limit}`);
      const kept = out.replace(/…$/, '');
      assert.ok(kept === '' || kept.startsWith(lead), `${JSON.stringify(text)} ${limit}: ${JSON.stringify(out)}`);
    }
  }
  assert.equal(clipEmbedText('\u{1F980}', 1), '…');
});

test('Discord preview matches the bot renderer for every template type, including emoji', () => {
  const golden = JSON.parse(fs.readFileSync(new URL('../../crates/api/src/web/template_preview_cases.json', import.meta.url), 'utf8'));
  const cases = golden.cases.map(c => ({ ...c, vars: { ...golden.vars, action: c.action } }));
  const emoji = /\p{Extended_Pictographic}/u;
  let decorated = 0;
  for (const c of cases) {
    const got = templateEmbedPreview(c.record, c.template, c.vars);
    const actual = JSON.parse(JSON.stringify({ title: got.title, color: got.color, description: got.description, fields: got.fields.map(({ name, value }) => ({ name, value })) }));
    assert.deepEqual(actual, c.discord, c.name);
    if (c.template === c.record.shipped) {
      assert.ok(emoji.test(got.title.split(' ')[0]), `${c.name}: title emoji`);
      assert.ok(got.fields.every(f => emoji.test(f.name.split(' ')[0])), `${c.name}: label emoji`);
      decorated++;
    }
  }
  assert.ok(decorated >= 26, 'every shipped template type is replayed');
  const custom = cases.find(c => c.name === 'member_ban custom with emoji');
  assert.ok(templateEmbedPreview(custom.record, custom.template, custom.vars).description.startsWith('\u{1F528} '));
  const plain = cases.find(c => c.name === 'member_ban custom without emoji');
  assert.equal(templateEmbedPreview(plain.record, plain.template, plain.vars).description, 'Plain v-user {emoji} \u{1F528} own wording');
  const legacy = { ...custom.record, preview_emoji: undefined };
  assert.equal(templateEmbedPreview(legacy, legacy.shipped, custom.vars).title, legacy.embed_style.title);
});
