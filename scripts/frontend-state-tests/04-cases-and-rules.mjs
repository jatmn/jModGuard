import { previewMarkdown } from '../../frontend/markdown-preview.js';
import {
  React,
  findNode,
  fire,
  harness,
  renderToStaticMarkup,
  response,
  settle,
  test,
  textOf,
} from '../frontend-state-harness.mjs';
import assert from '../frontend-test-assert.mjs';
import {
  caseDialog,
  casesView,
  chooseOption,
  pickerLabelled,
  switcherGuilds,
  switcherHarness,
} from './shared.mjs';
import fs from 'node:fs';
import { performance } from 'node:perf_hooks';

test('removed case recovery survives opening a new dashboard view and retries the exact identity', async () => {
  const id = 'a'.repeat(32);
  const calls = [];
  const h = harness(async (url, options) => {
    calls.push({url, method: options.method});
    if (options.method === 'DELETE') return response({removed: false, cleanup_pending: false});
    const u = new URL(url, 'https://fixture.test');
    return response({cases: u.searchParams.get('removed') === 'true' ? [id] : [], can_delete: true});
  });
  const root = h.app.tabCases();
  await settle();
  fire(findNode(root, n => n.textContent === 'Removed records / retry cleanup'), 'click');
  await settle();
  assert.ok(textOf(root).includes(id));
  await fire(findNode(root, n => n.localName === 'button' && n.getAttribute('aria-label') === 'Retry cleanup'), 'click');
  assert.ok(calls.some(c => c.method === 'DELETE' && c.url.endsWith('/cases/' + id)));
});

test('note retry retains intent after a lost response and blocks overlapping submits', async () => {
  const id = 'a'.repeat(32), posts = [];
  let resolveFirst;
  const h = harness(async (url, options) => {
    if (options?.method === 'POST' && options.body) {
      posts.push(JSON.parse(options.body));
      if (posts.length === 1) return await new Promise((resolve, reject) => { resolveFirst = () => reject(new Error('response lost')); });
      throw new Error('response lost');
    }
    if (url.includes('/history')) return response({history: []});
    if (url.includes('/evidence')) return response({evidence: []});
    if (url.endsWith('/cases?limit=50')) return response({cases: [id]});
    if (url.includes('/cases?')) return response({cases: [id]});
    return response({case: {action: 'warning', evidence: {}}, can_delete: true});
  });
  const root = await casesView(h);
  await settle();
  fire(findNode(root, n => n.localName === 'button' && n.getAttribute('aria-label') === `Open case ${id}`), 'click');
  await settle();
  const note = findNode(caseDialog(h), n => n.localName === 'textarea');
  const submit = findNode(caseDialog(h), n => n.localName === 'button' && n.textContent === 'Add note');
  assert.ok(note, textOf(root));
  note.value = 'same note';
  const first = fire(submit, 'click');
  await fire(submit, 'click');
  assert.equal(posts.length,1);
  resolveFirst(); await first; await settle();
  await fire(submit, 'click');
  assert.deepEqual(posts[1],posts[0]);
  note.value = 'different note';
  await fire(submit, 'click');
  assert.notEqual(posts[2].entry_id,posts[0].entry_id);
});

// Exercise the mounted template preview, including draft edits, through its real renderer.
function markdownPreview(text) {
  const h = harness();
  h.app.state.config = {templates: [{event: 'automod', effective: text}]};
  h.app.navigate('templates');
  return {h, panel: h.document.querySelector('.template-preview .log-embed-description')};
}

