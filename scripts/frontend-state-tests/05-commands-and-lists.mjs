import { ruleOutcome } from '../../frontend/rule-model.js';
import { clipEmbedText, templateEmbedPreview } from '../../frontend/template-preview.js';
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
  ANALYTICS_CONFIG,
  SHIPPED_PERMISSION,
  analyticsSummary,
  assertAccessible,
  assertShortHelp,
  builtinRecord,
  button,
  chooseOption,
  clickButton,
  commandEditorHarness,
  commandFixture,
  iconAction,
  memberView,
  pickerByName,
  pickerLabelled,
  ruleSaveHarness,
  runMemberPoll,
  visibility,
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
const commandSummary = (modal) => textOf(modal.querySelector('.rule-summary[role="status"]'));
const pickerChips = (root, label) => [...root.querySelectorAll(`ul.picker-chips[aria-label="${label}"] .picker-chip-text`)].map(textOf);
const timerDelays = (h) => [...h.timers.values()].map(t => t.delay);
const countDelays = (h, match) => timerDelays(h).filter(typeof match === 'function' ? match : d => d === match).length;

async function typeValue(control, value) {
  assert.ok(control, `control for ${value}`);
  control.value = value;
  await fire(control, 'input');
}

async function typeEnter(control, value) {
  await typeValue(control, value);
  await fire(control, 'keydown', { key: 'Enter' });
}