test('Markdown preview keeps escaping, code and unsafe URLs inert', () => {
  const input = String.raw`\# literal
\> literal
\- literal
\*\*literal\*\* \_\_literal\_\_ \~\~literal\~\~ \|\|literal\|\| \[label](https://example.test)
` + '\n<script>alert(1)</script><img src=x onerror=alert(1)>&lt;b&gt;\n'
    + '[bad](javascript:alert(1)) [bad](JaVaScRiPt:alert(1)) [bad](data:text/html,x) [bad](//example.test) [bad](https:\n//example.test)\n'
    + '`[bad](https://example.test) **literal**`';
  const {panel} = markdownPreview(input);
  assert.equal(panel.querySelector('script,img,b,a,blockquote,ul,h1,u,s,details'), null);
  assert.match(panel.textContent, /# literal/);
  assert.match(panel.textContent, /\*\*literal\*\*/);
  assert.match(panel.textContent, /<script>alert\(1\)<\/script>/);
  assert.match(panel.textContent, /&lt;b&gt;/);
  assert.ok(panel.innerHTML.includes('&lt;script&gt;'));
  assert.equal(panel.querySelector('code')?.textContent, '[bad](https://example.test) **literal**');
});

// Use the production parser without the embed description's existing 4096-unit
// clipping. Instrument only string reads/searches, so CI load cannot hide a
// repeated suffix scan or make the regression depend on a wall-clock deadline.
function previewParser(maxWork = Infinity) {
  let work = 0;
  const RAW_TEXT = Symbol('rawText');
  const charge = amount => {
    work += amount;
    assert.ok(work <= maxWork, `preview scan work ${work} exceeds ${maxWork}`);
  };
  const unwrap = value => {
    if (value && typeof value === 'object') {
      if (value[RAW_TEXT] !== undefined) return value[RAW_TEXT];
      if (Array.isArray(value)) return value.map(unwrap);
    }
    return value;
  };
  const unwrapProps = props => {
    if (!props) return props;
    let changed = false;
    const out = {};
    for (const [k, v] of Object.entries(props)) {
      const next = unwrap(v);
      if (next !== v) changed = true;
      out[k] = next;
    }
    return changed ? out : props;
  };
  const trackedH = (type, props, ...children) => {
    const cleanProps = unwrapProps(props);
    const cleanChildren = children.map(unwrap);
    for (const child of cleanChildren) {
      assert.ok(child?.[RAW_TEXT] === undefined, 'tracked string must unwrap before React');
    }
    return React.createElement(type, cleanProps, ...cleanChildren);
  };
  const trackText = raw => {
    const text = unwrap(raw);
    if (typeof text !== 'string') return text;
    return new Proxy({}, {
      get(_target, key) {
        if (key === RAW_TEXT) return text;
        if (key === Symbol.toPrimitive || key === 'toString' || key === 'valueOf') return () => text;
        if (typeof key === 'string' && /^\d+$/.test(key)) charge(1);
        const value = text[key];
        if (typeof value !== 'function') return value;
        return (...args) => {
          const unwrappedArgs = args.map(unwrap);
          const result = value.apply(text, unwrappedArgs);
          if (key === 'startsWith' || key === 'endsWith') charge(String(unwrappedArgs[0] ?? '').length);
          else if (key === 'indexOf') {
            const needle = String(unwrappedArgs[0] ?? '');
            charge((result < 0 ? text.length : result + needle.length) - (Number(unwrappedArgs[1]) || 0));
          } else if (key === 'lastIndexOf') {
            const from = unwrappedArgs[1] === undefined ? text.length : Math.min(text.length, Math.max(0, Number(unwrappedArgs[1])));
            charge(result < 0 ? from : from - result + String(unwrappedArgs[0] ?? '').length);
          } else if (key === 'includes') {
            const needle = String(unwrappedArgs[0] ?? '');
            const from = Math.max(0, Number(unwrappedArgs[1]) || 0);
            const found = text.indexOf(needle, from);
            charge((found < 0 ? text.length : found + needle.length) - from);
          } else if (key === 'slice' || key === 'substring' || key === 'substr') {
            charge(result.length);
            return trackText(result);
          } else if (key === 'replace' || key === 'replaceAll') {
            charge(text.length);
            return trackText(result);
          } else if (key === 'split') {
            charge(text.length);
            return result.map(trackText);
          } else if (key === 'match' || key === 'matchAll' || key === 'search') {
            charge(text.length);
          } else if (key === 'charAt' || key === 'charCodeAt' || key === 'codePointAt') {
            charge(1);
          } else if (typeof result === 'string') {
            charge(Math.max(1, text.length));
          }
          return result;
        };
      },
    });
  };
  const render = input => previewMarkdown(trackText(input), trackedH);
  const plain = input => previewMarkdown(input, React.createElement);
  return {render, plain, work: () => work};
}

for (const [name, input, literal = true] of [
  ['unmatched brackets', '['.repeat(64000)],
  ['unmatched link destinations', '[a]('.repeat(16000)],
  ['labels without destinations', '[a]'.repeat(21333)],
  ['closers without labels', ']('.repeat(32000)],
  ['mixed brackets', '[[[]'.repeat(16000)],
  ['one late bracket', '['.repeat(63999) + ']'],
  ['one late link marker', '['.repeat(63998) + ']('],
  ['inner balanced destination after unmatched openers', '[a]('.repeat(15999) + '[b](x)'],
  ['unmatched backticks', 'a' + '`'.repeat(63999)],
  ['emphasis across unmatched backticks', '*' + '`'.repeat(63998) + 'a'],
  ['unmatched stars', '*'.repeat(64000)],
  ['unmatched underscores', '_'.repeat(64000)],
  ['unmatched tildes', '~'.repeat(64000)],
  ['unmatched pipes', '|'.repeat(64000)],
  // Each run is one tick longer than every later run, so it has no closer.
  ['shrinking backtick runs', Array.from({length: 357}, (_, i) => '`'.repeat(357 - i)).join('a'), /<code\b/],
  // Nested inline parse inside a matched link label must also charge its scans.
  ['nested emphasis inside link label', `[${'*a* '.repeat(2000)}](https://example.test)`, /<em\b/],
]) {
  test(`Markdown preview bounds scan work for ${name}`, t => {
    const parser = previewParser(input.length * 64);
    const result = parser.render(input);
    const start = performance.now();
    const plain = parser.plain(input);
    const elapsed = performance.now() - start;
    t.diagnostic(`${input.length} characters: ${parser.work()} string operations; uninstrumented parser ${elapsed.toFixed(3)} ms`);
    assert.equal(result.length, 1);
    assert.ok(parser.work() > 0);
    if (literal === true) {
      assert.equal(result[0].props.children.length, 1);
      assert.equal(result[0].props.children.join(''), input);
      assert.equal(plain[0].props.children.length, 1);
      assert.equal(plain[0].props.children.join(''), input);
    } else {
      const markup = renderToStaticMarkup(React.createElement(React.Fragment, null, plain));
      assert.equal(renderToStaticMarkup(React.createElement(React.Fragment, null, result)), markup);
      assert.match(markup, literal);
    }
  });
}

test('Markdown preview keeps nested emphasis and literal code in their original order', () => {
  const parser = previewParser();
  for (const [outer, inner, innerTag] of [['*', '**', 'strong'], ['_', '__', 'u']]) {
    for (const word of ['one', 'two words', 'café', '東京']) {
      for (const ticks of ['`', '``']) {
        const code = ticks + outer + ticks;
        const input = outer + 'a ' + inner + word + inner + ' ' + code + ' z' + outer;
        const html = renderToStaticMarkup(React.createElement(React.Fragment, null, parser.plain(input)));
        assert.equal(html, `<div><em>a <${innerTag}>${word}</${innerTag}> <code>${outer}</code> z</em></div>`, input);
      }
    }
  }
});

test('preview token is sent on API requests from this tab', async () => {
  let headers;
  const { app, session } = harness(async (_url, options) => {
    headers = options.headers;
    return { ok: true, headers: { get: () => null }, text: async () => '{}' };
  });
  session.set('jmodguard_preview', 'preview-token');
  await app.api('/api/me');
  assert.equal(headers['x-jmodguard-preview'], 'preview-token');
});

test('preview fragment remains fail-closed when session storage is blocked', async () => {
  let headers;
  const blocked = {
    get() { throw new Error('blocked'); },
    set() { throw new Error('blocked'); },
    delete() { throw new Error('blocked'); },
  };
  const h = harness(async (_url, options) => {
    headers = options.headers;
    return { ok: true, headers: { get: () => null }, text: async () => '{}' };
  }, new Map(), blocked);
  h.location.hash = '#preview=fragment-token';
  h.app.capturePreviewToken();
  assert.equal(h.app.currentPreviewToken(), 'fragment-token');
  await h.app.api('/api/me');
  assert.equal(headers['x-jmodguard-preview'], 'fragment-token');
  assert.equal(h.historyUrls.length, 0);

  let reloadHeaders;
  const reloaded = harness(async (_url, options) => {
    reloadHeaders = options.headers;
    return { ok: true, headers: { get: () => null }, text: async () => '{}' };
  }, new Map(), blocked);
  reloaded.location.hash = h.location.hash;
  reloaded.app.capturePreviewToken();
  await reloaded.app.api('/api/me');
  assert.equal(reloadHeaders['x-jmodguard-preview'], 'fragment-token');
});

test('preview bearer is not accepted from a query string', async () => {
  let headers;
  const h = harness(async (_url, options) => {
    headers = options.headers;
    return { ok: true, headers: { get: () => null }, text: async () => '{}' };
  });
  h.location.search = '?preview=query-token';
  h.app.capturePreviewToken();
  assert.equal(h.app.currentPreviewToken(), null);
  await h.app.api('/api/me');
  assert.equal(headers['x-jmodguard-preview'], undefined);
});

test('expired preview clears the bearer and leaves the preview tab', async () => {
  const h = harness(async () => ({
    ok: false,
    status: 410,
    headers: { get: () => null },
    text: async () => JSON.stringify({ error: 'preview expired', code: 'preview_expired' }),
  }));
  h.session.set('jmodguard_preview', 'expired-token');
  await assert.rejects(h.app.api('/api/me'), /preview expired/);
  assert.equal(h.session.has('jmodguard_preview'), false);
  assert.equal(h.location.replaced, '/');
});

test('View as hands the preview bearer through a URL fragment', async () => {
  const requests = [];
  const h = harness(async (url, options) => {
    if (url === '/api/preview') requests.push([options.method, JSON.parse(options.body)]);
    return response({ token: 'new-preview-token' });
  });
  h.app.state.me.is_bot_owner = true;
  h.app.navigate('analytics');
  const tools = h.nodes.get('#server-rail #owner-tools');
  const profile = tools.querySelector('select[aria-label="Preview profile"]');
  assert.deepEqual([...profile.options].map(option => option.value), ['administrator', 'moderator', 'settings', 'member']);
  profile.value = 'moderator';
  await fire(profile, 'change');
  await fire(h.nodes.get('[data-rail-toggle]'), 'click');
  const button = findNode(tools, n => n.textContent === 'View as…');
  await fire(button, 'click');
  assert.deepEqual(requests, [['POST', { guild_id: h.app.state.guildId, profile: 'moderator' }]]);
  assert.equal(h.opened[0][0], '/#preview=new-preview-token');
  assert.equal(h.opened[0][1], '_blank');
  assert.equal(h.opened[0][2], 'noopener');
});

test('only the owner sees the same-origin Administration link', () => {
  const h = harness();
  h.app.state.me.is_bot_owner = false;
  h.app.bindOwnerTools();
  assert.equal(findNode(h.nodes.get('#owner-tools'), n => n.textContent === 'Administration'), null);
  h.app.state.me.is_bot_owner = true;
  h.app.bindOwnerTools();
  const link = findNode(h.nodes.get('#owner-tools'), n => n.textContent === 'Administration');
  assert.equal(link.getAttribute('href'), '/administration/index.html');
});

test('parseSnowflake keeps IDs as digit strings', () => {
  const h = harness();
  assert.equal(h.app.parseSnowflake('9007199254740993'), '9007199254740993');
  assert.equal(h.app.parseSnowflake('<#9007199254740993>'), '9007199254740993');
  assert.equal(h.app.parseSnowflake('https://discord.com/channels/10/9007199254740993'), '9007199254740993');
  assert.equal(h.app.parseSnowflake('general'), '');
  assert.equal(h.app.parseSnowflake('<@&9007199254740993>'), '9007199254740993');
  assert.equal(h.app.parseSnowflake('<@!9007199254740993>'), '9007199254740993');
});

test('cross-origin dashboard config loads and saves use credentialed fetches', async () => {
  const calls = [];
  const h = harness(async (url, { method, credentials }) => {
    calls.push({ url, method, credentials });
    return response({ enrollment_id: 'membership', settings: { prefix: '!' } });
  });
  h.window.JMODGUARD_API_BASE = 'https://api.example.test';
  const path = `/api/guilds/${h.app.state.guildId}`;

  assert.equal(await h.app.loadConfig(), true);
  await h.app.api(`${path}/settings`, 'PUT', { prefix: '?' });

  assert.deepEqual(calls.map(({ url, method }) => `${method} ${url}`), [
    `POST https://api.example.test${path}/config`,
    `PUT https://api.example.test${path}/settings`,
  ]);
  assert.deepEqual(calls.map(({ credentials }) => credentials), ['include', 'include']);
});

test('signed-out landing footer links to public policies on the page origin', async () => {
  const dashboard = fs.readFileSync(new URL('../../dist/frontend/index.html', import.meta.url), 'utf8');
  const stylesheet = fs.readFileSync(new URL('../../dist/frontend/style.css', import.meta.url), 'utf8');
  assert.match(dashboard, /id="app"/);
  assert.match(stylesheet, /\.legal-links\b/);
  for (const splitOrigin of [false, true]) {
    const h = harness(async () => ({
      ok: false,
      status: 401,
      headers: { get: () => null },
      text: async () => JSON.stringify({ error: 'not authenticated' }),
    }));
    const apiOrigin = new URL(h.document.URL);
    apiOrigin.hostname = `api.${apiOrigin.hostname}`;
    h.window.JMODGUARD_API_BASE = splitOrigin ? apiOrigin.origin : '';
    await h.app.init();
    await settle();
    const links = h.document.querySelectorAll('#login-view footer nav[aria-label="Policies"] a');
    assert.deepEqual(Array.from(links, link => [link.textContent, link.href]), [
      ['Privacy Policy', `${h.window.location.origin}/privacy`],
      ['Terms of Service', `${h.window.location.origin}/terms`],
    ]);
  }
});

test('signed-in dashboard footer links to public policies on the page origin', async () => {
  const h = harness(async () => response({ user: { id: '123456789012345678' }, guilds: [] }));
  h.window.JMODGUARD_API_BASE = 'https://api.example.test';
  await h.app.init();
  await settle();
  const links = h.document.querySelectorAll('#main-view footer.workspace-footer nav[aria-label="Policies"] a');
  assert.deepEqual(Array.from(links, link => [link.textContent, link.href]), [
    ['Privacy Policy', `${h.window.location.origin}/privacy`],
    ['Terms of Service', `${h.window.location.origin}/terms`],
  ]);
});

test('unauthenticated settings save returns to login', async () => {
  const h = harness(async () => ({
    ok: false,
    status: 400,
    headers: { get: () => null },
    text: async () => JSON.stringify({ error: 'not authenticated' }),
  }));
  h.app.state.config = { settings: { prefix: '!', bot_name: 'Guard' }, settings_override: {}, global_settings: { prefix: '/' } };
  h.app.state.tab = 'settings';
  h.app.tabSettings();
  const inputs = h.elements.filter(n => n.localName === 'input');
  const save = h.elements.find(n => n.localName === 'button' && n.textContent === 'Save');
  inputs[0].value = '?';
  await fire(save, 'click', {});
  assert.equal(h.nodes.get('#login-view').classList.contains('hidden'), false);
});

test('rule badges separate status from heading and preserve distinct semantic variants', () => {
  const { app } = harness();
  for (const enabled of [false, true]) {
    for (const dry_run of [false, true]) {
      const variant = enabled ? (dry_run ? 'rule-badge-dry' : 'rule-badge-on') : 'rule-badge-off';
      const card = app.ruleCard({ name: 'Mention spam', rule_id: 'mention_spam', global: {}, guild_override: {}, effective: { enabled, dry_run } });
      assert.equal(textOf(findNode(card, n => n.localName === 'h3')), 'Mention spam');
      const badge = findNode(card, n => String(n.className).split(/\s+/).includes(variant));
      assert.ok(badge, variant);
      assert.equal(badge.getAttribute('data-variant'), 'outline');
      assert.ok(findNode(card, n => String(n.className).split(/\s+/).includes('scope-tag')));
      assert.ok(findNode(card, n => String(n.className).split(/\s+/).includes('override-tag')));
    }
  }
});

test('escalation editor labels numeric fields and saves edited threshold, duration and reason values', async () => {
  let submitted;
  const h = harness(async (url, options) => {
    if (options.method === 'PUT') submitted = JSON.parse(options.body);
    return response({ settings: {}, rules: [], commands: [], log_channels: [], badwords: [] });
  });
  const modal = await h.app.editRule({ name: 'Mention spam', rule_id: 'mention_spam', effective: { enabled: true, dry_run: true, params: {}, actions: [{ at: 1, action: 'warn', duration_minutes: 0, delete_days: 1, reason: 'spam' }] } });
  const label = (text) => findNode(modal, n => n.localName === 'label' && textOf(n).startsWith(text));
  // #621: each step shows only its own action's setting.
  assert.equal(label('Timeout (minutes)'), null, 'warn has no minutes');
  assert.equal(label('Ban behavior'), null, 'warn has no ban behavior');
  await chooseOption(modal.querySelector('.escalation-step select'), 'Timeout');
  assert.ok(label('Timeout (minutes)'));
  assert.equal(label('Timeout (minutes)').control.value, '0', 'an escalation step keeps its saved minutes');
  assert.equal(label('Ban behavior'), null);
  for (const [text, value] of [['Strike count', '3'], ['Timeout (minutes)', '15'], ['Reason template', 'Updated reason']]) {
    const wrapper = label(text);
    assert.ok(wrapper, text);
    const input = wrapper.control;
    assert.equal(input?.localName, 'input');
    input.value = value;
    await fire(input, 'change');
  }
  assert.match(textOf(modal.querySelector('.rule-summary')), /: Strike 3: Timeout 15 min\. Dry-run: only logs\.$/);
  await chooseOption(modal.querySelector('.escalation-step select'), 'Ban');
  assert.equal(label('Timeout (minutes)'), null, 'ban hides minutes');
  assert.equal(label('Ban behavior').control.value, 'legacy', 'existing day count stays selected');
  await fire(findNode(modal, n => n.localName === 'button' && n.textContent === 'Save'), 'click', {});
  assert.equal(submitted.data.actions[0].at, 3);
  assert.equal(submitted.data.actions[0].action, 'ban');
  assert.equal(submitted.data.actions[0].duration_minutes, 15);
  assert.equal(submitted.data.actions[0].delete_days, 1, 'editing other fields preserves legacy days');
  assert.equal(submitted.data.actions[0].reason, 'Updated reason');
});

// Picker boxes that are replaced by named choices when the snapshot arrives.
const pickerNames = {
  roles: [
    { id: '9007199254740993', name: 'Moderators', color: 0, position: 3, managed: false },
  ],
  channels: [
    { id: '9007199254740995', name: 'mod-chat', kind: 'text', parent_id: null, position: 1 },
  ],
};

const pickerRule = { name: 'Mention spam', rule_id: 'mention_spam', effective: {
  enabled: true, dry_run: true, params: {}, actions: [{ at: 1, action: 'warn' }],
  whitelist_roles: [], whitelist_channels: [], whitelist_users: [], include_channels: [],
} };

test('both rule editors batch saved user exception labels and keep missing member fallbacks', async () => {
  const custom = {
    ...pickerRule, name: 'Custom pattern', rule_id: 'custom:0123456789abcdef',
    effective: { ...pickerRule.effective, name: 'Custom pattern', params: { kind: 'pattern', pattern: 'spam' } },
  };
  const ids = Array.from({ length: 25 }, (_, i) => String(9007199254740993n + BigInt(i)));
  for (const rule of [pickerRule, custom]) {
    for (const saved of [[], [ids[0]], ids, [ids[0], ids[0], ids[1]]]) {
      const calls = [];
      const h = harness(async (url, options) => {
        calls.push({ url, options });
        if (url.endsWith('/server-names')) return response(pickerNames);
        if (url.endsWith('/members/names')) return response({ [ids[0]]: 'Stored name', [ids[1]]: ids[1] });
        return response({});
      });
      h.app.state.config = { enrollment_id: 'page-membership' };
      const modal = await h.app.editRule({ ...rule, effective: { ...rule.effective, whitelist_users: saved } });
      await settle();
      const names = calls.filter(({ url }) => url.endsWith('/server-names'));
      assert.equal(names.length, 1, rule.rule_id);
      const members = calls.filter(({ url }) => /\/members\//.test(url));
      const uniqueIds = [...new Set(saved)];
      assert.equal(members.length, uniqueIds.length ? 1 : 0, rule.rule_id);
      if (saved.length) {
        const { url, options } = members[0];
        assert.equal(url, `/api/guilds/${h.app.state.guildId}/members/names`);
        assert.equal(options.method, 'POST');
        assert.equal(options.headers['x-jmodguard-enrollment'], 'page-membership');
        assert.deepEqual(JSON.parse(options.body), { user_ids: uniqueIds });
      }
      if (uniqueIds.length === saved.length) {
        const chips = [...modal.querySelectorAll('ul.picker-chips[aria-label="Skip users"] .picker-chip-text')].map(textOf);
        assert.deepEqual(chips, saved.map(id => id === ids[0] ? 'Stored name' : id === ids[1] ? id : `User ${id}`));
      }
      assert.equal(h.app.isDirty(), false);
    }
  }
});

test('rule exception name batches keep edits and discard the prior guild response', async () => {
  const saved = '9007199254740997';
  const draft = '9007199254740998';
  const pending = [];
  const { h, railButtons } = await switcherHarness(switcherGuilds, () => true, (url, request) => {
    if (url.endsWith('/server-names')) return response(pickerNames);
    if (url.endsWith('/members/names')) {
      return new Promise(resolve => pending.push({ url, signal: request.signal, resolve }));
    }
  });
  const rule = { ...pickerRule, effective: { ...pickerRule.effective, whitelist_users: [saved] } };

  await h.app.editRule(rule);
  assert.equal(pending[0].url, `/api/guilds/${switcherGuilds[0].id}/members/names`);
  await fire(railButtons()[1], 'click');
  assert.equal(pending[0].signal.aborted, true);

  const modal = await h.app.editRule(rule);
  assert.equal(pending[1].url, `/api/guilds/${switcherGuilds[1].id}/members/names`);
  const user = pickerLabelled(modal, 'Skip users');
  user.value = draft;
  await fire(user, 'input');
  await fire(user, 'keydown', { key: 'Enter' });
  const chips = () => [...modal.querySelectorAll('ul[aria-label="Skip users"] .picker-chip-text')].map(textOf);
  assert.deepEqual(chips(), [`User ${saved}`, `User ${draft}`]);

  pending[0].resolve(response({ [saved]: 'Prior guild name' }));
  await settle();
  assert.deepEqual(chips(), [`User ${saved}`, `User ${draft}`]);
  pending[1].resolve(response({ [saved]: 'Current guild name' }));
  await settle();
  assert.deepEqual(chips(), ['Current guild name', `User ${draft}`]);
  assert.equal(h.app.isDirty(), true);
  assert.equal(pending.length, 2);
});