function cycleVisibility(h, advanceMs = 0) {
  visibility(h, 'hidden');
  if (advanceMs) h.advanceTime(advanceMs);
  visibility(h, 'visible');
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

// Representative built-in commands covering every behavior widget shape
// (text + days select, number min=0, number min=1, and no-settings; choice is tested below).
const BUILTIN_FIELD_SHAPES = [
  [
    'ban',
    { kind: 'ban', params: { default_reason: 'Banned by a moderator', delete_days: 0 } },
    [['Default reason', 'text', 'Spam'], ['Delete messages', 'select', 'Delete 2 days']],
    { default_reason: 'Spam', delete_days: 2 },
  ],
  ['timeout', { kind: 'timeout', params: { default_minutes: 60 } }, [['Default length', 'text', '30']], { default_minutes: 30 }],
  ['purge', { kind: 'purge', params: { default_count: 50 } }, [['Default count', 'text', '25']], { default_count: 25 }],
  ['slowmode', { kind: 'slowmode', params: { default_seconds: 5 } }, [['Default slowmode', 'text', '10']], { default_seconds: 10 }],
  ['warnclear', { kind: 'warn_clear' }],
  ['help', { kind: 'help' }],
];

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

test('command switches submit only enabled, disable during save, and roll back on the affected row', async () => {
  const custom = greetCmd();
  const commands = [
    builtinRecord(banCmd()),
    { name: custom.name, scope: 'global', effective: custom, guild_override: custom, global: custom },
  ];
  const writes = [];
  let served = commands;
  const { h, toggle } = commandsTabHarness(commands, (url, options) => {
    if (url.endsWith('/config')) return response({ enrollment_id: 'page-membership', commands: served });
    if (url.includes('/commands/')) return new Promise(resolve => writes.push({ url, options, resolve }));
    return response({});
  });
  const ban = toggle('ban');
  assert.deepEqual([ban.type, ban.tabIndex, ban.checked], ['checkbox', 0, true]);
  await setChecked(ban, false);
  assert.deepEqual([ban.checked, ban.disabled], [false, true]);
  await fire(ban, 'click');
  assert.equal(writes.length, 1);
  assert.deepEqual(
    { url: writes[0].url, method: writes[0].options.method, body: JSON.parse(writes[0].options.body), enrollment: writes[0].options.headers['x-jmodguard-enrollment'] },
    { url: `/api/guilds/${h.app.state.guildId}/commands/ban`, method: 'PUT', body: { scope: 'guild', enabled: false }, enrollment: 'page-membership' },
  );
  writes[0].resolve(errResponse(400, { error: 'Command save refused' }));
  await settle();
  assert.deepEqual([ban.checked, ban.disabled, h.app.isDirty()], [true, false, false]);
  assert.equal(ban.closest('tr').querySelector('[role="alert"]').textContent, 'Command save refused');
  assert.equal(toggle('greet').closest('tr').querySelector('[role="alert"]'), null);

  await setChecked(toggle('greet'), false);
  assert.deepEqual(JSON.parse(writes[1].options.body), { scope: 'guild', enabled: false });
  served = [commands[0], { ...commands[1], effective: { ...custom, enabled: false } }];
  writes[1].resolve(response({ ok: true }));
  await settle();
  assert.deepEqual([toggle('greet').checked, toggle('greet').disabled], [false, false]);
  h.app.navigate('analytics');
  assert.match(h.nodes.get('.sf-ribbon').textContent, /Commands1\/2/);
});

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

test('built-in commands edit every behavior field type through typed fields and round-trip', async () => {
  for (const [name, behavior, edits = [], params] of BUILTIN_FIELD_SHAPES) {
    const { h, writes } = commandEditorHarness();
    const effective = commandFixture(name, behavior, {
      aliases: ['x'], roles: ['9007199254740993'], cooldown_secs: 5,
      response: 'Done {target}', permission: SHIPPED_PERMISSION(name),
    });
    let modal = await h.app.editCommand(builtinRecord(effective));
    assert.equal(modal.querySelector('textarea.mono, pre.raw-behavior'), null, `${name}: no JSON box`);
    assert.doesNotMatch(textOf(modal), /JSON|Advanced \(raw\)/, name);
    assert.deepEqual([...modal.querySelectorAll('.editor-section-title')].map(textOf),
      ['Basics', 'What it does', 'Who can use it and where', 'Logging'], name);
    assert.match(commandSummary(modal), new RegExp(`^!${name} <user>: \\S`), name);
    if (!edits.length) assert.match(textOf(modal), /This built-in has no settings\./, name);
    await clickSave(modal);
    assert.deepEqual([writes.length, writes[0].method, writes[0].body.scope], [1, 'PUT', 'guild'], name);
    assert.deepEqual(writes[0].body.data, effective, `${name}: unchanged round trip`);
    if (!edits.length) continue;
    modal = await h.app.editCommand(builtinRecord(effective));
    for (const [label, how, value] of edits) {
      const control = labelled(modal, label);
      assert.ok(control, `${name}: ${label}`);
      await (how === 'select' ? chooseOption : typeValue)(control, value);
    }
    await clickSave(modal);
    assert.equal(writes.length, 2, name);
    assert.deepEqual(writes[1].body.data.behavior, { kind: behavior.kind, params }, `${name}: edited round trip`);
  }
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

test('built-in commands enforce permission floor, expose owner raw view, and stay read-only globally', async () => {
  const { h, writes } = commandEditorHarness({ owner: true });
  const setname = commandFixture('setname', { kind: 'setname' }, { permission: 'admin' });
  let modal = await h.app.editCommand(builtinRecord(setname));
  assert.match(textOf(modal), /BUILT-IN COMMAND/);
  assert.equal(labelled(modal, 'Name').readOnly, true, 'built-in names stay fixed');
  assert.deepEqual([...labelled(modal, 'Permission').options].map(textOf), ['Admins and up', 'Bot owner only']);
  assert.equal(labelled(modal, 'Applies to'), undefined, 'a built-in is never global');
  assert.equal(findNode(modal, n => n.localName === 'button' && /^(Delete|Reset to default)$/.test(n.textContent)), null, 'nothing to reset without an override');
  await chooseOption(labelled(modal, 'Permission'), 'Bot owner only');
  await clickSave(modal);
  assert.deepEqual([writes.at(-1).body.data.permission, writes.at(-1).body.scope], ['owner', 'guild']);

  const purge = commandFixture('purge', { kind: 'purge', params: { default_count: 50 } });
  modal = await h.app.editCommand({ name: 'purge', scope: 'global', effective: purge });
  const raw = findNode(modal, n => n.localName === 'details' && textOf(n.querySelector('summary')) === 'Advanced (raw)');
  assert.ok(raw);
  assert.deepEqual([raw.open, raw.querySelector('input, textarea, select')], [false, null]);
  assert.deepEqual(JSON.parse(textOf(raw.querySelector('pre'))), purge.behavior);
  assert.equal(raw.querySelector('pre').getAttribute('aria-label'), 'Behavior as edited in this form (read-only)');
  await typeValue(labelled(modal, 'Default count'), '20');
  assert.deepEqual(JSON.parse(textOf(raw.querySelector('pre'))), { kind: 'purge', params: { default_count: 20 } });
  await clickButton(modal, 'Cancel');

  h.app.state.guildId = '0';
  modal = await h.app.editCommand(builtinRecord(setname));
  assert.match(textOf(modal), /Built-ins are changed one server at a time/);
  assert.equal(button(modal, 'Save').hidden, true);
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

test('default subcommands offer only list and keep other saved values visible until changed', async () => {
  const { app } = harness();
  for (const name of ['rule', 'template', 'logchannel']) {
    assert.deepEqual(app.COMMAND_BEHAVIORS[name].fields[0].options, ['list'], `${name}: only list is offered`);
  }
  for (const [name, builtin, saved] of [
    ['rule', true, 'list'], ['rule', false, 'toggle'], ['template', true, ''], ['logchannel', false, 'unset'],
  ]) {
    const label = `${name} ${builtin ? 'built-in' : 'custom'} saved ${JSON.stringify(saved)}`;
    const effective = commandFixture(builtin ? name : `custom-${name}`, { kind: name, params: { action: saved } }, { permission: 'admin' });
    const record = builtin ? builtinRecord(effective) : { name: effective.name, effective };
    const { h, writes } = commandEditorHarness();
    let modal = await h.app.editCommand(record);
    const choice = labelled(modal, 'Default subcommand');
    const shown = saved === 'list' ? [] : [saved === '' ? 'Not set' : `${saved} (fails without arguments)`];
    assert.deepEqual([...choice.options].map(textOf), [...shown, 'list'], label);
    assert.equal(choice.value, saved, label);
    assert.match(textOf(modal), /Runs when the command is used with no arguments\. Other subcommands must be typed\./, label);
    const stale = saved && saved !== 'list' ? ', which fails without arguments' : '';
    assert.ok(commandSummary(modal).includes(`(default: ${saved || '…'}${stale})`), `${label}: ${commandSummary(modal)}`);
    await clickSave(modal);
    assert.equal(writes.at(-1).body.data.behavior.params.action, saved, `${label}: kept unchanged`);
    modal = await h.app.editCommand(record);
    await chooseOption(labelled(modal, 'Default subcommand'), 'list');
    assert.ok(commandSummary(modal).includes('(default: list)'), `${label}: ${commandSummary(modal)}`);
    await clickSave(modal);
    assert.equal(writes.at(-1).body.data.behavior.params.action, 'list', label);
  }
});

test('action plan steps show only their own fields, keep unique identities, and round-trip every step type', async () => {
  const { h, writes } = commandEditorHarness();
  const modal = await h.app.editCommand(null);
  await typeValue(labelled(modal, 'Name'), 'Steps');
  const step = (i) => modal.querySelectorAll('.command-step')[i];
  const message = (i) => step(i).querySelector('.escalation-reason input');
  const plan = [
    ['Reply', 1, i => typeValue(message(i), 'Hi {user}'), { type: 'reply', template: 'Hi {user}' }],
    ['Send DM', 1, i => typeValue(message(i), 'Hello'), { type: 'dm', template: 'Hello' }],
    ['Log', 2, async i => {
      await chooseOption(step(i).querySelectorAll('select')[1], 'Mod action');
      await typeValue(message(i), '{actor} ran it');
    }, { type: 'log', event: 'mod_action', template: '{actor} ran it' }],
    ['Add role', null, i => chooseOption(labelled(step(i), `Role for step ${i + 1}`), '@Moderators'), { type: 'add_role', role_id: '9007199254740993' }],
    ['Remove role', null, i => typeEnter(pickerByName(modal, `Add a role by ID for step ${i + 1}`), '<@&111>'), { type: 'remove_role', role_id: '111' }],
    ['Timeout', 1, i => typeValue(labelled(step(i), `Step ${i + 1} minutes`), '15'), { type: 'timeout', minutes: 15 }],
    ['Kick', 0, () => {}, { type: 'kick' }],
    ['Ban', 1, i => chooseOption(labelled(step(i), `Step ${i + 1} messages`), 'Delete 3 days'), { type: 'ban', delete_days: 3 }],
    ['Delete command message', 0, () => {}, { type: 'delete_command_message' }],
    ['React', null, i => chooseOption(labelled(step(i), `Step ${i + 1} emoji`), '🎉'), { type: 'react', emoji: '🎉' }],
    ['React', null, async i => {
      await chooseOption(labelled(step(i), `Step ${i + 1} emoji`), 'Other…');
      await typeValue(labelled(step(i), `Step ${i + 1} other emoji`), '🦊');
    }, { type: 'react', emoji: '🦊' }],
    ['Wait', 1, i => typeValue(labelled(step(i), `Step ${i + 1} seconds`), '3'), { type: 'wait', secs: 3 }],
  ];
  for (let i = 0; i < plan.length; i++) {
    const [kind, own, fill] = plan[i];
    if (i > 0) await clickButton(modal, '+ add step');
    await chooseOption(step(i).querySelector('select'), kind);
    if (own !== null) assert.equal(step(i).querySelectorAll('input, select').length - 1, own, `${kind} shows only its own fields`);
    await fill(i);
  }
  const allSteps = [...modal.querySelectorAll('.command-step')];
  const allControls = allSteps.flatMap(s => [...s.querySelectorAll('input, select')]);
  assert.equal(new Set(allControls.map(c => c.id)).size, allControls.length, 'every step control has a unique id');
  const names = allSteps.flatMap((s, i) => [...s.querySelectorAll('input, select')].map(c => {
    const name = [...c.labels].map(l => l.textContent).join(' ') || c.getAttribute('aria-label') || '';
    assert.match(name, new RegExp(`[Ss]tep ${i + 1}\\b`));
    return name;
  }));
  assert.equal(new Set(names).size, names.length, 'no two step controls share an accessible name');
  assert.match(commandSummary(modal),
    /^!steps: replies “Hi \{user\}”, DMs “Hello”, logs Mod action, gives @Moderators, removes role 111, times out the target for 15 min, kicks the target, bans the target \(deleting 3 days of messages\), deletes the command message, reacts 🎉, reacts 🦊 and waits 3s\. Everyone\./);
  await clickSave(modal);
  assert.deepEqual([writes.length, writes[0].method, writes[0].body.data.name], [1, 'POST', 'steps']);
  assert.deepEqual(writes[0].body.data.behavior, { kind: 'plan', params: { steps: plan.map(row => row[3]) } });
});

test('saved edge values stay visible, and removing a step or typing a role ID keeps the rest', async () => {
  const { h, writes } = commandEditorHarness();
  const steps = [
    { type: 'ban', delete_days: 9 }, { type: 'log', event: '', template: 't' },
    { type: 'react', emoji: '' }, { type: 'wait', secs: 7 }, { type: 'add_role', role_id: '' },
  ];
  const modal = await h.app.editCommand({ name: 'legacy', scope: 'guild', effective: commandFixture('legacy', { kind: 'plan', params: { steps } }) });
  const step = (i) => modal.querySelectorAll('.command-step')[i];
  const days = labelled(step(0), 'Step 1 messages');
  assert.deepEqual([days.value, days.selectedOptions[0].textContent], ['9', 'Delete 9 days']);
  const event = step(1).querySelectorAll('select')[1];
  assert.deepEqual([event.value, event.selectedOptions[0].textContent], ['', 'Choose an event…']);
  assert.ok(labelled(step(2), 'Step 3 other emoji'), 'an empty emoji opens the Other box');
  await clickSave(modal);
  assert.match(h.toast().textContent, /Step 2: choose a log event\./);
  await chooseOption(event, 'Member join');
  await typeValue(labelled(step(2), 'Step 3 other emoji'), '🦊');
  await fire(iconAction(modal, 'Remove step 4'), 'click');
  assert.equal(modal.querySelectorAll('.command-step').length, 4);
  await typeValue(pickerByName(modal, 'Add a role by ID for step 4'), '222');
  await clickSave(modal);
  assert.equal(writes.length, 1);
  assert.deepEqual(writes[0].body.data.behavior.params.steps, [
    { type: 'ban', delete_days: 9 }, { type: 'log', event: 'member_join', template: 't' },
    { type: 'react', emoji: '🦊' }, { type: 'add_role', role_id: '222' },
  ]);
});

test('command form errors keep the editor open with accessible messages until fixed', async () => {
  const { h, writes } = commandEditorHarness({ refuse: 1 });
  const modal = await h.app.editCommand({
    name: 'timeout', scope: 'global',
    effective: commandFixture('timeout', { kind: 'timeout', params: { default_minutes: 60 } }),
  });
  for (const [field, value, message] of [
    ['Default length', '', /Default length must be a whole number from 0 to 40320/],
    ['Default length', '1.5', /Default length/], ['Default length', '40321', /Default length/],
    ['Default length', '0', null], ['Cooldown', '-1', /Cooldown must be a whole number/],
  ]) {
    await typeValue(labelled(modal, field), value);
    if (!message) continue;
    await clickSave(modal);
    assert.deepEqual([writes.length, modal.isConnected], [0, true], `${field}=${value}`);
    assert.match(h.toast().textContent, message);
    assertAccessible(h.toast());
  }
  await typeValue(labelled(modal, 'Cooldown'), '5');
  await clickSave(modal);
  assert.deepEqual([writes.length, labelled(modal, 'Default length').value], [1, '0']);
  assert.match(h.toast().textContent, /command write refused/);
  await clickSave(modal);
  assert.deepEqual([modal.isConnected, writes.at(-1).body.data.behavior, writes.at(-1).body.data.cooldown_secs],
    [false, { kind: 'timeout', params: { default_minutes: 0 } }, 5]);

  const plan = commandEditorHarness();
  const editor = await plan.h.app.editCommand(null);
  await typeValue(labelled(editor, 'Name'), 'roles');
  for (const [stepKind, field, value, message] of [
    ['Add role', null, null, /Step 1: choose a role\./],
    ['Timeout', 'Step 1 minutes', '0', /Step 1: timeout must be 1 to 40320 minutes\./],
    [null, 'Name', '', /Name required/],
  ]) {
    if (stepKind) await chooseOption(editor.querySelector('.command-step select'), stepKind);
    if (field) await typeValue(labelled(editor, field), value);
    await clickSave(editor);
    assert.match(plan.h.toast().textContent, message);
  }
  assert.equal(plan.writes.length, 0);
});

test('command restrictions use name pickers and the log event is a dropdown of real events', async () => {
  const { h, writes } = commandEditorHarness();
  const kick = (extra = {}) => ({ name: 'kick', scope: 'global', effective: commandFixture('kick', { kind: 'kick', params: { default_reason: 'x' } }, extra) });
  const modal = await h.app.editCommand(kick({ channels: ['9007199254740995'], log_event: 'custom_event' }));
  assert.deepEqual(pickerChips(modal, 'Only in these channels'), ['#mod-chat']);
  await chooseOption(labelled(modal, 'Only these roles'), '@Moderators');
  assert.deepEqual(pickerChips(modal, 'Only these roles'), ['@Moderators']);
  assert.equal(findNode(modal, n => n.localName === 'input' && /role ids|channel ids/.test(n.getAttribute('placeholder') || '')), null);
  const log = labelled(modal, 'Log event');
  assert.deepEqual([log.localName, log.value, [...log.options].map(textOf)],
    ['select', 'custom_event', ['None', 'custom_event (not a log event)', 'Member join', 'Mod action', 'Plan executed', 'System', 'Voice join']]);
  await clickSave(modal);
  assert.deepEqual({ log_event: writes[0].body.data.log_event, roles: writes[0].body.data.roles, channels: writes[0].body.data.channels },
    { log_event: 'custom_event', roles: ['9007199254740993'], channels: ['9007199254740995'] });
  for (const [choice, expected] of [['Plan executed', 'plan_executed'], ['None', '']]) {
    const next = await h.app.editCommand(kick());
    await chooseOption(labelled(next, 'Log event'), choice);
    await clickSave(next);
    assert.equal(writes.at(-1).body.data.log_event, expected);
  }
});

test('allowed roles are picked per server, summarized, kept by edits, and follow Applies to scope', async () => {
  const grantLabel = 'Also allow these roles';
  const { h, writes } = commandEditorHarness();
  const kick = commandFixture('kick', { kind: 'kick', params: { default_reason: 'x' } });
  let modal = await h.app.editCommand(builtinRecord(kick));
  assert.match(textOf(modal), /Members with one of these roles can use it without the permission above\. Never for Bot owner only\./);
  await chooseOption(labelled(modal, grantLabel), '@Moderators');
  assert.deepEqual(pickerChips(modal, grantLabel), ['@Moderators']);
  assert.match(commandSummary(modal), /Mods and up or 1 allowed role\./);
  await chooseOption(labelled(modal, 'Permission'), 'Bot owner only');
  assert.doesNotMatch(commandSummary(modal), /allowed role/);
  await chooseOption(labelled(modal, 'Permission'), 'Mods and up');
  await clickSave(modal);
  assert.deepEqual(writes[0].body.data.grant_roles, ['9007199254740993']);

  const saved = { ...kick, grant_roles: ['9007199254740993'] };
  modal = await h.app.editCommand(builtinRecord(saved, { guild_override: saved }));
  assert.deepEqual(pickerChips(modal, grantLabel), ['@Moderators']);
  await typeValue(labelled(modal, 'Cooldown'), '3');
  await clickSave(modal);
  assert.deepEqual([writes[1].body.data.grant_roles, writes[1].body.data.cooldown_secs], [['9007199254740993'], 3]);

  h.app.state.guildId = '0';
  modal = await h.app.editCommand({ name: 'greet', scope: 'global', effective: greetCmd() });
  assert.deepEqual([labelled(modal, grantLabel), Boolean(labelled(modal, 'Only these roles'))], [undefined, true]);

  const owner = commandEditorHarness({ owner: true });
  const greet = commandFixture('greet', { kind: 'plan', params: { steps: [{ type: 'reply', template: 'hi' }] } }, { grant_roles: ['9007199254740993'] });
  const record = { name: 'greet', scope: 'guild', effective: greet, guild_override: greet, global: null };
  modal = await owner.h.app.editCommand(record);
  assert.deepEqual(pickerChips(modal, grantLabel), ['@Moderators']);
  assert.equal(labelled(modal, 'Applies to').closest('section'), [...modal.querySelectorAll('.editor-section')].at(-1));
  await chooseOption(labelled(modal, 'Applies to'), 'Global (all servers)');
  assert.equal(labelled(modal, grantLabel), undefined);
  assert.doesNotMatch(commandSummary(modal), /allowed role/);
  await chooseOption(labelled(modal, 'Applies to'), 'This server only');
  assert.deepEqual(pickerChips(modal, grantLabel), ['@Moderators']);
  assert.match(commandSummary(modal), /Mods and up or 1 allowed role/);
  await clickSave(modal);
  assert.deepEqual([owner.writes[0].body.scope, owner.writes[0].body.data.grant_roles], ['guild', ['9007199254740993']]);

  modal = await owner.h.app.editCommand(record);
  await chooseOption(labelled(modal, 'Applies to'), 'Global (all servers)');
  await clickSave(modal);
  assert.deepEqual([owner.writes[1].body.scope, 'grant_roles' in owner.writes[1].body.data], ['global', false]);
});

test('the command summary reads the form live in plain words', async () => {
  const { h } = commandEditorHarness();
  const modal = await h.app.editCommand({
    name: 'ban', scope: 'global',
    effective: commandFixture('ban', { kind: 'ban', params: { default_reason: 'r', delete_days: 1 } },
      { usage: '!ban @user reason', response: 'Banned {target}', cooldown_secs: 5 }),
  });
  assert.equal(commandSummary(modal),
    '!ban @user reason: bans the target, deletes 1 day of messages and replies “Banned {target}”. Mods and up, 5s cooldown. Logs Mod action.');
  await chooseOption(labelled(modal, 'Permission'), 'Everyone');
  await typeValue(labelled(modal, 'Cooldown'), '0');
  await chooseOption(labelled(modal, 'Delete messages'), 'Keep messages');
  await chooseOption(labelled(modal, 'Log event'), 'None');
  await setChecked(modal.querySelector('.rule-toggles input[type="checkbox"]'), false);
  assert.equal(commandSummary(modal),
    '!ban @user reason: bans the target and replies “Banned {target}”. Everyone. Off: the bot replies that it is disabled.');
});

test('acknowledged command deletion exposes Retry when the config refresh fails', async () => {
  const methods = [];
  const h = harness(async (url, options) => {
    if (url.endsWith('/server-names')) return response({ roles: [], channels: [] });
    methods.push(options.method);
    if (options.method === 'DELETE') return response({ ok: true });
    throw new Error('refresh unavailable');
  });
  h.app.state.config = { commands: [] };
  h.app.state.tab = 'commands';
  const modal = await h.app.editCommand({ name: 'hello', scope: 'guild', effective: { name: 'hello', behavior: { kind: 'plan', params: { steps: [] } } } });
  await clickButton(modal, 'Delete');
  assert.deepEqual({ methods, config: h.app.state.config, open: modal.isConnected }, { methods: ['DELETE', 'POST'], config: null, open: false });
  assertAccessible(button(h.nodes.get('#content'), 'Retry'));
});

// --- Section 2: Workspace deadlines, labels, appearance and short help ---

test('read views retain request deadlines and cancel obsolete reads without rendering errors', async () => {
  for (const tab of ['analytics', 'events', 'bans', 'actions']) {
    const signals = [];
    const h = harness((_url, options) => new Promise((_resolve, reject) => {
      signals.push(options.signal);
      options.signal.addEventListener('abort', () => reject(Object.assign(new Error('aborted'), { name: 'AbortError' })), { once: true });
    }));
    h.app.state.config = {
      enrollment_id: 'membership', settings: {}, rules: [], commands: [], badwords: [], log_channels: [], templates: [], event_types: [],
    };
    h.app.navigate(tab);
    await settle();
    const deadlines = [...h.timers.values()].filter(timer => timer.delay === 30000);
    assert.ok(deadlines.length > 0, `${tab} must bound loading`);
    for (const deadline of deadlines) await deadline.fn();
    assert.ok(signals.every(s => s.aborted), `${tab} aborts timed-out reads`);
    assert.match(textOf(h.nodes.get('#content')), /Request timed out/);
    assert.equal(countDelays(h, 30000), 0);
    h.app.navigate(tab);
    await settle();
    const pending = signals.at(-1);
    h.app.navigate('templates');
    await settle();
    assert.deepEqual([pending.aborted, countDelays(h, 30000)], [true, 0]);
    assert.doesNotMatch(textOf(h.nodes.get('#content')), /Request timed out|Failed to fetch/);
  }
});

test('template field labels exclude control values and appearance survives blocked storage', async () => {
  const h = harness(undefined, { get() { throw new Error('blocked'); }, set() { throw new Error('blocked'); } });
  const picker = h.document.querySelector('select[aria-label="Appearance"]');
  picker.value = 'dark';
  await fire(picker, 'change');
  assert.deepEqual([h.document.documentElement.dataset.theme, h.document.documentElement.dataset.mantineColorScheme], ['dark', 'dark']);
  h.app.state.me.is_bot_owner = true;
  h.app.state.config = { templates: [{ event: 'member_join', effective: 'Welcome {user}' }] };
  h.app.navigate('templates');
  await settle();
  assert.deepEqual(
    [
      picker.isConnected,
      h.document.querySelector('[aria-label="Appearance"] [aria-pressed="true"]').getAttribute('aria-label'),
      h.document.documentElement.dataset.theme,
      h.document.documentElement.dataset.mantineColorScheme,
    ],
    [false, 'Dark theme', 'dark', 'dark'],
  );
  for (const label of h.nodes.get('#content').querySelectorAll('.field > label')) {
    assert.ok(['Message template', 'Save to'].includes(label.textContent));
    assert.equal(label.control?.labels[0], label);
  }
});

test('workspace and community pages keep explanatory text short and move details into collapsed notes', async () => {
  const config = {
    enrollment_id: 'membership', settings: { prefix: '!', bot_name: 'Guard' }, settings_override: {}, global_settings: { prefix: '!' },
    badwords: [], known_spam: [], known_bad_images: [], log_channels: [{ event: 'message_delete', effective: null, scope: 'guild' }],
    rules: [
      { rule_id: 'badword', name: 'Badwords', description: 'Blocks listed words.', effective: { enabled: true, dry_run: false, params: {}, actions: [{ at: 1, action: 'warn' }] } },
      { rule_id: 'known_spam', name: 'Known spam', description: 'Bans confirmed spam.', effective: { enabled: true, dry_run: true, params: {}, actions: [] } },
    ],
    commands: [{ name: 'ping', scope: 'guild', effective: { name: 'ping', category: 'util', description: 'Ping', permission: 'everyone', enabled: true } }],
  };
  for (const [tab, intro] of [
    ['rules', /Each rule catches one kind of abuse/], ['badwords', /Block words and phrases/],
    ['known-spam', /Ban members who post spam/], ['known-bad-images', /Ban images you've already confirmed/],
    ['commands', /Change command replies/], ['logchannels', /Pick a channel in this server for each kind of event report/],
    ['bans', /Bans the bot made or saw in Discord/], ['actions', /The latest 50 requests sent to the bot/],
    ['cases', /Moderation cases for this server/], ['settings', /Members with a listed role can sign in and open this server only/],
  ]) {
    const h = harness(async url => response(
      /access-roles/.test(url) ? { roles: [], revision: 'r1', ttl_secs: 30 }
        : /case-delete-roles/.test(url) ? { roles: [], revision: 'r1' }
          : /cases/.test(url) ? { cases: [] } : /bans|actions/.test(url) ? [] : { events: 0, warns: 0, bans: 0, cases: 0 },
    ));
    const content = await openTab(h, tab, config);
    assert.match(content.textContent, intro, tab);
    assertShortHelp(content, tab);
  }
  const h = harness(async () => response(analyticsSummary(30)));
  h.app.state.config = ANALYTICS_CONFIG;
  const panel = h.app.tabAnalytics();
  await settle();
  const lines = [...(await openTooltip(panel.querySelector('.tooltip-trigger'))).querySelectorAll('.tooltip-line')].map(l => l.textContent);
  assert.ok(lines.length > 1, 'the tooltip is split into lines');
  for (const line of lines) assert.ok(line.split(/\s+/).length <= 20, line);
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

test('honeypot switch shows the kick action that save submits', async () => {
  const calls = [];
  const h = harness(async (_url, options) => {
    if (options.method === 'PUT') calls.push(JSON.parse(options.body));
    return response({ settings: {}, rules: [], commands: [], log_channels: [], badwords: [] });
  });
  const modal = await h.app.editRule({ name: 'Live pattern', rule_id: 'custom:0123456789abcdef', effective: patternRule('Live pattern', false) });
  const type = findNode(modal, n => n.localName === 'select' && [...n.options].some(o => o.value === 'honeypot_role'));
  type.value = 'honeypot_role';
  await fire(type, 'change');
  const action = findNode(modal, n => n.localName === 'select' && [...n.options].some(o => o.value === 'kick') && ![...n.options].some(o => o.value === 'honeypot_role'));
  assert.equal(action.value, 'kick');
  await typeEnter(labelled(modal, 'Honeypot role'), '42');
  await clickSave(modal);
  assert.deepEqual(
    [calls[0].data.actions[0].action, calls[0].data.dry_run, calls[0].data.params.kind, calls[0].data.params.role_id, action.value],
    ['kick', false, 'honeypot_role', '42', 'kick'],
  );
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

test('built-in onboarding trap starts off, warns on unsafe setup, and saves a guild role', async () => {
  const roleId = '22', removableId = String((1n << 60n) + 7n), reason = '[Automod] Kicked for suspected bot (onboarding)';
  const original = {
    enabled: false, dry_run: true, skip_moderators: true, log_automod: true, open_case: true,
    params: { role_id: null, join_window_minutes: 30 }, actions: [{ at: 1, action: 'kick', reason }],
  };
  const { h, writes, openFromRules } = onboardingHarness({
    effective: original,
    roles: [
      { id: roleId, name: 'Anti-bot', managed: false },
      { id: removableId, name: 'Newcomer', managed: false },
      { id: '24', name: 'Managed', managed: true },
    ],
    onboardingTrap: {
      bot_can_kick: false,
      roles_at_or_above_bot: [roleId],
      roles_with_grants: [roleId],
      roles_with_member_grants: [roleId],
    },
  });
  h.app.navigate('rules');
  const card = h.nodes.get('#content');
  assert.match(textOf(card), /Onboarding bot trap.*disabled/s);
  assert.match(findNode(card, n => n.localName === 'a' && textOf(n) === 'Onboarding bot trap setup guide').getAttribute('href'), /docs\/ONBOARDING-BOT-TRAP\.md$/);

  let { modal } = await openFromRules();
  const field = (label) => pickerLabelled(modal, label);
  assert.deepEqual([field('Enabled').disabled, field('Join window (minutes)').value, field('Recent-message cleanup (minutes)').value, field('Kick reason').value],
    [true, '30', '0', reason]);
  await chooseOption(field('Trap role'), '@Anti-bot');
  assert.deepEqual([field('Enabled').checked, field('Enabled').disabled], [false, false]);
  field('Enabled').checked = true;
  await fire(field('Enabled'), 'change');
  for (const warning of [/lacks Kick Members/, /below jModGuard’s highest role/, /grants permissions or channel access/, /individual channel permission grant/]) {
    assert.match(textOf(modal), warning);
  }
  await typeValue(field('Join window (minutes)'), '0');
  await typeValue(field('Recent-message cleanup (minutes)'), '25');
  assert.deepEqual([...field('Roles to remove before kicking').options].map(o => o.value).filter(Boolean), [removableId]);
  await chooseOption(field('Roles to remove before kicking'), '@Newcomer');
  await clickSave(modal);
  assert.equal(writes.length, 1);
  assert.deepEqual(
    { scope: writes[0].scope, expected: writes[0].expected, data: writes[0].data },
    {
      scope: 'guild',
      expected: original,
      data: {
        ...original,
        enabled: true,
        params: { role_id: roleId, join_window_minutes: 0, cleanup_window_minutes: 25, remove_role_ids: [removableId] },
      },
    },
  );
  await settle();
  assert.match(textOf(card), /lacks Kick Members/);
  assert.match(textOf(card), /individual channel permission grant/);

  ({ modal } = await openFromRules());
  assert.equal(field('Recent-message cleanup (minutes)').value, '25');
  await fire(pickerByName(modal, 'Remove @Newcomer'), 'click');
  await typeValue(field('Recent-message cleanup (minutes)'), '0');
  await fire(pickerByName(modal, 'Remove @Anti-bot'), 'click');
  assert.equal(field('Enabled').disabled, true);
  await clickSave(modal);
  assert.deepEqual(
    { enabled: writes[1].data.enabled, params: writes[1].data.params, expected: writes[1].expected },
    { enabled: false, params: { role_id: null, join_window_minutes: 0, cleanup_window_minutes: 0, remove_role_ids: [] }, expected: writes[0].data },
  );
});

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

for (const [label, inactive] of [['Enabled', false], ['Dry-run (log only)', true]]) {
  test(`delegated settings can restore a saved live onboarding removal policy after changing ${label}`, async () => {
    const effective = delegatedTrapRule(true, false);
    const { h, record, expectCleanupSave } = onboardingHarness({
      access: 'settings', effective, roles: [{ id: '22', name: 'Anti-bot' }, { id: '24', name: 'Other trap' }],
    });
    const modal = await h.app.editRule(record);
    const toggle = () => pickerLabelled(modal, label);
    const joinWindow = () => pickerLabelled(modal, 'Join window (minutes)');
    const trapRole = () => labelled(modal, 'Trap role');
    await typeValue(pickerLabelled(modal, 'Recent-message cleanup (minutes)'), '12');
    assert.deepEqual([joinWindow().disabled, trapRole()], [true, undefined]);
    await setChecked(toggle(), inactive);
    assert.deepEqual([toggle().checked, toggle().disabled], [inactive, false], 'the saved live policy can be restored');

    await typeValue(joinWindow(), '45');
    assert.equal(toggle().disabled, true, 'a changed join window requires Manage Server');
    await typeValue(joinWindow(), '30');
    assert.equal(toggle().disabled, false);
    await chooseOption(trapRole(), '@Other trap');
    assert.equal(toggle().disabled, true, 'a changed trap role requires Manage Server');
    await chooseOption(trapRole(), '@Anti-bot');
    assert.equal(toggle().disabled, false);

    await setChecked(toggle(), !inactive);
    assert.deepEqual(
      [toggle().checked, joinWindow().disabled, trapRole(), pickerLabelled(modal, 'Recent-message cleanup (minutes)').value],
      [!inactive, true, undefined, '12'],
    );
    await expectCleanupSave(modal, effective);
  });
}

test('No links or media preset requires channels and saves ordered actions and reply settings', async () => {
  const writes = [];
  const channels = [
    ['70', 'general', 'text'], ['71', 'news', 'announcement'], ['72', 'voice', 'voice'], ['73', 'events', 'stage'],
    ['74', 'topics', 'forum'], ['75', 'gallery', 'media'], ['76', 'rooms', 'category'], ['77', 'unknown', 'other'],
  ].map(([id, name, kind]) => ({ id, name, kind }));
  const h = harness(async (url, options) => {
    if (options.method === 'PUT') {
      const { data } = JSON.parse(options.body);
      const id = url.split('/').pop();
      assert.match(id, /^custom:[0-9a-f]{16}$/);
      writes.push(data);
      return response({ ok: true, config_patch: { kind: 'rule', id, scope: 'guild', value: data } });
    }
    return response({ roles: [], channels, media_preset_channel_kinds: ['text', 'announcement', 'voice', 'stage'] });
  });
  h.app.state.config = { enrollment_id: 'membership', rules: [] };
  h.app.navigate('rules');
  await clickButton(h.nodes.get('#content'), 'No links or media');
  const modal = h.nodes.get('.mantine-Modal-content');
  const enabled = labelled(modal, 'Enabled');
  assert.deepEqual([enabled.checked, enabled.disabled, labelled(modal, 'Skip moderators').checked], [false, true, true]);
  for (const label of ['Links', 'Attachments and images', 'GIF picker links', 'Stickers']) assert.equal(labelled(modal, label).checked, true, label);
  const channelPicker = labelled(modal, 'Only check these channels');
  assert.deepEqual([[...channelPicker.options].map(o => o.value), channelPicker.closest('.id-picker').querySelector('input')], [['', '70', '71', '72', '73'], null]);
  const pickChannel = async (id) => { channelPicker.value = id; await fire(channelPicker, 'change'); };
  await pickChannel('70');
  assert.equal(enabled.disabled, false);
  await fire(enabled, 'click');
  assert.equal(enabled.checked, true);
  await fire(iconAction(modal, 'Remove #general'), 'click');
  assert.deepEqual([enabled.checked, enabled.disabled], [false, true]);
  await pickChannel('71');
  await fire(enabled, 'click');
  await typeEnter(labelled(modal, 'Skip roles'), '7');
  const conflicts = () => [...modal.querySelectorAll('.picker-chip.badge-error')].map(textOf);
  await chooseOption(labelled(modal, 'Skip channels'), '#general');
  await pickChannel('70');
  assert.deepEqual(conflicts(), ['#general (also in Only check these channels)', '#general (also in Skip channels)']);
  await clickSave(modal);
  assert.deepEqual([writes.length, modal.isConnected, h.app.isDirty(), h.toast().textContent], [0, true, true,
    '#general is in both Skip channels (under Exceptions) and Only check these channels (under Scope). Remove it from one list, then save.']);
  await fire([...modal.querySelectorAll('[aria-label="Remove #general"]')].at(-1), 'click');
  assert.deepEqual(conflicts(), []);

  await clickButton(modal, 'Add action');
  assert.equal(labelled(modal, 'Delete reply after (seconds)').value, '10');
  await typeValue(labelled(modal, 'Delete reply after (seconds)'), '0');
  await typeValue(labelled(modal, 'Reply text'), '{user} Try another channel. <:wave:12>');
  await typeValue(labelled(modal, 'Allowed domains'), 'example.test');
  await fire(iconAction(modal, 'Move action 3 up'), 'click');
  await clickSave(modal);

  assert.equal(writes.length, 1);
  const [saved] = writes;
  assert.deepEqual(
    {
      name: saved.name, preset: saved.params.preset, enabled: saved.enabled, dry_run: saved.dry_run,
      include_channels: saved.include_channels, whitelist_roles: saved.whitelist_roles,
      allowed_domains: saved.params.allowed_domains, channel_reply: saved.params.channel_reply,
      actions: saved.actions.map(a => a.action),
    },
    {
      name: 'No links or media', preset: 'no_links_or_media', enabled: true, dry_run: true,
      include_channels: ['71'], whitelist_roles: ['7'], allowed_domains: ['example.test'],
      channel_reply: { template: '{user} Try another channel. <:wave:12>', delete_after_seconds: 0 },
      actions: ['delete', 'channel_reply', 'log'],
    },
  );
});

test('No links or media reports removed channels and uses the saved disabled state', async () => {
  const id = 'custom:01234567';
  const rule = {
    name: 'No links or media', enabled: true, dry_run: false,
    params: { kind: 'channel_content', preset: 'no_links_or_media', links: true },
    actions: [{ at: 1, action: 'delete' }], include_channels: ['70'],
  };
  const h = harness(async (_url, options) => {
    if (options.method === 'PUT') {
      const { data } = JSON.parse(options.body);
      assert.deepEqual([data.enabled, data.include_channels], [true, ['70']]);
      return response({ ok: true, config_patch: { kind: 'rule', id, scope: 'guild', value: { ...data, enabled: false, include_channels: [] } } });
    }
    return response({ roles: [], channels: [], media_preset_channel_kinds: ['text'] });
  });
  const record = { rule_id: id, name: rule.name, effective: rule, guild_override: rule };
  h.app.state.config = { enrollment_id: 'membership', rules: [record] };
  await clickSave(await h.app.editRule(record));
  assert.deepEqual(
    [
      h.nodes.get('.mantine-Modal-content'),
      h.app.state.config.rules[0].effective.enabled,
      Array.from(h.app.state.config.rules[0].effective.include_channels),
      h.toast().textContent,
    ],
    [null, false, [], 'Rule saved. Removed 1 unavailable channel. The rule is now off.'],
  );
});

for (const [id, params, spam] of [
  ['mention_spam', {}, false],
  ['custom:0123456789abcdef', { kind: 'word', words: ['scam'] }, false],
  ['attachment_flood', { mode: 'exact_image', min_channels: 3, min_attachments: 2, window_secs: 60 }, true],
  ['repeat_text', { mode: 'exact_text', min_channels: 3, min_length: 20, window_secs: 60 }, true],
]) {
  test(`${id} ban editor defaults safely, persists purge and preserves legacy days`, async () => {
    const calls = [];
    const h = harness(async (_url, options) => {
      if (options.method === 'PUT') calls.push(JSON.parse(options.body));
      return response({ settings: {}, rules: [], commands: [], log_channels: [], badwords: [] });
    });
    const effective = {
      name: 'Spam', enabled: true, dry_run: false, params,
      actions: [...(spam ? [{ at: 1, action: 'delete' }] : []), { at: 1, action: 'ban', delete_days: 0 }],
    };
    const edit = data => h.app.editRule({ name: 'Spam', rule_id: id, effective: data });
    const banSelect = modal => [...modal.querySelectorAll('select')].find(s => [...s.options].some(o => o.textContent === 'Delete last hour'));
    const banState = data => { const a = data.actions.find(x => x.action === 'ban'); return [a.delete_days, Boolean(a.purge_last_hour)]; };
    const roundTrip = async (data, expectedVal, pick) => {
      const modal = await edit(data);
      assert.equal(banSelect(modal).value, expectedVal);
      if (pick) await chooseOption(banSelect(modal), pick);
      await clickSave(modal);
      return calls.at(-1).data;
    };
    let saved = await roundTrip(effective, 'ban');
    assert.deepEqual(banState(saved), [0, false]);
    saved = await roundTrip(saved, 'ban', 'Delete last hour');
    assert.deepEqual(banState(saved), [0, true]);
    saved = await roundTrip(saved, 'purge', 'Keep messages');
    assert.deepEqual(banState(saved), [0, false]);

    const legacy = structuredClone(effective);
    legacy.actions.at(-1).delete_days = 1;
    saved = await roundTrip(legacy, 'legacy');
    assert.equal(saved.actions.at(-1).delete_days, 1, 'unchanged save keeps one day');
    saved = await roundTrip(saved, 'legacy', 'Delete last hour');
    assert.deepEqual([saved.actions.at(-1).delete_days, saved.actions.at(-1).purge_last_hour], [0, true]);
    if (spam) {
      let modal = await edit(saved);
      findNode(findNode(modal, n => n.localName === 'label' && textOf(n).includes('Dry-run (log only)')), n => n.localName === 'input').checked = true;
      await clickSave(modal);
      const dry = calls.at(-1).data;
      assert.deepEqual([dry.actions.map(a => a.action), dry.actions[0].purge_last_hour], [['log'], true]);
      modal = await edit(dry);
      assert.equal(banSelect(modal).value, 'purge');
    }
  });
}

// --- Section 4: Auth loss and transient errors ---

test('non-auth API errors and 401-like references preserve Members polling and sign-in state', async () => {
  const h = harness(async url => response(url.endsWith('/member-sync') ? { status: 'running', phase: 'members', progress_revision: 1 } : { members: [] }));
  const me = h.app.state.me;
  memberView(h, 'member-enrollment');
  await settle();
  const references = [
    '401', '(401)', 'req-401/ref', 'ref 401 retry',
    ...Array.from({ length: 6 }, (_, at) => 'abcde'.slice(0, at) + '401' + 'abcde'.slice(at)),
  ];
  for (const status of [400, 403, 404, 409, 429, 500, 503]) {
    for (const reference of references) {
      assert.equal(h.app.handleAuthLoss({ status, message: `Request ${reference} is unavailable` }), false, `${status}: ${reference}`);
      assert.equal(h.app.state.me, me);
    }
  }
  for (const status of [429, ...Array.from({ length: 100 }, (_, offset) => 500 + offset)]) {
    assert.equal(h.app.handleAuthLoss(Object.assign(new Error('temporary failure'), { status })), false);
    assert.ok(countDelays(h, 10000) > 0, String(status));
    assert.equal(h.app.state.me, me, String(status));
  }
});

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

// --- Section 5: Known-bad images ---

const knownBadInputs = panel => ['input[data-search]', 'input[data-hash]', 'input[data-note]'].map(s => panel.querySelector(s));
const knownBadRow = (hash, extra = {}) => ({ hash, added_at: '2026-01-01T00:00:00Z', added_via: 'webui', actor: 'unknown', note: null, ...extra });

async function fillKnownBad(panel, hash, note) {
  const [, digest, noteInput] = knownBadInputs(panel);
  await typeValue(digest, hash);
  if (note !== undefined) await typeValue(noteInput, note);
}

async function knownBadHarness({ rows = [], revision = '1'.repeat(32), onRequest, canonical = false } = {}) {
  const requests = [];
  const state = { rows: structuredClone(rows), revision };
  const config = () => ({ enrollment_id: 'fixture-membership', known_bad_images: state.rows, config_revision: state.revision, log_channels: [] });
  const h = harness(async (url, options) => {
    requests.push({ url, options });
    if (onRequest) {
      const override = await onRequest(url, options, state, config);
      if (override !== undefined) return override;
    }
    if (url.endsWith('/config')) return response(config());
    if (canonical && options.method === 'POST') {
      const payload = JSON.parse(options.body);
      const hash = payload.hash.toLowerCase();
      const existing = state.rows.find(row => row.hash === hash);
      const row = existing || knownBadRow(hash, { note: payload.note?.trim() || null });
      const prev = state.revision;
      if (!existing) { state.revision = String(Number(prev[0]) + 1).repeat(32); state.rows = [row, ...state.rows]; }
      return response({
        ok: true, changed: !existing,
        config_patch: { kind: 'known_bad_images', operation: 'add', value: row, previous_revision: prev, revision: state.revision },
      });
    }
    if (canonical && options.method === 'DELETE') {
      const hash = url.split('/').pop(), prev = state.revision;
      state.revision = String(Number(prev[0]) + 1).repeat(32);
      state.rows = state.rows.filter(r => r.hash !== hash);
      return response({ ok: true, changed: true, config_patch: { kind: 'known_bad_images', operation: 'delete', value: hash, previous_revision: prev, revision: state.revision } });
    }
    return response({ ok: true, changed: true });
  });
  h.app.state.config = config();
  const mount = async () => { const panel = h.app.tabKnownBadImages(); await settle(); return panel; };
  return {
    h, requests, state, mount, panel: await mount(),
    hashes: () => Array.from(h.app.state.config.known_bad_images, r => r.hash),
    drafts: p => knownBadInputs(p).slice(1).map(i => i.value),
  };
}

test('known-bad images renders hash-only metadata and searches without re-fetching', async () => {
  const { requests, panel } = await knownBadHarness({
    rows: [knownBadRow('ab'.repeat(32), { note: 'confirmed spam' }), knownBadRow('cd'.repeat(32), { added_at: '2026-01-02T00:00:00Z', note: 'other' })],
  });
  assert.match(textOf(panel), /confirmed spam/);
  assert.match(textOf(panel), /unknown/);
  await typeValue(knownBadInputs(panel)[0], 'confirmed');
  assert.match(textOf(panel), /confirmed spam/);
  assert.doesNotMatch(textOf(panel), /cdcdcdcd/);
  assert.deepEqual([requests.length, button(panel, 'Add hash').disabled], [0, true]);
  await typeValue(knownBadInputs(panel)[1], 'ab'.repeat(32));
  assert.equal(button(panel, 'Add hash').disabled, false);
});

test('known-bad image add and remove apply canonical rows, clear drafts, and keep duplicate notes', async () => {
  const hash = 'ab'.repeat(32), later = knownBadRow('cd'.repeat(32), { added_at: '2026-01-02T00:00:00Z', note: 'older listing' });
  const { h, requests, mount, hashes, drafts, panel: firstPanel } = await knownBadHarness({ rows: [later], canonical: true });
  await fillKnownBad(firstPanel, hash.toUpperCase(), '  confirmed spam  ');
  await clickButton(firstPanel, 'Add hash');
  await settle();
  assert.deepEqual([hashes(), h.app.state.config.known_bad_images[0].note, requests.length, requests[0].options.headers['x-jmodguard-enrollment']],
    [[hash, later.hash], 'confirmed spam', 1, 'fixture-membership']);

  let panel = await mount();
  assert.deepEqual([...drafts(panel), h.app.isDirty()], ['', '', false]);
  await fillKnownBad(panel, hash, 'different note');
  await clickButton(panel, 'Add hash');
  assert.deepEqual([requests.length, h.app.state.config.known_bad_images[0].note, hashes().length], [2, 'confirmed spam', 2]);

  panel = await mount();
  await fire(iconAction(panel, 'Remove'), 'click');
  await settle();
  const removal = requests.find(r => r.options.method === 'DELETE');
  assert.deepEqual([hashes(), requests.length, removal.options.headers['x-jmodguard-enrollment'], removal.url.endsWith(hash)],
    [[later.hash], 3, 'fixture-membership', true]);
});

for (const scenario of ['concurrent write', 'recovered save', 'bare acknowledgement']) {
  test(`known-bad image add reloads the authoritative list after a ${scenario}`, async () => {
    const before = '1'.repeat(32), observed = '2'.repeat(32), current = '3'.repeat(32);
    const hash = 'ab'.repeat(32), newer = 'cd'.repeat(32);
    const { h, requests, panel, mount, hashes, drafts } = await knownBadHarness({
      revision: before,
      onRequest: async (url) => {
        if (url.endsWith('/config')) {
          return response({
            enrollment_id: 'fixture-membership', config_revision: current,
            known_bad_images: [knownBadRow(newer, { note: 'newer listing' })], log_channels: [],
          });
        }
        if (scenario === 'bare acknowledgement') return response({ ok: true, changed: true });
        if (scenario === 'recovered save' && requests.length === 1) return response({ code: 'save_pending' });
        return response({
          ok: true, changed: true,
          config_patch: {
            kind: 'known_bad_images', operation: 'add', value: knownBadRow(hash),
            previous_revision: scenario === 'recovered save' ? before : observed, revision: observed,
          },
        });
      },
    });
    await fillKnownBad(panel, hash, 'saved note');
    await clickButton(panel, 'Add hash');
    if (scenario === 'recovered save') {
      assert.equal(requests.length, 1);
      await clickButton(panel, 'Add hash');
      assert.deepEqual([requests[1].options.headers['x-jmodguard-save-lookup'], requests[1].options.headers['x-jmodguard-save']],
        ['1', requests[0].options.headers['x-jmodguard-save']]);
    }
    assert.deepEqual([requests.at(-1).url, hashes(), ...drafts(await mount()), h.app.isDirty()],
      [`/api/guilds/${h.app.state.guildId}/config`, [newer], '', '', false]);
  });
}

test('known-bad image acknowledgement cannot replace the switched guild list', async () => {
  const before = '1'.repeat(32), after = '2'.repeat(32), hash = 'ab'.repeat(32), otherHash = 'cd'.repeat(32);
  let acknowledge;
  const { h, requests, panel, hashes } = await knownBadHarness({
    revision: before,
    onRequest: async (url) => url.endsWith('/config')
      ? response({ enrollment_id: 'other-membership', config_revision: before, known_bad_images: [knownBadRow(otherHash)], log_channels: [] })
      : new Promise(resolve => {
        acknowledge = () => resolve(response({
          ok: true, changed: true,
          config_patch: { kind: 'known_bad_images', operation: 'add', value: knownBadRow(hash), previous_revision: before, revision: after },
        }));
      }),
  });
  const [origin, destination] = h.app.state.guilds.map(g => g.id);
  h.app.state.tab = 'known-bad-images';
  await fillKnownBad(panel, hash);
  const saving = clickButton(panel, 'Add hash');
  await settle();
  assert.equal(typeof acknowledge, 'function');
  h.app.state.guildId = destination;
  assert.equal(await h.app.loadConfig(), true);
  acknowledge();
  await saving;
  assert.deepEqual([requests.map(r => r.url), hashes()], [[`/api/guilds/${origin}/known-bad-images`, `/api/guilds/${destination}/config`], [otherHash]]);
});

test('known-bad image delete succeeds after 429 without losing unrelated draft', async () => {
  const listed = 'ab'.repeat(32), draftHash = 'cd'.repeat(32);
  let deleteCalls = 0;
  const { h, mount, panel, hashes, drafts } = await knownBadHarness({
    rows: [knownBadRow(listed, { note: 'listed' })],
    onRequest: async (_url, options, state) => {
      if (options.method !== 'DELETE') return undefined;
      if (++deleteCalls === 1) return errResponse(429, { code: 'discord_rate_limited' });
      state.rows = [];
      return response({ ok: true, changed: true });
    },
  });
  await fillKnownBad(panel, draftHash, 'draft note');
  await fire(iconAction(panel, 'Remove'), 'click');
  await settle();
  assert.deepEqual([hashes().length, h.app.isDirty()], [1, true]);
  const next = await mount();
  await fire(iconAction(next, 'Remove'), 'click');
  await settle();
  assert.deepEqual([hashes().length, ...drafts(next), h.app.isDirty()], [0, draftHash, 'draft note', true]);
});

test('known-bad drafts do not restore after enrollment replacement', async () => {
  const { h, mount, panel, drafts } = await knownBadHarness({
    onRequest: async url => url.endsWith('/config') ? response({ enrollment_id: 'replacement', known_bad_images: [], log_channels: [] }) : undefined,
  });
  await fillKnownBad(panel, 'cd'.repeat(32), 'draft note');
  await h.app.handleEvent(async () => {
    h.app.state.config = { ...h.app.state.config, enrollment_id: 'replacement' };
    h.app.renderTab();
  }, {});
  await settle();
  assert.deepEqual([...drafts(await mount()), h.app.isDirty()], ['', '', false]);
});

// --- Section 6: Save idempotency and revision recovery ---

const roleInput = (h) => h.elements.find(n => n.localName === 'input' && /role id/i.test(n.getAttribute('placeholder') || ''));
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
      [list[1].opts.headers['x-jmodguard-save-lookup'], list[1].opts.headers['x-jmodguard-save'], state.writes, state.roles, roleInput(h).value, session.size],
      ['1', list[0].opts.headers['x-jmodguard-save'], 1, ['3'], '3', 0],
    );
  };
  return { fetchRoles, state, puts, expectRecovered };
}

for (const reload of [false, true]) test(`role retry preserves its captured revision after ${reload ? 'reload' : 'a sibling save remount'}`, async () => {
  const session = new Map(), config = settingsRoleConfig('abcdef0123456789abcdef0123456789');
  const mock = createRoleRevisionMock();
  let h = await openSettingsPage(mock.fetchRoles, session, config);
  await typeValue(roleInput(h), '2');
  await fire(roleSave(h), 'click');
  mock.state.roles = ['3'];
  mock.state.revision = '3'.repeat(32);
  if (reload) {
    h = await openSettingsPage(mock.fetchRoles, session, config);
    await typeValue(roleInput(h), '2');
  } else {
    await typeValue(h.elements.find(n => n.localName === 'input' && n.value === '!'), '?');
    await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Save'), 'click');
    await settle();
  }
  assert.equal(roleInput(h).value, '2', 'unrelated prefix save preserves the unresolved role draft');
  await fire(roleSave(h), 'click');
  mock.expectRecovered(h, session);
  await typeValue(roleInput(h), '4');
  await fire(roleSave(h), 'click');
  const next = mock.puts()[2];
  assert.deepEqual([next.body.revision, next.opts.headers['x-jmodguard-save-lookup'], mock.state.writes], ['3'.repeat(32), '0', 2]);
  assert.notEqual(next.opts.headers['x-jmodguard-save'], mock.puts()[0].opts.headers['x-jmodguard-save']);
});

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
  await typeValue(roleInput(h), '2');
  await fire(roleSave(h), 'click');
  if (recovering) {
    mock.expectRecovered(h, session);
  } else {
    assert.deepEqual([mock.puts().length, session.size, roleInput(h).value, h.app.isDirty()], [0, 0, '2', true]);
    assert.match(h.toast().textContent, /roles.*load/i);
  }
  mock.state.resolveInitial(response({ roles: [], case_delete_roles: ['1'], revision: originalRevision }));
  await settle();
  if (recovering) {
    assert.equal(roleInput(h).value, '3', 'the late initial read must not replace reconciled roles');
    await typeValue(roleInput(h), '4');
  }
  await fire(roleSave(h), 'click');
  const latest = mock.puts().at(-1);
    assert.deepEqual(
      [latest.opts.headers['x-jmodguard-save-lookup'], latest.body.revision, latest.body.roles, mock.state.writes, session.size, h.app.isDirty()],
      ['0', recovering ? currentRevision : originalRevision, recovering ? ['4'] : ['2'], recovering ? 2 : 1, 0, false],
    );
  });
}

const canonicalWire = v => Array.isArray(v)
  ? v.map(canonicalWire)
  : v && typeof v === 'object' ? Object.fromEntries(Object.keys(v).sort().map(k => [k, canonicalWire(v[k])])) : v;

async function lostRuleWindowSave(scope, canonicalizeInitial = false) {
  const h = await ruleSaveHarness({ scope, override: true });
  h.app.state.config.enrollment_id = 'abcdef0123456789abcdef0123456789';
  if (canonicalizeInitial) {
    const initial = canonicalWire(h.app.state.config.rules[0]);
    h.app.state.config.rules[0] = initial;
    await h.app.editRule(initial);
  }
  h.failures.lost = true;
  const params = labelled(h.document.querySelector('.mantine-Modal-content'), 'Window (seconds)');
  await typeValue(params, '12');
  await fire(h.elements.find(n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  return { h, params, first: h.calls.find(c => c.method === 'PUT') };
}

test('untouched rule reload recovers reordered nested parameters', async () => {
  const { h: first, first: original } = await lostRuleWindowSave('guild', true);
  assert.equal(first.session.size, 1);
  const current = canonicalWire(first.snapshot().rules[0]);
  const nextConfig = {
    enrollment_id: 'abcdef0123456789abcdef0123456789', settings: { prefix: '!', bot_name: '' },
    rules: [current], commands: [], badwords: [], templates: [], log_channels: [],
  };
  const calls = [];
  const next = harness(async (url, opts) => {
    calls.push({ url, opts, body: opts.body && JSON.parse(opts.body) });
    if (opts.method === 'PUT') { assert.equal(opts.headers['x-jmodguard-save-lookup'], '1'); return response({ ok: true }); }
    return response(nextConfig);
  }, new Map(), first.session);
  next.app.state.me.is_bot_owner = true;
  next.app.state.config = nextConfig;
  next.app.state.tab = 'rules';
  await next.app.editRule(current);
  await fire(next.elements.find(n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  const retry = calls.find(c => c.opts.method === 'PUT');
  assert.deepEqual(canonicalWire(original.body), canonicalWire(retry.body));
  assert.deepEqual([retry.opts.headers['x-jmodguard-save-lookup'], retry.opts.headers['x-jmodguard-save']], ['1', original.headers['x-jmodguard-save']]);
});

test('global rule retry after detection edits preserves a newer guild override', async () => {
  const { h, params, first } = await lostRuleWindowSave('global');
  assert.deepEqual([first.body.scope, first.body.clear_guild_override], ['global', true]);
  h.replaceOverride({ ...h.snapshot().rules[0].global, name: 'Newer override' });
  h.failures.lost = false;
  await typeValue(params, '12');
  await fire(h.save, 'click');
  const retry = h.calls.filter(c => c.method === 'PUT')[1];
  assert.deepEqual(retry.body, first.body);
  assert.deepEqual(
    [retry.headers['x-jmodguard-save-lookup'], retry.headers['x-jmodguard-save'], h.snapshot().rules[0].guild_override.name],
    ['1', first.headers['x-jmodguard-save'], 'Newer override'],
  );
});

test('nested command matching preserves array order and changed values as new saves', async () => {
  const calls = [], path = '/api/guilds/987654321098765432/commands/test';
  const h = harness(async (_, opts) => { calls.push(opts); throw new Error('lost'); }, new Map(), new Map());
  h.app.state.config = { enrollment_id: 'abcdef0123456789abcdef0123456789' };
  const body = {
    scope: 'guild',
    data: commandFixture('test', { kind: 'plan', params: { steps: [{ type: 'log', event: 'join', template: 'first' }, { type: 'reply', template: 'second' }] } },
      { category: '', description: '', usage: '', permission: 'everyone', log_event: '' }),
  };
  await assert.rejects(h.app.api(path, 'PUT', body));
  const reordered = structuredClone(body);
  reordered.data.behavior.params.steps[0] = { template: 'first', event: 'join', type: 'log' };
  await assert.rejects(h.app.api(path, 'PUT', reordered));
  reordered.data.behavior.params.steps.reverse();
  await assert.rejects(h.app.api(path, 'PUT', reordered));
  reordered.data.behavior.params.steps[0].template = 'changed';
  await assert.rejects(h.app.api(path, 'PUT', reordered));
  assert.deepEqual(calls.map(c => c.headers['x-jmodguard-save-lookup']), ['0', '1', '0', '0']);
  assert.equal(calls[0].headers['x-jmodguard-save'], calls[1].headers['x-jmodguard-save']);
  assert.notEqual(calls[1].headers['x-jmodguard-save'], calls[2].headers['x-jmodguard-save']);
  assert.notEqual(calls[2].headers['x-jmodguard-save'], calls[3].headers['x-jmodguard-save']);
});

// --- Section 7: Cases list and Members sync polling ---

for (const [label, payload, expectRows, pattern] of [
  ['50 summaries', () => {
    const ids = Array.from({ length: 50 }, (_, i) => String(i + 1).padStart(32, '0'));
    return { cases: ids, summaries: Object.fromEntries(ids.map(id => [id, { action: 'ban', outcome: 'succeeded', subject_id: '9007199254740993', occurred_at_ms: 1 }])) };
  }, 50, /BanSucceeded9007199254740993Not recorded/],
  ['missing summary', () => ({ cases: ['a'.repeat(32)] }), 1, /aaaaaaaa.*Summary unavailable/],
]) test(`Cases renders ${label} with one list request`, async () => {
  const calls = [];
  const h = harness(async url => { calls.push(url); return response(payload()); });
  const panel = h.app.tabCases();
  await settle();
  assert.deepEqual([calls.length, panel.querySelectorAll('tbody tr').length], [1, expectRows]);
  assert.match(calls[0], /\/cases\?/);
  assert.match(textOf(panel), pattern);
});

for (const mode of ['empty', 'timeout', 'refresh error']) test(`Cases loading transitions cleanly on ${mode}`, async () => {
  const calls = [], signals = [];
  let resolve;
  const h = harness((url, options) => {
    calls.push(url);
    signals.push(options.signal);
    return mode === 'timeout'
      ? new Promise((_r, reject) => options.signal.addEventListener('abort', () => reject(Object.assign(new Error('aborted'), { name: 'AbortError' }))))
      : new Promise(done => { resolve = done; });
  });
  const panel = h.app.tabCases();
  assert.match(panel.querySelector('[role="status"]').textContent, /Loading cases/);
  assert.equal(panel.querySelector('table'), null, 'hide the empty table while loading');
  if (mode === 'empty') {
    resolve(response({ cases: [], summaries: {} }));
    await settle();
    assert.deepEqual([calls.length, panel.querySelector('[role="status"]')], [1, null]);
    assert.match(textOf(panel), /No selected cases on this page/);
    return;
  }
  await settle();
  if (mode === 'timeout') {
    await [...h.timers.values()].find(t => t.delay === 30000).fn();
    assert.match(panel.querySelector('[role="alert"]').textContent, /Could not load cases: Request timed out/);
  } else {
    await clickButton(panel, 'Refresh');
    assert.deepEqual(signals.map(s => s.aborted), [true, false]);
    resolve(errResponse(503, { error: 'guild store is unavailable' }));
    await settle();
    assert.match(panel.querySelector('[role="alert"]').textContent, /Could not load cases: guild store is unavailable/);
  }
  assert.equal(panel.querySelector('[role="status"]'), null);
});

async function membersHarness(syncHandler, { navigate = false, extra } = {}) {
  const h = harness(async (url, options) => {
    if (url.endsWith('/member-sync')) return syncHandler(url, options);
    return extra ? extra(url, options) : response({ members: [], cases: [], log_channels: [], settings: {} });
  });
  const panel = navigate
    ? (h.app.state.config = { enrollment_id: 'membership' }, h.app.navigate('members'), h.nodes.get('#content'))
    : memberView(h);
  await settle();
  return { h, panel };
}

for (const [label, payload, checkDelay] of [
  ['import', { status: 'waiting', as_of: 1000, next_attempt_at: 301000, audit_recovery_status: 'complete', audit_recovery_next_attempt_at: null }, d => d >= 299000 && d <= 300000],
  [
    'audit recovery',
    { status: 'complete', as_of: 1000, next_attempt_at: null, audit_recovery_status: 'waiting', audit_recovery_next_attempt_at: 301000 },
    d => d >= 299000 && d <= 300000,
  ],
  [
    'earlier of simultaneous import and audit',
    { status: 'waiting', as_of: 1000, next_attempt_at: 301000, audit_recovery_status: 'waiting', audit_recovery_next_attempt_at: 121000 },
    d => d === 120000,
  ],
]) test(`Members waits for scheduled ${label} attempt`, async () => {
  const { h } = await membersHarness(async () => response(payload));
  assert.ok(countDelays(h, checkDelay) > 0, label);
  assert.equal(countDelays(h, 10000), 0, label);
});

for (const reason of ['permission_denied', 'pagination_stalled']) {
  test(`Members refreshes only scheduled audit recovery after ${reason}`, async () => {
    const now = Date.UTC(2026, 10, 23, 12), retryAt = now + 3600000, stalled = reason === 'pagination_stalled', reconcileAt = now + 7200000;
    const base = {
      status: 'complete', phase: 'complete', run_id: 'import-1', run_kind: stalled ? 'reconcile' : 'initial',
      initial_completed_at: now - 60000, progress_revision: 7, next_attempt_at: null,
    };
    let reads = 0;
    const { h, panel } = await membersHarness(async () => response(++reads === 3
      ? {
        ...base, coverage: 'complete', as_of: retryAt + 20000, reconciliation_needed: false,
        gap_auto_clear: false, automatic_reconcile_at: null,
        audit_recovery_status: 'complete', audit_recovery_next_attempt_at: null,
      }
      : {
        ...base, coverage: 'uncertain', as_of: reads === 1 ? now : retryAt,
        reconciliation_needed: true, reconciliation_reason: 'bot restarted', gap_at: now, gap_auto_clear: true,
        automatic_reconcile_at: stalled ? reconcileAt : null,
        audit_recovery_status: 'needs_attention', audit_recovery_reason: reason,
        audit_recovery_phase: 'ban', audit_recovery_next_attempt_at: retryAt,
        audit_recovery_pending: !stalled && reads === 2,
      }));
    assert.equal(reads, 1);
    assert.match(textOf(panel), /Member list may be out of date/);
    if (stalled) {
      assert.deepEqual([timerDelays(h).includes(reconcileAt - now), timerDelays(h).includes(3600000), timerDelays(h).includes(10000)], [true, false, false]);
      return;
    }
    assert.equal(timerDelays(h).includes(10000), false, 'wait for the saved audit retry');
    await runMemberPoll(h, 3600000);
    assert.equal(reads, 2);
    assert.match(textOf(panel), /Member list may be out of date/);
    await runMemberPoll(h, 20000);
    assert.deepEqual([reads, countDelays(h, d => d === 10000 || d === 20000)], [3, 0]);
    assert.doesNotMatch(textOf(panel), /Member list may be out of date|Audit recovery next attempt:/);
  });
}

for (const mode of ['unchanged', 'failed', 'status-auth-lost', 'navigation']) {
  test(`Members backoff handles ${mode} and stops cleanly`, async () => {
    let reads = 0;
    const { h } = await membersHarness(async () => {
      reads++;
      if (mode === 'failed') throw new Error('offline');
      if (mode === 'status-auth-lost' && reads === 3) return errResponse(400, { code: 'auth_lost', error: 'expired' });
      return response({ status: 'running', progress_revision: 1 });
    }, { navigate: mode === 'navigation' });
    await runMemberPoll(h);
    assert.equal(reads, 2);
    if (mode === 'navigation') {
      h.app.navigate('cases');
      assert.equal(countDelays(h, 20000), 0);
      visibility(h, 'visible');
      assert.equal(reads, 2);
      return;
    }
    await runMemberPoll(h, 20000);
    assert.equal(reads, 3);
    if (mode === 'status-auth-lost') {
      visibility(h, 'visible');
    } else {
      assert.ok(countDelays(h, 40000) > 0);
      h.app.handleAuthLoss({ code: 'auth_lost', message: 'authorization expired' });
      cycleVisibility(h, 40000);
    }
    assert.deepEqual([reads, countDelays(h, d => d >= 10000)], [3, 0]);
  });
}

test('Members caps backoff and resets it only when progress changes', async () => {
  let revision = 1;
  const { h } = await membersHarness(async () => response({ status: 'running', progress_revision: revision }));
  for (const delay of [10000, 20000, 40000, 80000, 160000, 300000]) await runMemberPoll(h, delay);
  revision++;
  await runMemberPoll(h, 300000);
  assert.ok(countDelays(h, 10000) > 0);
});

for (const kind of ['initial rate limit', 'hidden rate limit', 'hidden worker deadline']) {
  test(`Members preserves a ${kind} across hidden-to-visible transitions`, async () => {
    let reads = 0, finish;
    const { h } = await membersHarness(async () => {
      reads++;
      if (kind === 'initial rate limit') return errResponse(429, {}, '120');
      return reads === 1 ? response({ status: 'paused' }) : new Promise(resolve => { finish = resolve; });
    });
    if (kind === 'initial rate limit') {
      cycleVisibility(h, 20000);
      assert.equal(reads, 1);
      await runMemberPoll(h, 100000);
      assert.equal(reads, 2);
      return;
    }
    cycleVisibility(h);
    visibility(h, 'hidden');
    finish(kind === 'hidden rate limit' ? errResponse(429, {}, '120') : response({ status: 'waiting', as_of: 1000, next_attempt_at: 121000 }));
    await settle();
    h.advanceTime(20000);
    visibility(h, 'visible');
    assert.deepEqual([reads, countDelays(h, 100000) > 0], [2, true]);
  });
}

for (const status of ['paused', 'complete', 'needs_attention']) {
  test(`Members discovers an externally resumed ${status} import on visibility return`, async () => {
    let reads = 0, finish;
    const { h, panel } = await membersHarness(async () => ++reads === 1 ? response({ status }) : new Promise(resolve => { finish = resolve; }));
    visibility(h, 'hidden');
    visibility(h, 'visible');
    visibility(h, 'visible');
    assert.equal(reads, 2, 'visibility performs one fresh read without duplicating an in-flight read');
    finish(response({ status: 'running', progress_revision: 2 }));
    await settle();
    assert.match(textOf(panel), /Running/);
    assert.ok(countDelays(h, 10000) > 0);
  });
}

for (const failure of [503, 429]) {
  test(`Members visibility refresh recovers from ${failure} without bypassing cooldown`, async () => {
    let reads = 0;
    const { h, panel } = await membersHarness(async () => ++reads === 1
      ? response({ status: 'paused' })
      : reads === 2 ? errResponse(failure, {}, failure === 429 ? '120' : null) : response({ status: 'running' }));
    cycleVisibility(h);
    await settle();
    assert.equal(reads, 2);
    cycleVisibility(h, 5000);
    assert.equal(reads, 2);
    await runMemberPoll(h, failure === 429 ? 115000 : 5000);
    assert.equal(reads, 3);
    assert.match(textOf(panel), /Running/);
  });
}

for (const exit of ['navigation', 'auth loss', 'logout']) {
  test(`Members visibility read ignores a late response after ${exit}`, async () => {
    let reads = 0, finish;
    const { h } = await membersHarness(
      async () => ++reads === 1 ? response({ status: 'paused' }) : new Promise(resolve => { finish = resolve; }),
      { navigate: true, extra: async url => url.endsWith('/logout') ? new Promise(() => {}) : response({ members: [], cases: [] }) },
    );
    cycleVisibility(h);
    assert.equal(reads, 2);
    if (exit === 'navigation') h.app.navigate('cases');
    else if (exit === 'logout') h.app.logout();
    else h.app.handleAuthLoss({ code: 'auth_lost', message: 'expired' });
    await settle();
    finish(response({ status: 'running', progress_revision: 2 }));
    await settle();
    cycleVisibility(h);
    assert.deepEqual([reads, countDelays(h, d => d >= 10000)], [2, 0]);
    assert.doesNotMatch(h.nodes.get('#content')?.textContent || '', /running/i);
  });
}

test('Members refreshes on visibility after a rejected control leaves an idle status', async () => {
  let reads = 0;
  const action = { id: 'resume', guild_id: '987654321098765432', actor_id: '123456789012345678', enrollment_id: 'membership', state: 'pending' };
  const { h, panel } = await membersHarness(
    async () => response({ status: ++reads <= 2 ? 'paused' : 'running', run_id: 'import', progress_revision: 1 }),
    { extra: async url => response(url.endsWith('/member-sync/actions') ? action : url.endsWith('/actions') ? [{ ...action, state: 'failed' }] : { members: [] }) },
  );
  await clickButton(panel, 'Resume');
  assert.deepEqual([reads, countDelays(h, d => d >= 10000)], [2, 0]);
  assert.match(textOf(panel), /action failed/);
  cycleVisibility(h);
  await settle();
  assert.equal(reads, 3, 'an inactive status must not retain an obsolete poll deadline');
  assert.match(textOf(panel), /Running/);
});

// --- Section 8: Log-channel reconciliation watcher ---

const logJob = (event = 'member_join', guild_id = '987654321098765432') => ({
  id: `${guild_id}-${event}`, guild_id, enrollment_id: 'membership', state: 'pending',
  action: { kind: 'set_log_channel', event, channel_id: '222' },
});
const twoLogJobs = () => [logJob(), logJob('member_leave')];

function logView(h, guildId = h.app.state.guildId) {
  h.app.state.guildId = guildId;
  h.app.state.tab = 'logchannels';
  h.app.state.config = {
    enrollment_id: 'membership', settings: {}, settings_override: {}, global_settings: {},
    log_channels: ['member_join', 'member_leave'].map(event => ({ event, effective: '111', guild_override: '111' })),
  };
  h.app.renderTab();
}

function logHarness(fetchImpl, guildId) {
  const h = harness(fetchImpl);
  logView(h, guildId);
  return h;
}

function logActionsHarness({ actions, mapping, other } = {}) {
  const counts = { receipt: 0, mapping: 0, total: 0 };
  const h = logHarness(async (url, opts) => {
    if (url.endsWith('/logout')) return new Promise(() => {});
    if (url.endsWith('/actions')) { counts.receipt++; counts.total++; return actions(url, opts, counts); }
    if (url.includes('/logchannels/')) { counts.mapping++; counts.total++; return mapping(url, opts, counts); }
    return other ? other(url, opts, counts) : response({ cases: [] });
  });
  return { h, counts };
}

function queueLog(h, ...jobs) {
  for (const job of jobs) {
    assert.equal(h.app.applyQueuedLogChannel(job), true);
    h.app.scheduleLogChannelReconcile(job);
  }
}

async function runLogPoll(h, delay) {
  const pending = [...h.timers].find(([, timer]) => timer.delay === delay);
  assert.ok(pending, `expected log poll after ${delay}ms; timers=${JSON.stringify(timerDelays(h))}; guild=${h.app.state.guildId}; tab=${h.app.state.tab}`);
  h.timers.delete(pending[0]);
  h.advanceTime(delay);
  await pending[1].fn();
  await settle();
}

function twoJobMappingHarness([s0, s1], mapping, reverseQueue = false) {
  const [first, second] = twoLogJobs();
  const { h, counts } = logActionsHarness({
    actions: async () => response([{ ...first, state: s0 }, { ...second, state: s1 }]),
    mapping: (url, opts, c) => mapping(url, opts, c, h),
  });
  queueLog(h, ...(reverseQueue ? [second, first] : [first, second]));
  return { h, counts, first, second };
}

test('log-channel events share one guild check and continue after the first event settles', async () => {
  const [first, second] = twoLogJobs();
  const { h, counts } = logActionsHarness({
    actions: async (_u, _o, c) => response([{ ...first, state: 'succeeded' }, { ...second, state: c.receipt === 1 ? 'pending' : 'succeeded' }]),
  });
  queueLog(h, first, second);
  assert.equal(countDelays(h, 1000), 1);
  await runLogPoll(h, 1000);
  assert.deepEqual([counts.receipt, h.app.state.config.log_channels[0].pending_action], [1, null]);
  await runLogPoll(h, 1500);
  assert.deepEqual([counts.receipt, h.app.state.config.log_channels[1].pending_action], [2, null]);
});

for (const succeededFirst of [false, true]) test(`log-channel mapping failures do not strand successful receipts (succeeded first: ${succeededFirst})`, async () => {
  const { h, counts } = twoJobMappingHarness(['failed', 'succeeded'], async url => {
    assert.ok(url.endsWith('/logchannels/member_join'));
    return errResponse(503);
  }, succeededFirst);
  for (const delay of h.app.actionReconcileDelays) {
    await runLogPoll(h, delay);
    const [r0, r1] = h.app.state.config.log_channels;
    assert.deepEqual([r1.pending_action, r1.effective, r0.pending_action.state, r0.effective], [null, '222', 'failed', '222']);
  }
  assert.deepEqual([counts.receipt, counts.mapping, h.timers.size], [1, 10, 1]);
});

test('log-channel mapping 401 clears auth and stops the shared loop', async () => {
  const { h, counts, first, second } = twoJobMappingHarness(['failed', 'succeeded'], async url => {
    assert.ok(url.endsWith('/logchannels/member_join'));
    return errResponse(401);
  });
  const secondRow = h.app.state.config.log_channels[1];
  await runLogPoll(h, 1000);
  assert.deepEqual([h.app.state.me, h.app.state.guildId, secondRow.pending_action.state], [null, null, 'pending']);
  cycleVisibility(h);
  logView(h);
  await h.app.reconcileQueuedLogChannel(first);
  await h.app.reconcileQueuedLogChannel(second);
  assert.deepEqual([counts.total, h.timers.size], [2, 0]);
});

test('log-channel mapping Retry-After defers the shared timer while another receipt settles', async () => {
  const { h, counts, first } = twoJobMappingHarness(['uncertain', 'succeeded'], async url => {
    assert.ok(url.endsWith('/logchannels/member_join'));
    return errResponse(429, {}, '120');
  });
  await runLogPoll(h, 1000);
  assert.deepEqual([h.app.state.config.log_channels[1].pending_action, h.app.state.config.log_channels[0].pending_action.state], [null, 'uncertain']);
  await h.app.reconcileQueuedLogChannel(first);
  assert.equal(counts.total, 2, 'manual reconciliation cannot bypass shared Retry-After');
  cycleVisibility(h, 500);
  await runLogPoll(h, 119500);
  assert.equal(counts.total, 3);
});

for (const headers of [['120', '30'], ['30', '120']]) test(`log-channel mapping failures aggregate the latest deadline (${headers})`, async () => {
  const { h, counts } = twoJobMappingHarness(['failed', 'uncertain'], async (_u, _o, c, appH) => {
    if (c.mapping === 2) appH.advanceTime(10000);
    return errResponse(429, {}, headers[c.mapping - 1]);
  });
  await runLogPoll(h, 1000);
  assert.deepEqual([counts.mapping, h.timers.size, timerDelays(h)[0]], [2, 1, Math.max(Number(headers[0]) * 1000 - 10000, Number(headers[1]) * 1000)]);
});

for (const change of ['removed', 'replaced']) test(`log-channel loop fences a later entry ${change} during a mapping read`, async () => {
  let finish;
  const { h, counts, second } = twoJobMappingHarness(['failed', 'failed'], async url => {
    assert.ok(url.endsWith('/logchannels/member_join'));
    return new Promise(resolve => { finish = resolve; });
  });
  const read = runLogPoll(h, 1000);
  await settle();
  const shared = h.app.reconcileQueuedLogChannel(second);
  if (change === 'removed') h.app.applyQueuedLogChannel({ ...second, state: 'succeeded' });
  else queueLog(h, { ...second, id: 'replacement', action: { ...second.action, channel_id: '333' } });
  const snapshot = JSON.stringify(h.app.state.config.log_channels[1]);
  finish(errResponse(503));
  await Promise.all([read, shared]);
  assert.deepEqual(
    [JSON.stringify(h.app.state.config.log_channels[1]), counts.total, h.app.state.config.log_channels[0].pending_action.state, countDelays(h, change === 'removed' ? 1500 : 1000)],
    [snapshot, 2, 'failed', 1],
  );
});

for (const header of ['120', '1800', null, 'invalid', '-1']) test(`log-channel checks respect Retry-After ${header}`, async () => {
  const { h, counts } = logActionsHarness({ actions: async () => errResponse(429, { error: 'rate limited' }, header) });
  queueLog(h, ...twoLogJobs());
  await runLogPoll(h, 1000);
  const delay = Number(header) > 0 ? Number(header) * 1000 : 1500;
  assert.deepEqual([counts.receipt, countDelays(h, delay) > 0], [1, true]);
  visibility(h, 'hidden');
  assert.equal(countDelays(h, delay), 0);
  h.advanceTime(500);
  visibility(h, 'visible');
  assert.equal(counts.receipt, 1);
  await runLogPoll(h, delay - 500);
  assert.equal(counts.receipt, 2);
});

test('log-channel checks remain paused when queued hidden and resume once visible', async () => {
  const job = logJob();
  const { h, counts } = logActionsHarness({ actions: async () => response([job]) });
  visibility(h, 'hidden');
  queueLog(h, job);
  assert.equal(h.timers.size, 0);
  h.advanceTime(10000);
  visibility(h, 'visible');
  visibility(h, 'visible');
  assert.equal(h.timers.size, 1);
  await runLogPoll(h, 0);
  assert.equal(counts.receipt, 1);
});

test('log-channel checks are single flight when another event is queued during a read', async () => {
  let resolve;
  const pending = new Promise(done => { resolve = done; });
  const { h, counts } = logActionsHarness({ actions: async () => pending });
  const [first, second] = twoLogJobs();
  queueLog(h, first);
  const read = h.app.reconcileQueuedLogChannel(first);
  queueLog(h, second);
  const shared = h.app.reconcileQueuedLogChannel(second);
  assert.equal(counts.receipt, 1);
  resolve(response([first, second]));
  await Promise.all([read, shared]);
  assert.equal(countDelays(h, 1000), 1);
});

test('log-channel timers stop on navigation and keep guild schedules separate', async () => {
  const calls = [];
  const first = logJob(), second = logJob('member_join', '987654321098765433');
  const h = logHarness(async url => { calls.push(url); return response([url.includes(first.guild_id) ? first : second]); });
  queueLog(h, first);
  const firstConfig = h.app.state.config;
  h.app.navigate('cases');
  assert.equal(countDelays(h, 1000), 0);
  logView(h, second.guild_id);
  queueLog(h, second);
  await runLogPoll(h, 1000);
  assert.deepEqual(calls.filter(u => u.endsWith('/actions')), [`/api/guilds/${second.guild_id}/actions`]);
  logView(h, first.guild_id);
  h.app.state.config = firstConfig;
  h.app.renderTab();
  await settle();
  await runLogPoll(h, 0);
  assert.equal(calls.filter(u => u.endsWith('/actions')).at(-1), `/api/guilds/${first.guild_id}/actions`);
});

test('log-channel auth_lost cancels shared backoff and visibility cannot restart it', async () => {
  const { h, counts } = logActionsHarness({ actions: async () => { throw new Error('offline'); } });
  queueLog(h, ...twoLogJobs());
  await runLogPoll(h, 1000);
  h.app.handleAuthLoss({ code: 'auth_lost', message: 'expired' });
  cycleVisibility(h, 1500);
  assert.deepEqual([counts.receipt, countDelays(h, 1500)], [1, 0]);
});

test('logout rejects an admission response that arrives before logout completes', async () => {
  const h = logHarness(async () => new Promise(() => {}));
  h.app.logout();
  assert.deepEqual([h.app.applyQueuedLogChannel(logJob()), h.app.state.config.log_channels[0].effective], [false, '111']);
});

for (const [label, status, secondState, waitMs] of [
  ['503 pending', 503, 'pending', 1500],
  ['429 pending', 429, 'pending', 120000],
  ['429 terminal', 429, 'failed', 120000],
]) test(`new log admission preserves ${label} cooldown and retries`, async () => {
  const first = logJob(), second = { ...logJob('member_leave'), state: secondState };
  const { h, counts } = logActionsHarness({
    actions: async (_u, _o, c) => c.receipt === 1
      ? errResponse(status, {}, status === 429 ? '120' : null)
      : response([first, { ...second, state: 'succeeded' }]),
  });
  queueLog(h, first);
  await runLogPoll(h, 1000);
  queueLog(h, second);
  await h.app.reconcileQueuedLogChannel(second);
  assert.deepEqual([counts.receipt, countDelays(h, waitMs)], [1, 1]);
  if (secondState === 'pending') {
    await runLogPoll(h, waitMs);
    assert.deepEqual([h.app.state.config.log_channels[1].pending_action, counts.receipt], [null, 2]);
  }
});

test('restarting an exhausted log watcher still respects its last Retry-After', async () => {
  const { h, counts } = logActionsHarness({ actions: async () => errResponse(429, {}, '1800') });
  queueLog(h, logJob());
  await runLogPoll(h, 1000);
  for (let attempt = 1; attempt < 10; attempt++) await runLogPoll(h, 1800000);
  const terminal = { ...logJob('member_leave'), state: 'failed' };
  queueLog(h, terminal);
  await h.app.reconcileQueuedLogChannel(terminal);
  assert.equal(counts.receipt, 10);
  await runLogPoll(h, 1800000);
  assert.equal(counts.receipt, 11);
});

test('replayed admission does not extend the bounded log watcher', async () => {
  const job = logJob();
  const { h } = logActionsHarness({ actions: async () => response([job]) });
  queueLog(h, job);
  for (const delay of h.app.actionReconcileDelays) {
    queueLog(h, job);
    await runLogPoll(h, delay);
  }
  assert.equal(h.timers.size, 1, 'only toast expiry remains');
});

for (const timing of ['before', 'in-flight', 'after']) test(`new log admission gets a full window ${timing} exhaustion`, async () => {
  const [first, second] = twoLogJobs();
  let finish;
  const { h, counts } = logActionsHarness({
    actions: async (_u, _o, c) => timing === 'in-flight' && c.receipt === 10
      ? new Promise(resolve => { finish = resolve; })
      : response([first, second]),
  });
  queueLog(h, first);
  for (const delay of h.app.actionReconcileDelays.slice(0, 9)) await runLogPoll(h, delay);
  if (timing === 'before') queueLog(h, second);
  const final = runLogPoll(h, 150000);
  if (timing === 'in-flight') {
    queueLog(h, second);
    h.app.reconcileQueuedLogChannel(second);
    assert.equal(counts.receipt, 10);
  }
  if (finish) finish(response([first, second]));
  await final;
  if (timing === 'after') queueLog(h, second);
  await runLogPoll(h, timing === 'before' ? 1500 : 1000);
  assert.equal(counts.receipt, 11, 'new admission must keep the shared watcher alive');
  for (const delay of h.app.actionReconcileDelays.slice(timing === 'before' ? 2 : 1)) await runLogPoll(h, delay);
  assert.deepEqual([counts.receipt, h.timers.size], [timing === 'before' ? 19 : 20, 1]);
});

for (const stage of ['receipt', 'mapping']) for (const exit of ['navigation', 'navigation return', 'auth loss', 'logout']) {
  test(`late log ${stage} response after ${exit} cannot update the row`, async () => {
    const job = logJob();
    let finish;
    const { h, counts } = logActionsHarness({
      actions: async () => stage === 'mapping' ? response([{ ...job, state: 'failed' }]) : new Promise(resolve => { finish = resolve; }),
      mapping: async () => new Promise(resolve => { finish = resolve; }),
    });
    queueLog(h, job);
    const pending = h.app.reconcileQueuedLogChannel(job);
    await settle();
    const row = h.app.state.config.log_channels[0], snapshot = JSON.stringify(row);
    if (exit.startsWith('navigation')) {
      h.app.navigate('cases');
      if (exit === 'navigation return') h.app.navigate('logchannels');
    } else if (exit === 'logout') h.app.logout();
    else h.app.handleAuthLoss({ code: 'auth_lost', message: 'expired' });
    await settle();
    finish(response(stage === 'receipt' ? [{ ...job, state: 'succeeded' }] : { effective: '999', guild_override: '999' }));
    await pending;
    await settle();
    assert.equal(JSON.stringify(row), snapshot);
    cycleVisibility(h);
    assert.deepEqual([counts.total, countDelays(h, 1500)], [stage === 'receipt' ? 1 : 2, exit === 'navigation return' ? 1 : 0]);
  });
}

test('a late authoritative mapping rate limit preserves its deadline after navigation', async () => {
  let finish;
  const job = { ...logJob(), state: 'failed' };
  const { h } = logActionsHarness({ mapping: async () => new Promise(resolve => { finish = resolve; }) });
  queueLog(h, job);
  const read = h.app.reconcileQueuedLogChannel(job);
  h.app.navigate('cases');
  finish(errResponse(429, {}, '120'));
  await read;
  h.app.navigate('logchannels');
  assert.deepEqual([countDelays(h, 120000) > 0, h.app.state.config.log_channels[0].effective], [true, '222']);
});

// --- Section 9: Badwords, List pages, Known spam and Template preview ---

const LIST_RULES = () => [
  { rule_id: 'badword', name: 'Badwords', guild_override: true, global: true, effective: { enabled: true, dry_run: false, params: {}, actions: [{ at: 1, action: 'warn' }] } },
  { rule_id: 'known_spam', name: 'Known spam', global: true, effective: { enabled: true, dry_run: true, skip_moderators: true, params: {}, actions: [{ at: 1, action: 'ban', purge_last_hour: true }] } },
  {
    rule_id: 'attachment_flood', name: 'Exact image spam', global: true,
    effective: {
      enabled: true, dry_run: false, params: { mode: 'exact_image', min_channels: 3, min_attachments: 2, window_secs: 90 },
      actions: [{ at: 1, action: 'delete', reason: 'spam match' }, { at: 1, action: 'ban', reason: 'spam match', delete_days: 0, purge_last_hour: true }],
    },
  },
];

// A list page's rule card: pressed mode, source badges, lines (state, then trigger), step and exemption rows.
const ruleCard = h => {
  const card = h.nodes.get('#content .list-status');
  const texts = sel => [...card.querySelectorAll(sel)].map(textOf);
  return {
    mode: texts('.sf-tri [aria-pressed="true"]').join(), badges: texts('.tag-group .badge'),
    lines: texts('p').filter(line => line !== 'No exemptions configured.'), steps: texts('.sf-wb-step > :first-child'),
  };
};

test('Badwords handles literal and regex adds, automatic disguise chips, tester results, and strike steps', async () => {
  const calls = [];
  const word = { id: 7, guild_id: '987654321098765432', pattern: 'compiled', word: 'pump and dump', note: 'retained note', valid: true };
  const rule = {
    rule_id: 'badword', name: 'Badwords',
    effective: {
      enabled: true, dry_run: false, params: {},
      actions: [{ at: 3, action: 'kick' }, { at: 3, action: 'timeout', duration_minutes: 10 }, { at: 1, action: 'warn' }, { at: 5, action: 'ban', purge_last_hour: true }],
    },
  };
  const h = harness(async (url, options) => {
    const body = options.body && JSON.parse(options.body);
    calls.push({ url, body, headers: options.headers });
    if (url.endsWith('/testbadwords')) {
      return response({ matched: true, matches: [{ label: 'pump and dump', source: 'saved' }, { label: 'Regex · c.m', source: 'draft' }] });
    }
    if (url.endsWith('/config')) return response({ enrollment_id: 'membership', badwords: [word], rules: [rule] });
    if (body.pattern) return response({ ok: true, config_patch: { kind: 'badword', operation: 'add', value: { ...word, id: 8, pattern: body.pattern, word: null } } });
    return response({ ok: true, config_patch: { kind: 'badword', operation: 'add_many', ids: [word.id] } });
  });
  const content = () => h.nodes.get('#content');
  const q = sel => content().querySelector(sel);
  const when = 'When a message matches your Badwords list.';
  await openTab(h, 'badwords', { enrollment_id: 'membership', badwords: [], rules: [rule] });

  assert.equal(q('#badword-auto-handled').textContent, 'Words and phrases handle automatically:');
  const autoItems = [...content().querySelectorAll('.sf-card [aria-labelledby="badword-auto-handled"] li')];
  assert.deepEqual(autoItems.map(c => c.textContent), ['Upper and lower case', 'Accents', 'Hidden characters', 'Spacing', 'Leetspeak', 'Whole words']);
  for (const chip of autoItems) assert.ok(chip.title, `${chip.textContent} explains itself on hover`);
  const steps = ['Strike 1 — warn', 'Strike 3 — timeout (10m)', 'Strike 5 — ban (purge 1h)'];
  assert.deepEqual([ruleCard(h).lines, ruleCard(h).steps], [[when], steps]);
  assert.match(content().textContent, /No words yet\. Add some above, for example: scam, free nitro/);
  assert.match(content().textContent, /0\/32 entries/);
  assert.equal(q('.tester-result'), null, 'no empty results box before a test');

  await typeValue(q('textarea[aria-label="Words or phrases"]'), 'scam, pump and dump\n\nc++,');
  assert.match(content().textContent, /3\/32 entries/);
  await clickButton(content(), 'Add');
  assert.deepEqual(
    [calls[0].body.words, calls[0].body.pattern, calls[1].url.endsWith('/config'), calls[1].headers['x-jmodguard-save'], h.app.state.config.badwords.length],
    ['scam, pump and dump\n\nc++,', undefined, true, undefined, 1],
  );
  assert.match(content().textContent, /retained note/);
  assert.match(content().textContent, /pump and dump/);

  await typeValue(q('textarea[aria-label="Words or phrases"]'), 'draft');
  await typeValue(q('input[placeholder^="sample text"]'), '5c4m');
  await clickButton(content(), 'Test');
  assert.deepEqual(
    [
      calls.at(-1).body.words, calls.at(-1).body.sample,
      calls.at(-1).headers['x-jmodguard-enrollment'], calls.at(-1).headers['x-jmodguard-save'],
      h.document.querySelector('#test-pattern'),
    ],
    ['draft', '5c4m', 'membership', undefined, null],
  );
  const result = q('.tester-result');
  assert.equal(result.querySelector('.tester-result-title').textContent, '“5c4m” matched:');
  assert.deepEqual([...result.querySelectorAll('li')].map(li => [...li.children].map(n => n.textContent)), [['pump and dump', 'Saved list'], ['Regex · c.m', 'Draft above']]);

  assert.equal(q('.list-add .entry-help').textContent, 'Matches whole words and catches common disguises.');
  await chooseOption(q('.list-add select'), 'Advanced regex');
  assert.equal(q('.list-add .entry-help').textContent, 'Checked as written and as a lowercase copy with disguises removed. Add \\b for whole words.');
  assert.match(content().textContent, /One pattern, up to 512 bytes\./);
  assert.doesNotMatch(content().textContent, /Disguises are not handled/);
  await typeValue(q('textarea[aria-label="Advanced regex pattern"]'), '^ADVANCED$');
  await clickButton(content(), 'Add');
  assert.equal(calls.at(-1).body.pattern, '^ADVANCED$');

  const activeRule = h.app.state.config.rules[0];
  activeRule.effective.dry_run = true;
  h.app.renderTab();
  await settle();
  assert.deepEqual([ruleCard(h).lines, ruleCard(h).steps], [['Dry-run: only logs.', when], steps]);
  activeRule.effective.enabled = false;
  activeRule.effective.actions = [];
  h.app.renderTab();
  await settle();
  assert.deepEqual(ruleCard(h).lines, ['Off: the rule is ignored.', when, 'No escalation actions configured.']);

  // Strike resolution rules (RuleDef::action_for_strike, timeout >= 1 min, strike 0 -> 1, last step wins ties).
  for (const [actions, expected] of [
    [[{ at: 1, action: 'timeout', duration_minutes: 0 }], 'Timeout 1 min'],
    [[{ at: 1, action: 'timeout' }], 'Timeout 1 min'],
    [[{ at: 1, action: 'ban' }, { at: 1, action: 'warn' }], 'Warn'],
    [[{ at: 1, action: 'warn' }, { at: 1, action: 'ban' }], 'Ban (keep messages)'],
    [[{ at: 0, action: 'warn' }, { at: 2, action: 'kick' }], 'Strike 1: Warn · Strike 2: Kick'],
    [[{ at: 0, action: 'warn' }, { at: 1, action: 'kick' }], 'Kick'],
    [[], 'no action'],
  ]) {
    assert.equal(ruleOutcome({ actions }), expected);
  }
});

test('Badwords rule editor exposes typed fields without empty JSON and saves enable, actions, and exemptions', async () => {
  let submitted;
  const h = harness(async (_url, options) => {
    submitted = JSON.parse(options.body);
    return response({ config_patch: { kind: 'rule', id: 'badword', scope: 'guild', value: submitted.data } });
  });
  const rule = { rule_id: 'badword', name: 'Badwords', effective: { enabled: false, dry_run: true, params: {}, actions: [{ at: 1, action: 'warn' }] } };
  await openTab(h, 'badwords', { enrollment_id: 'membership', badwords: [], rules: [rule] });
  await clickButton(h.document, 'Edit actions & exemptions');
  const modal = h.document.querySelector('.mantine-Modal-content');
  for (const text of ['Enabled', 'Dry-run', 'Actions', 'Skip roles', 'Skip moderators']) assert.ok(modal.textContent.includes(text), text);
  assert.doesNotMatch(modal.textContent, /Parameters \(JSON\)/);
  await setChecked(modal.querySelector('input[type="checkbox"]'), true);
  await chooseOption(modal.querySelector('.escalation-step select'), 'Timeout');
  await typeEnter(findNode(modal, n => n.localName === 'label' && textOf(n).startsWith('Skip roles')).control, '9007199254740993');
  await clickSave(modal);
  assert.deepEqual(
    {
      enabled: submitted.data.enabled, dry_run: submitted.data.dry_run, action: submitted.data.actions[0].action,
      roles: submitted.data.whitelist_roles, params: submitted.data.params,
      tab: h.app.state.tab, modal: h.document.querySelector('.mantine-Modal-content'),
    },
    { enabled: true, dry_run: true, action: 'timeout', roles: ['9007199254740993'], params: {}, tab: 'badwords', modal: null },
  );
  const other = await h.app.editRule({ ...rule, rule_id: 'mention_spam' });
  assert.doesNotMatch(other.textContent, /Parameters \(JSON\)/);
  assert.match(other.textContent, /Window \(seconds\)/);
  assert.match(other.textContent, /Maximum mentions in window/);
});

test('list pages show status, add form, list, then tester or preview, with search and filters once the list has items', async () => {
  const guild = '987654321098765432';
  const config = {
    enrollment_id: 'membership', rules: LIST_RULES(),
    badwords: [
      { id: 1, guild_id: guild, word: 'free nitro', pattern: 'x', note: 'nitro wave', valid: true },
      { id: 2, guild_id: '0', word: 'scam', pattern: 'x', note: '', valid: true },
      { id: 3, guild_id: guild, word: null, pattern: '(a+)+$', note: '', valid: false, error: 'failed compile limits' },
    ],
    known_spam: [{ id: '1', guild_id: guild, kind: 'url', value: 'tinyurl.com/*', note: null }],
    known_bad_images: [knownBadRow('ab'.repeat(32), { added_at: '2026-01-01', note: 'qr' })],
  };
  for (const [tab, order, rule] of [
    ['badwords', ['list-status', 'list-add', 'list-table', 'list-extra'], {
      mode: 'Live', badges: ['server override'], lines: ['When a message matches your Badwords list.'], steps: ['Strike 1 — warn'],
    }],
    // The bot always runs its own fixed Known spam step, so the card names that one, not the stored row's.
    ['known-spam', ['list-status', 'list-add', 'list-table', 'list-extra'], {
      mode: 'Dry', badges: ['inherited from global'], lines: ['Dry-run: only logs.', 'When a message matches Known spam.'],
      steps: ['Strike 1 — ban (purge 1h): Known spam message', 'Skip moderators'],
    }],
    ['known-bad-images', ['list-status', 'list-add', 'list-table'], {
      mode: 'Live', badges: ['inherited from global'],
      lines: ['When someone posts a listed image, or posts the same 2 or more images in 3 or more channels within 90 seconds.'],
      steps: ['Strike 1 — delete: spam match', 'Strike 1 — ban (purge 1h): spam match'],
    }],
  ]) {
    const requests = [];
    const h = harness(async url => { requests.push(url); return response({}); });
    await openTab(h, tab, structuredClone(config));
    const page = h.nodes.get('#content .list-page');
    assert.deepEqual([...page.querySelectorAll('.list-card')].map(c => order.find(n => c.classList.contains(n)) ?? c.getAttribute('aria-label')), [...order, 'Good to know'], tab);
    assert.deepEqual(ruleCard(h), rule, tab);
    assert.deepEqual([...page.querySelectorAll('.badge, li, details')].filter(n => !n.closest('.sf-card')), [], `${tab}: nothing loose on the page`);
    const editBtn = [...page.querySelectorAll('.list-status button')].at(-1);
    assert.deepEqual([editBtn.textContent, editBtn.getAttribute('data-size')], ['Edit actions & exemptions', 'md'], tab);
    assert.ok(page.querySelector('.list-add .list-form-submit button[data-variant="filled"]'), tab);
    assert.ok(page.querySelector('.list-table input[data-search]'), tab);
    const tester = page.querySelector('details.list-extra');
    if (tester) assert.equal(tester.open, false, tab);
    if (tab !== 'badwords') continue;

    const table = () => h.nodes.get('#content .list-table');
    const entries = () => [...table().querySelectorAll('tbody tr')].map(r => r.cells[0].textContent);
    assert.deepEqual([...table().querySelectorAll('th')].map(th => th.textContent), ['Entry', 'Type', 'Scope', 'Note', 'Actions']);
    assert.deepEqual([[...table().querySelectorAll('tbody tr')][2].cells[0].textContent, [...table().querySelectorAll('tbody tr')][1].cells[2].textContent],
      ['(a+)+$not enforced', 'Global']);
    for (const [sel, val, expected] of [
      ['input[data-search]', 'NITRO', ['free nitro']],
      ['input[data-search]', '', null],
      ['select[aria-label="Filter by type"]', 'Advanced regex', ['(a+)+$not enforced']],
      ['select[aria-label="Filter by scope"]', 'Global', ['Nothing matches the search.']],
      ['select[aria-label="Filter by type"]', 'All types', ['scam']],
    ]) {
      const el = table().querySelector(sel);
      await (el.localName === 'select' ? chooseOption : typeValue)(el, val);
      if (expected) assert.deepEqual(entries(), expected, `${sel}=${val}`);
    }
    assert.deepEqual([requests, h.app.isDirty()], [[], false]);
    tester.open = true;
    await fire(tester, 'toggle');
    h.app.renderTab();
    await settle();
    assert.equal(h.nodes.get('#content details.list-extra').open, true);
    await openTab(h, 'badwords', { ...structuredClone(config), badwords: [] });
    assert.equal(table().querySelector('input[data-search], select'), null);
    assert.match(table().textContent, /No words yet/);
    h.app.state.me.preview = { profile: 'administrator', guild_id: h.app.state.guildId };
    await openTab(h, 'badwords');
    assert.deepEqual([ruleCard(h).steps, h.nodes.get('#content .list-status button')], [rule.steps, null], 'read-only access shows the rule without controls');
  }
});

test('list page mode control saves the rule with only that change and shows the saved state after a failure', async () => {
  const puts = [];
  let fail = false;
  const h = harness(async (url, options) => {
    if (options.method !== 'PUT') return response({});
    const body = JSON.parse(options.body);
    puts.push({ url, body });
    if (fail) return errResponse(500, { error: 'database unavailable' });
    return response({ config_patch: { kind: 'rule', id: url.split('/').pop(), scope: 'guild', value: body.data } });
  });
  h.app.state.config = { enrollment_id: 'membership', rules: LIST_RULES(), badwords: [], known_spam: [], known_bad_images: [] };
  const setMode = label => clickButton(h.nodes.get('#content .list-status'), label);

  await openTab(h, 'badwords');
  await typeValue(h.nodes.get('#content .list-add textarea'), 'unsaved word');
  await setMode('Off');
  assert.ok(puts[0].url.endsWith('/rules/badword'));
  assert.deepEqual(puts[0].body, { scope: 'guild', clear_guild_override: false, data: {
    enabled: false, dry_run: false, params: {}, actions: [{ at: 1, action: 'warn' }],
    whitelist_roles: [], whitelist_channels: [], whitelist_users: [], include_channels: [],
  } });
  assert.deepEqual([ruleCard(h).mode, ruleCard(h).lines[0]], ['Off', 'Off: the rule is ignored.']);
  assert.equal(h.nodes.get('#content .list-add textarea').value, 'unsaved word', 'a mode change keeps the add form draft');

  await openTab(h, 'known-bad-images');
  await setMode('Dry');
  assert.ok(puts[1].url.endsWith('/rules/attachment_flood'));
  assert.deepEqual(
    [
      puts[1].body.data.dry_run, puts[1].body.data.params,
      puts[1].body.data.actions.map(a => [a.action, a.purge_last_hour]),
      h.app.spamConfigured('attachment_flood', puts[1].body.data),
    ],
    [true, { mode: 'exact_image_test', min_channels: 3, min_attachments: 2, window_secs: 90 }, [['log', true]], true],
  );
  assert.equal(ruleCard(h).lines[0], 'Dry-run: only logs. Live: Delete the messages and ban (delete last hour).');
  await setMode('Live');
  assert.deepEqual(
    [puts[2].body.data.params.mode, puts[2].body.data.actions.map(a => a.action), puts[2].body.data.actions[1].purge_last_hour],
    ['exact_image', ['delete', 'ban'], true],
  );

  fail = true;
  await setMode('Off');
  assert.deepEqual(
    [puts.length, ruleCard(h).mode, h.app.state.config.rules.find(r => r.rule_id === 'attachment_flood').effective.enabled, h.app.isDirty()],
    [4, 'Live', true, false],
  );

  h.app.state.config.rules.find(r => r.rule_id === 'attachment_flood').effective = { enabled: true, dry_run: false, params: {}, actions: [{ at: 1, action: 'warn' }] };
  h.app.renderTab();
  await settle();
  assert.deepEqual([ruleCard(h).mode, ruleCard(h).lines[0]], ['Off', 'Exact image spam is inactive. Open it to convert it.']);
  await setMode('Live');
  assert.deepEqual([puts.length, textOf(h.document.querySelector('.mantine-Modal-title'))], [4, 'Edit rule: Exact image spam'], 'an inactive rule opens to convert');
});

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

test('known spam page adds samples and URL wildcards, confirms removal, and locks inherited globals to owners', async () => {
  const prompts = [], removalPrompt = 'Remove this known spam entry?';
  let allowRemoval = false;
  const { h, requests } = knownSpamHarness({
    initialRows: [{ id: '99', guild_id: '0', kind: 'url', value: 'global.example/*', note: null }],
    confirm: m => { prompts.push(m); return allowRemoval; },
  });
  h.app.state.tab = 'known-spam';
  let panel = h.app.tabKnownSpam();
  await settle();
  assert.match(panel.textContent, /reworded copy may not match/i);
  assert.match(panel.textContent, /This server and global each hold up to 1024 entries, samples and URL patterns combined\./);
  assert.doesNotMatch(panel.textContent, /1024 patterns/);
  const globalRow = [...panel.querySelectorAll('tbody tr')].find(r => r.cells[0].textContent === 'global.example/*');
  assert.ok(globalRow, 'inherited global entry is listed');
  assert.match(globalRow.textContent, /Owner only/);
  assert.equal(globalRow.querySelectorAll('button').length, 0);

  await typeValue(panel.querySelector('textarea'), 'I used to work as Full Stack AI developer');
  await typeValue(panel.querySelector('input[data-note]'), 'Owner sample');
  await clickButton(panel, 'Add sample');
  const firstPost = JSON.parse(requests[0].options.body);
  assert.deepEqual([requests.length, requests[0].options.method, firstPost.kind, firstPost.note], [1, 'POST', 'sample', 'Owner sample']);

  panel = h.app.tabKnownSpam();
  await settle();
  assert.match(panel.textContent, /Full Stack AI developer/);
  await chooseOption(knownSpamType(panel), 'URL pattern');
  await typeValue(panel.querySelector('input[data-url]'), 'tinyurl.com/*');
  await clickButton(panel, 'Add URL pattern');
  assert.deepEqual([requests.length, JSON.parse(requests[1].options.body).kind], [2, 'url']);

  panel = h.app.tabKnownSpam();
  await settle();
  const findUrlRow = () => [...panel.querySelectorAll('tbody tr')].find(r => r.cells[0].textContent === 'tinyurl.com/*');
  const remove = iconAction(findUrlRow(), 'Remove');
  const removals = () => requests.filter(({ options }) => options.method === 'DELETE').map(({ url }) => url);
  await fire(remove, 'click');
  assert.deepEqual([removals(), prompts, Boolean(findUrlRow())], [[], [removalPrompt], true]);

  allowRemoval = true;
  await fire(remove, 'click');
  assert.deepEqual(
    [prompts, removals(), Array.from(h.app.state.config.known_spam, r => r.id), requests.length],
    [[removalPrompt, removalPrompt], [`/api/guilds/${h.app.state.guildId}/known-spam/3`], ['2', '99'], 3],
  );
});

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

test('known spam settings reuse exemptions and dry-run with a fixed action', async () => {
  const calls = [];
  const h = harness(async (_url, options) => {
    if (options.method === 'PUT') calls.push(JSON.parse(options.body));
    return response({ settings: {}, rules: [], commands: [], log_channels: [], badwords: [], known_spam: [] });
  });
  const rule = {
    name: 'Known spam', enabled: true, dry_run: false, params: {},
    actions: [{ at: 1, action: 'ban', delete_days: 0, purge_last_hour: true }],
    whitelist_users: [], whitelist_roles: [], whitelist_channels: [], include_channels: [], skip_moderators: false,
  };
  const modal = await h.app.editRule({ name: 'Known spam', rule_id: 'known_spam', effective: rule });
  assert.match(modal.textContent, /3600 seconds/);
  assert.equal(modal.querySelector('.escalation-step'), null, 'no strike ladder');
  for (const label of ['Dry-run (log only)', 'Skip moderators']) {
    await setChecked(findNode(findNode(modal, n => n.localName === 'label' && textOf(n).includes(label)), n => n.localName === 'input'), true);
  }
  await clickSave(modal);
  assert.deepEqual([calls[0].data.dry_run, calls[0].data.skip_moderators, calls[0].data.actions[0].purge_last_hour], [true, true, true]);
});

test('template preview shows embed color, title and fields, then live custom description', async () => {
  const h = harness();
  const shipped = 'Message deleted\n\n**Channel:** {channel}\n**Author:** {mention}\n**Time:** `{time}`\n**Last observed text:** {content}';
  h.app.state.config = {
    templates: [{ event: 'message_delete', effective: shipped, shipped, embed_style: { title: 'Message deleted', color: 0xff6666, action_colors: {}, removal_color: null } }],
  };
  h.app.navigate('templates');
  let embed = h.document.querySelector('.log-embed');
  assert.deepEqual(
    [
      embed.style.borderLeftColor,
      embed.querySelector('.log-embed-title').textContent,
      [...embed.querySelectorAll('.log-embed-field > strong')].map(el => el.textContent),
      embed.querySelector('code').textContent,
    ],
    ['rgb(255, 102, 102)', 'Message deleted', ['Channel', 'Author', 'Time', 'Last observed text'], 'Nov 09, 2026 • 22:35:54 UTC'],
  );
  assert.match(embed.textContent, /#general/);
  assert.match(embed.textContent, /@alice/);
  const input = h.document.querySelector('.template-card textarea');
  await typeValue(input, 'My custom wording: {user} {reason} <script>alert(1)</script>');
  embed = h.document.querySelector('.log-embed');
  assert.deepEqual(
    [embed.querySelectorAll('.log-embed-field').length, embed.querySelector('.log-embed-description').textContent, embed.querySelector('script'), embed.style.borderLeftColor],
    [0, 'My custom wording: Alice spam <script>alert(1)</script>', null, 'rgb(255, 102, 102)'],
  );
  await typeValue(input, '🦀'.repeat(3000));
  const description = h.document.querySelector('.log-embed-description').textContent;
  assert.deepEqual([description.length, description.endsWith('…')], [4095, true]);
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
