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
  iconUrl,
  pickerByName,
  pickerLabelled,
  settleMemberSearch,
  switcherGuilds,
  switcherHarness,
} from './shared.mjs';
import fs from 'node:fs';
import { performance } from 'node:perf_hooks';

test('case administration reaches later pages, all admitted history and inline evidence', async () => {
  const ids = Array.from({length: 51}, (_, i) => (i + 1).toString(16).padStart(32, '0'));
  const calls = [];
  const h = harness(async (url) => {
    calls.push(url);
    const u = new URL(url, 'https://fixture.test');
    if (u.pathname.endsWith('/history')) {
      // The history contract admits 64 entries, so a full first page is the whole case.
      const start = Number(u.searchParams.get('after'));
      const count = Math.max(0, Math.min(Number(u.searchParams.get('limit')), 64 - start));
      return response({history: Array.from({length: count}, (_, i) => ({id: `n${start + i + 1}`, sequence: String(start + i + 1), entry: {recorded_at_ms: 1, body: {note: {text: `note ${start + i + 1}`}}}}))});
    }
    if (u.pathname.endsWith('/evidence')) return response({evidence: []});
    if (u.pathname.endsWith('/cases')) return u.searchParams.has('after')
      ? response({cases: ids.slice(50), can_delete: true, next_cursor: null})
      : response({cases: ids.slice(0, 50), can_delete: true, next_cursor: 'opaque%2Fcursor'});
    return response({can_delete: true, case: {action: 'warning', evidence: {text: [{text: '<script>literal excerpt</script>', message_id: '9', channel_id: '8', author_id: '7'}]}}});
  });
  const root = await casesView(h);
  await settle();
  const next = findNode(root, n => n.localName === 'button' && n.textContent === 'Next page');
  assert.equal(next.disabled, false);
  fire(next, 'click');
  await settle();
  assert.ok(calls.some(url => new URL(url, 'https://fixture.test').searchParams.get('after') === 'opaque%2Fcursor'));
  const caseButton = findNode(root, n => n.localName === 'button' && n.getAttribute('aria-label') === `Open case ${ids[50]}`);
  fire(caseButton, 'click');
  await settle();
  const dialog = caseDialog(h);
  assert.ok(dialog, 'the case opens in a dialog');
  assert.ok(textOf(dialog).includes('note 1'));
  assert.ok(textOf(dialog).includes('note 64'));
  assert.deepEqual(calls.filter(url => url.includes('/history')).map(url => new URL(url, 'https://fixture.test').searchParams.get('after')), ['0']);
  const excerpt = findNode(dialog, n => n.localName === 'pre');
  assert.equal(excerpt.textContent, '<script>literal excerpt</script>');
  assert.equal(next.disabled, true);
});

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

test('acknowledged case note no longer leaves a false unsaved warning', async () => {
  const id = 'b'.repeat(32);
  const h = harness(async (url, options) => {
    if (options?.method === 'POST' && options.body) return response({ ok: true });
    if (url.includes('/history')) return response({ history: [] });
    if (url.includes('/evidence')) return response({ evidence: [] });
    if (url.includes('/cases?')) return response({ cases: [id] });
    return response({ case: { action: 'warning', evidence: {} }, can_delete: true });
  });
  const root = await casesView(h);
  await settle();
  fire(findNode(root, n => n.localName === 'button' && n.getAttribute('aria-label') === `Open case ${id}`), 'click');
  await settle();
  const note = findNode(caseDialog(h), n => n.localName === 'textarea');
  note.value = 'saved note';
  h.app.markDirty();
  const submit = findNode(caseDialog(h), n => n.localName === 'button' && n.textContent === 'Add note');
  await fire(submit, 'click', {});
  assert.equal(h.app.isDirty(), false);
  assert.equal(findNode(caseDialog(h), n => n.localName === 'textarea').value, '', 'acknowledged note must not remain as a fresh draft');
});

// Exercise the mounted template preview, including draft edits, through its real renderer.
function markdownPreview(text) {
  const h = harness();
  h.app.state.config = {templates: [{event: 'automod', effective: text}]};
  h.app.navigate('templates');
  return {h, panel: h.document.querySelector('.template-preview .log-embed-description')};
}

test('Markdown preview renders supported block and inline formatting', () => {
  const h = harness();
  for (const [name, input, selector, expected] of [
    ['heading 1', '# One', 'h1', 'One'],
    ['heading 2', '## Two', 'h2', 'Two'],
    ['heading 3', '### Three', 'h3', 'Three'],
    ['subtext', '-# Small **note**', 'small strong', 'note'],
    ['subtext links', '-# [Docs](https://example.test)', 'small a[href="https://example.test"]', 'Docs'],
    ['single-line quotes', '> **quoted**\n> second\nafter', 'blockquote strong', 'quoted'],
    ['multiline quotes', '>>> first\nsecond\n**third**', 'blockquote strong', 'third'],
    ['bullet lists', '- first\n* **second**', 'ul > li strong', 'second'],
    ['numbered lists', '3. first\n4. **second**', 'ol[start="3"] > li strong', 'second'],
    ['underline', '__under__', 'u', 'under'],
    ['strikethrough', '~~gone~~', 's', 'gone'],
    ['bold', '**bold**', 'strong', 'bold'],
    ['star italics', '*italic*', 'em', 'italic'],
    ['underscore italics', '_italic_', 'em', 'italic'],
    ['bold italics', '***both***', 'strong em', 'both'],
    ['nested emphasis and code', '__**bold `**literal**` end**__', 'u strong code', '**literal**'],
    ['bold inside italics', '*italic **bold** italic*', 'em > strong', 'bold'],
    ['italics closing with bold', '**bold *italic***', 'strong > em', 'italic'],
    ['underline inside underscore italics', '_italic __under__ italic_', 'em > u', 'under'],
    ['multiple-backtick code', '``literal `tick``', 'code', 'literal `tick'],
    ['spoilers', '||secret **bold**||', 'details summary', 'Spoiler'],
    ['inline code', '`**literal** <b>`', 'code', '**literal** <b>'],
    ['fenced code', '```js\n**literal** <b>\n```', 'pre code', '**literal** <b>'],
    ['masked links', '[**Docs**](https://example.test/a?x=1&y=2)', 'a strong', 'Docs'],
  ]) {
    h.app.state.config = {templates: [{event: 'automod', effective: input}]};
    h.app.navigate('templates');
    const panel = h.document.querySelector('.template-preview .log-embed-description');
    assert.equal(panel.querySelector(selector)?.textContent, expected, name);
  }
});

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

test('Markdown preview handles safe link attributes, nested lists and literal code blocks', () => {
  const {panel} = markdownPreview('[link](HTTP://example.test/a_(b)?x="&y=1)\n- parent\n  - nested\n```html\n<script> & **literal**\n# no heading\n```');
  assert.equal(panel.querySelector('a')?.getAttribute('href'), 'HTTP://example.test/a_(b)?x="&y=1');
  assert.equal(panel.querySelector('a')?.getAttribute('rel'), 'noreferrer noopener');
  assert.equal(panel.querySelector('a')?.getAttribute('onclick'), null);
  assert.equal(panel.querySelector('ul ul li')?.textContent, 'nested');
  assert.equal(panel.querySelector('pre code')?.textContent, '<script> & **literal**\n# no heading');
  assert.equal(panel.querySelector('script,h1'), null);
});

test('Markdown preview updates unsaved edits and preserves sample substitutions', async () => {
  const {h, panel} = markdownPreview('**Hello {user}**');
  assert.equal(panel.querySelector('strong')?.textContent, 'Hello Alice');
  const input = h.document.querySelector('.template-card textarea');
  input.value = '## Changed\n__under__ and ||secret||';
  await fire(input, 'input');
  assert.equal(panel.querySelector('h2')?.textContent, 'Changed');
  assert.equal(panel.querySelector('u')?.textContent, 'under');
  assert.equal(panel.querySelector('details')?.open, false);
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

// Captured from main 3d80be82d020ee6c31244377a04abb6afe73f88f before
// changing the parser. These include #487/#504 fixtures; the nested-emphasis
// row uses Discord's result from #515.
const previewBaseline = [
  [
    "[**Docs**](https://example.test/a?x=1&y=2)",
    "<div><a href=\"https://example.test/a?x=1&amp;y=2\" target=\"_blank\" rel=\"noreferrer noopener\"><strong>Docs</strong></a></div>"
  ],
  [
    "[outer [inner]](https://example.test/a_(b))",
    "<div><a href=\"https://example.test/a_(b)\" target=\"_blank\" rel=\"noreferrer noopener\">outer [inner]</a></div>"
  ],
  [
    "[a]([b](https://example.test)",
    "<div>[a](<a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">b</a></div>"
  ],
  [
    "[a](unclosed [b](https://example.test)",
    "<div>[a](unclosed <a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">b</a></div>"
  ],
  [
    "[[[a](https://example.test)",
    "<div><a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">[[a</a></div>"
  ],
  [
    "[a](",
    "<div>[a](</div>"
  ],
  [
    "[a]",
    "<div>[a]</div>"
  ],
  [
    "](",
    "<div>](</div>"
  ],
  [
    "[[[]",
    "<div>[[[]</div>"
  ],
  [
    "[[[[late]",
    "<div>[[[[late]</div>"
  ],
  [
    "[[[[late](x)",
    "<div>[[[[late](x)</div>"
  ],
  [
    "[a](https://example.test/a_(b)) tail",
    "<div><a href=\"https://example.test/a_(b)\" target=\"_blank\" rel=\"noreferrer noopener\">a</a> tail</div>"
  ],
  [
    "[a](https://example.test/a_(b) tail",
    "<div>[a](https://example.test/a_(b) tail</div>"
  ],
  [
    "[a](javascript:alert(1)) **next**",
    "<div>[a](javascript:alert(1)) <strong>next</strong></div>"
  ],
  [
    "[a](//example.test) [b](https://example.test)",
    "<div>[a](//example.test) <a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">b</a></div>"
  ],
  [
    "[a](https://exa mple.test) [b](",
    "<div>[a](https://exa mple.test) [b](</div>"
  ],
  [
    "\\\\[escaped](https://example.test) [a\\\\](https://example.test)",
    "<div>\\<a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">escaped</a> <a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">a\\</a></div>"
  ],
  [
    "[a\\\\\\\\](https://example.test/a\\\\(b\\\\))",
    "<div>[a\\\\\\\\](https://example.test/a\\\\(b\\\\))</div>"
  ],
  [
    "[a\\\\\\\\\\\\](x) [b](https://example.test)",
    "<div>[a\\\\\\\\\\\\](x) <a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">b</a></div>"
  ],
  [
    "[a](https://example.test/a\\\\\\\\(b)) [b](https://example.test)",
    "<div>[a](https://example.test/a\\\\\\\\(b)) <a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">b</a></div>"
  ],
  [
    "[a `](literal)`](https://example.test)",
    "<div>[a `](literal)`](https://example.test)</div>"
  ],
  [
    "`[a](https://example.test)` [b]",
    "<div><code>[a](https://example.test)</code> [b]</div>"
  ],
  [
    "**[a](https://example.test)** _[b]_ __[c](bad)__",
    "<div><strong><a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">a</a></strong> <em>[b]</em> <u>[c](bad)</u></div>"
  ],
  [
    "*italic **bold** italic*",
    "<div><em>italic <strong>bold</strong> italic</em></div>"
  ],
  [
    "__**bold `**literal**` end**__",
    "<div><u><strong>bold <code>**literal**</code> end</strong></u></div>"
  ],
  [
    "***[a](https://example.test)*** ||[b](bad)||",
    "<div><strong><em><a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">a</a></em></strong> <details class=\"preview-spoiler\"><summary>Spoiler</summary>[b](bad)</details></div>"
  ],
  [
    "# [title](https://example.test)\r\n> [quote]\r\n- [[item]\n  - `[code]`",
    "<h1><a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">title</a></h1><blockquote><div>[quote]</div></blockquote><ul><li><div>[[item]</div><ul><li><div><code>[code]</code></div></li></ul></li></ul>"
  ],
  [
    ">>> [a](https://example.test)\n[b](",
    "<blockquote><div><a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">a</a></div><div>[b](</div></blockquote>"
  ],
  [
    "```md\n[a](https://example.test) **literal**\n```\n[a]",
    "<pre><code>[a](https://example.test) **literal**</code></pre><div>[a]</div>"
  ],
  [
    "[a](https://example.test) [b](https://example.test/(c))",
    "<div><a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">a</a> <a href=\"https://example.test/(c)\" target=\"_blank\" rel=\"noreferrer noopener\">b</a></div>"
  ],
  [
    "[a](https://example.test/a\\)b) [b](https://example.test)",
    "<div><a href=\"https://example.test/a)b\" target=\"_blank\" rel=\"noreferrer noopener\">a</a> <a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">b</a></div>"
  ],
  [
    "[a](https://example.test)\\[b](",
    "<div><a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">a</a>[b](</div>"
  ],
  [
    "[a](https://example.test) **[** [b](https://example.test)",
    "<div><a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">a</a> <strong>[</strong> <a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">b</a></div>"
  ],
  [
    "[a]([[[[x](bad)) [good](https://example.test)",
    "<div>[a]([[[[x](bad)) <a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">good</a></div>"
  ],
  [
    "[a](https://example.test/a_(b)) [x]([y](https://example.test)",
    "<div><a href=\"https://example.test/a_(b)\" target=\"_blank\" rel=\"noreferrer noopener\">a</a> [x](<a href=\"https://example.test\" target=\"_blank\" rel=\"noreferrer noopener\">y</a></div>"
  ],
  [
    "Message deleted\n\n**Channel:** #general\n**Author:** @alice\n**Time:** `Nov 09, 2026 • 22:35:54 UTC`\n**Last observed text:** FREE NITRO https://example.test",
    "<div>Message deleted</div><div><br/></div><div><strong>Channel:</strong> #general</div><div><strong>Author:</strong> @alice</div><div><strong>Time:</strong> <code>Nov 09, 2026 • 22:35:54 UTC</code></div><div><strong>Last observed text:</strong> FREE NITRO https://example.test</div>"
  ],
  [
    "[link](HTTP://example.test/a_(b)?x=\"&y=1)\n- parent\n  - nested\n```html\n<script> & **literal**\n# no heading\n```",
    "<div><a href=\"HTTP://example.test/a_(b)?x=&quot;&amp;y=1\" target=\"_blank\" rel=\"noreferrer noopener\">link</a></div><ul><li><div>parent</div><ul><li><div>nested</div></li></ul></li></ul><pre><code>&lt;script&gt; &amp; **literal**\n# no heading</code></pre>"
  ],
  [
    "\\# literal\n\\> literal\n\\- literal\n<script>alert(1)</script>&lt;b&gt;\n[bad](https:\n//example.test)",
    "<div># literal</div><div>&gt; literal</div><div>- literal</div><div>&lt;script&gt;alert(1)&lt;/script&gt;&amp;lt;b&amp;gt;</div><div>[bad](https:</div><div>//example.test)</div>"
  ],
  // Code-span closers, captured from main 4c406d8ed6b3067bbb47a81410fc445122f7d5ae
  // before indexing backtick runs.
  [
    "a ``code` with tick`` b",
    "<div>a <code>code` with tick</code> b</div>"
  ],
  [
    "a ```x`` y````z",
    "<div>a <code>x`` y</code>`z</div>"
  ],
  [
    "a ```x`y`",
    "<div>a ``<code>x</code>y`</div>"
  ],
  [
    "a `x\\` y` z",
    "<div>a <code>x\\</code> y` z</div>"
  ],
  [
    "*a `*` b* _c ``_`` d_",
    "<div><em>a <code>*</code> b</em> <em>c <code>_</code> d</em></div>"
  ],
  [
    "**a ``**`` b `c**",
    "<div><strong>a <code>**</code> b `c</strong></div>"
  ],
  [
    "~~a `~~` ~~ ||b ```||``` c||",
    "<div><s>a <code>~~</code> </s> <details class=\"preview-spoiler\"><summary>Spoiler</summary>b <code>||</code> c</details></div>"
  ]
];

test('Markdown preview preserves main output for valid and malformed syntax', () => {
  const parser = previewParser();
  for (const [input, expected] of previewBaseline) {
    const html = renderToStaticMarkup(React.createElement(React.Fragment, null, parser.plain(input)));
    assert.equal(html, expected, JSON.stringify(input));
  }
});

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

test('Markdown preview preserves the complete long template on edit and save', async () => {
  let stored = '['.repeat(64000), saved;
  const config = () => ({enrollment_id: 'original', templates: [{event: 'automod', effective: stored}]});
  const h = harness(async (url, options) => {
    if (options.method === 'PUT' && url.endsWith('/templates/automod')) {
      saved = JSON.parse(options.body).template;
      stored = saved;
    }
    return response(url.endsWith('/config') ? config() : {});
  });
  h.app.state.config = config();
  h.app.navigate('templates');
  const input = h.document.querySelector('.template-card textarea');
  assert.equal(input.value, stored);
  assert.equal(input.hasAttribute('maxlength'), false);
  input.value = '[a]('.repeat(16000);
  await fire(input, 'input');
  assert.equal(input.value.length, 64000);
  await fire(findNode(h.document.querySelector('.template-card'), n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  assert.equal(saved, '[a]('.repeat(16000));
  assert.equal(h.app.state.config.templates[0].effective, saved);
  assert.equal(h.document.querySelector('.template-card textarea').value, saved);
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

test('preview fragment survives later storage loss and is removed on explicit return', async () => {
  const session = new Map();
  const first = harness(async () => ({
    ok: true,
    headers: { get: () => null },
    text: async () => '{}',
  }), new Map(), session);
  first.location.hash = '#preview=durable-token&tab=cases';
  first.app.capturePreviewToken();
  assert.equal(session.get('jmodguard_preview'), 'durable-token');
  assert.equal(first.historyUrls.length, 0);

  session.clear();
  let headers;
  const reloaded = harness(async (_url, options) => {
    headers = options.headers;
    return { ok: true, headers: { get: () => null }, text: async () => '{}' };
  }, new Map(), session);
  reloaded.location.hash = first.location.hash;
  reloaded.app.capturePreviewToken();
  await reloaded.app.api('/api/me');
  assert.equal(headers['x-jmodguard-preview'], 'durable-token');

  reloaded.app.returnFromPreview();
  assert.equal(reloaded.app.currentPreviewToken(), null);
  assert.deepEqual(reloaded.historyUrls, ['/#tab=cases']);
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

test('unauthenticated blocked-storage preview never exposes owner login', async () => {
  const blocked = {
    get() { throw new Error('blocked'); },
    set() { throw new Error('blocked'); },
    delete() { throw new Error('blocked'); },
  };
  const h = harness(async () => ({
    ok: false,
    status: 401,
    headers: { get: () => null },
    text: async () => JSON.stringify({ error: 'not authenticated' }),
  }), new Map(), blocked);
  h.location.hash = '#preview=still-read-only';
  h.app.capturePreviewToken();

  await h.app.init();

  assert.equal(h.nodes.get('#startup-view').classList.contains('hidden'), false);
  assert.equal(h.nodes.get('#login-view'), null);
  assert.equal(h.nodes.get('#preview-return-link').classList.contains('hidden'), false);
  assert.match(h.nodes.get('#startup-status').textContent, /preview is no longer signed in/i);
  assert.equal(h.app.currentPreviewToken(), 'still-read-only');

  h.app.returnFromPreview();
  assert.equal(h.app.currentPreviewToken(), null);
});

test('post-boot preview authentication loss enters the unavailable state', async () => {
  const session = new Map([['jmodguard_preview', 'preview-token']]);
  const h = harness(async () => ({
    ok: false,
    status: 401,
    headers: { get: () => null },
    text: async () => JSON.stringify({ error: 'not authenticated' }),
  }), new Map(), session);

  await assert.rejects(h.app.api('/api/guilds/10/cases'), /not authenticated/);

  assert.equal(h.nodes.get('#startup-view').classList.contains('hidden'), false);
  assert.equal(h.nodes.get('#login-view'), null);
  assert.equal(h.nodes.get('#preview-return-link').classList.contains('hidden'), false);
});

test('production session-expired response enters preview unavailable state', async () => {
  const session = new Map([['jmodguard_preview', 'preview-token']]);
  const h = harness(async () => ({
    ok: false,
    status: 400,
    headers: { get: () => null },
    text: async () => JSON.stringify({ error: 'session expired' }),
  }), new Map(), session);

  await h.app.init();

  assert.equal(h.nodes.get('#startup-view').classList.contains('hidden'), false);
  assert.equal(h.nodes.get('#login-view'), null);
  assert.equal(h.nodes.get('#preview-return-link').classList.contains('hidden'), false);
});

test('private downloads share preview authentication-loss handling', async () => {
  for (const [status, message] of [[401, 'not authenticated'], [400, 'session expired']]) {
    const session = new Map([['jmodguard_preview', 'preview-token']]);
    const h = harness(async () => ({
      ok: false,
      status,
      text: async () => JSON.stringify({ error: message }),
    }), new Map(), session);

    await assert.rejects(h.app.downloadPrivate('/api/guilds/10/cases/1/evidence/2'), new RegExp(message));

    assert.equal(h.nodes.get('#startup-view').classList.contains('hidden'), false);
    assert.equal(h.nodes.get('#login-view'), null);
    assert.equal(h.nodes.get('#preview-return-link').classList.contains('hidden'), false);
  }
});

test('parseSnowflake keeps IDs as digit strings', () => {
  const h = harness();
  assert.equal(h.app.parseSnowflake('9007199254740993'), '9007199254740993');
  assert.equal(h.app.parseSnowflake('<#9007199254740993>'), '9007199254740993');
  assert.equal(h.app.parseSnowflake('https://discord.com/channels/10/9007199254740993'), '9007199254740993');
  assert.equal(h.app.parseSnowflake('general'), '');
  assert.equal(h.app.parseSnowflake('<@&9007199254740993>'), '9007199254740993');
  assert.equal(h.app.parseSnowflake('<@!9007199254740993>'), '9007199254740993');
  const roles = h.app.splitIds('<@&9007199254740993>, 11');
  assert.equal(roles.length, 2);
  assert.equal(roles[0], '9007199254740993');
  assert.equal(roles[1], '11');
  const empty = h.app.splitIds('');
  assert.equal(empty.length, 0);
  assert.throws(
    () => h.app.splitIds('not-an-id, 22'),
    /digits, mentions, or channel URLs/,
  );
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

test('workspace assets use local sources and shared package tooling', () => {
  const html = fs.readFileSync(new URL('../../frontend/index.html', import.meta.url), 'utf8');
  const js = fs.readFileSync(new URL('../../frontend/app.js', import.meta.url), 'utf8');
  assert.doesNotMatch(html, /https?:\/\//);
  assert.doesNotMatch(js, /esm\.sh|cdn\.jsdelivr\.net|JMODGUARD_ESM_BASE|JMODGUARD_DAISYUI_HREF/);
  assert.equal(fs.existsSync(new URL('../../frontend/package.json', import.meta.url)), false);
  assert.equal(fs.existsSync(new URL('../../frontend/node_modules', import.meta.url)), false);
});

test('unauthenticated log-channel mutation returns to login', async () => {
  const h = harness(async () => ({
    ok: false,
    status: 400,
    headers: { get: () => null },
    text: async () => JSON.stringify({ error: 'not authenticated' }),
  }));
  const err = Object.assign(new Error('not authenticated'), { status: 400 });
  assert.equal(h.app.handleAuthLoss(err), true);
  await settle();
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

// #621: one plain-language summary per rule, in the bot's own terms (automod.rs).
test('rule editor summary describes every built-in rule and custom rule and updates live', async () => {
  const h = harness(async () => response({ roles: [], channels: [] }));
  const summary = (modal) => textOf(modal.querySelector('.rule-summary'));
  const ban = { at: 1, action: 'ban', delete_days: 0, purge_last_hour: false };
  for (const [rule_id, effective, expected] of [
    ['mention_spam', { enabled: true, dry_run: true, params: { window_secs: 10, max_mentions_in_window: 5 }, actions: [ban] },
      'When someone sends more than 5 @everyone, @here or role mentions within 10 seconds: Ban (keep messages). Dry-run: only logs.'],
    ['velocity', { enabled: true, dry_run: false, params: {}, actions: [{ at: 1, action: 'delete' }, { at: 2, action: 'timeout', duration_minutes: 30 }, { at: 4, action: 'kick' }] },
      'When someone sends more than 8 messages within 10 seconds: Strike 1: Delete the message · Strike 2: Timeout 30 min · Strike 4: Kick.'],
    ['new_member_url', { enabled: true, dry_run: false, params: { grace_secs: 120 }, actions: [{ at: 1, action: 'kick' }] },
      'When a member posts a link or invite within 120 seconds of joining: Kick.'],
    ['account_age', { enabled: false, dry_run: false, params: { min_age_days: 3 }, actions: [{ at: 1, action: 'log' }] },
      'When an account younger than 3 days posts a message: Log only. Off: the rule is ignored.'],
    ['invite', { enabled: true, dry_run: false, params: { allowlist_codes: ['ok'] }, actions: [{ at: 1, action: 'delete' }] },
      "When someone posts a Discord invite that isn't on the allowed list: Delete the message."],
    ['badword', { enabled: true, dry_run: false, params: {}, actions: [{ ...ban, purge_last_hour: true }] },
      'When a message matches your Badwords list: Ban (delete last hour).'],
    ['attachment_flood', { enabled: true, dry_run: false, params: { mode: 'exact_image', min_channels: 3, min_attachments: 2, window_secs: 60 }, actions: [{ at: 1, action: 'delete' }, ban] },
      'When someone posts the same 2 or more images in 3 or more channels within 60 seconds: Delete the messages and ban (keep messages).'],
    ['repeat_text', { enabled: true, dry_run: true, params: { mode: 'exact_text', min_channels: 3, min_length: 20, window_secs: 60 }, actions: [{ at: 1, action: 'log' }] },
      'When someone posts the same text (at least 20 characters) in 3 or more channels within 60 seconds: Delete the messages and ban (keep messages). Dry-run: only logs.'],
    ['known_spam', { enabled: true, dry_run: false, params: {}, actions: [{ ...ban, purge_last_hour: true }] },
      'When a message matches Known spam: Ban and delete the last hour of messages.'],
    ['custom:0123456789abcdef', { name: 'Links', enabled: true, dry_run: true, params: { kind: 'channel_content', links: true, attachments: false }, actions: [{ at: 1, action: 'timeout', duration_minutes: 10 }] },
      'When someone posts a link: Timeout 10 min. Dry-run: only logs.'],
  ]) {
    const modal = await h.app.editRule({ name: rule_id, rule_id, effective });
    assert.equal(summary(modal), expected, rule_id);
    // Every rule uses the same sections; only Trigger differs.
    assert.deepEqual([...modal.querySelectorAll('.editor-section-title')].map(textOf),
      ['Trigger', 'Actions', 'Exceptions', 'Scope'], rule_id);
    assert.ok(modal.querySelector('details.editor-advanced'), `${rule_id} keeps advanced options collapsed`);
    await fire(findNode(modal, n => n.localName === 'button' && n.textContent === 'Cancel'), 'click');
  }

  const modal = await h.app.editRule({ name: 'Mention spam', rule_id: 'mention_spam', effective: { enabled: true, dry_run: true, params: {}, actions: [ban] } });
  const input = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Maximum mentions in window').control;
  input.value = '7'; await fire(input, 'input');
  assert.match(summary(modal), /^When someone sends more than 7 @everyone/);
  input.value = ''; await fire(input, 'input');
  assert.match(summary(modal), /more than … @everyone/);
  await fire(findNode(modal, n => n.localName === 'label' && textOf(n) === 'Dry-run (log only)').control, 'change', { target: { checked: false } });
  assert.match(summary(modal), /Ban \(keep messages\)\.$/);
  await chooseOption(modal.querySelector('.ban-behavior select'), 'Delete last hour');
  assert.match(summary(modal), /Ban \(delete last hour\)\.$/);
  await fire(findNode(modal, n => n.localName === 'label' && textOf(n) === 'Enabled').control, 'change', { target: { checked: false } });
  assert.match(summary(modal), /Off: the rule is ignored\.$/);
});

test('rule exception pickers show server names and save only the chosen IDs', async () => {
  const requests = [];
  let saved;
  const names = {
    roles: [
      { id: '987654321098765432', name: '@everyone', color: 0, position: 0, managed: false },
      { id: '9007199254740993', name: 'Moderators', color: 0x3498db, position: 3, managed: false },
      { id: '9007199254740994', name: 'Helpers', color: 0, position: 2, managed: false },
    ],
    channels: [
      { id: '50', name: 'Staff', kind: 'category', parent_id: null, position: 0 },
      { id: '9007199254740995', name: 'mod-chat', kind: 'text', parent_id: '50', position: 1 },
      { id: '9007199254740996', name: 'Lounge', kind: 'voice', parent_id: null, position: 2 },
    ],
  };
  const h = harness(async (url, options) => {
    requests.push({ url, method: options.method, enrollment: options.headers['x-jmodguard-enrollment'] });
    if (url.endsWith('/server-names')) return response(names);
    if (url.endsWith('/members/names')) return response({ '9007199254740997': 'Known Member' });
    if (url.includes('/members?')) return response({ members: [{ user_id: '9007199254740998', display_name: 'Searched Member' }] });
    if (options.method === 'PUT') saved = JSON.parse(options.body).data;
    return response({ settings: {}, rules: [], commands: [], log_channels: [], badwords: [] });
  });
  h.app.state.config = { enrollment_id: 'page-membership', rules: [] };
  const modal = await h.app.editRule({ name: 'Mention spam', rule_id: 'mention_spam', effective: {
    enabled: true, dry_run: true, params: {}, actions: [{ at: 1, action: 'warn' }],
    whitelist_roles: ['9007199254740993'], whitelist_channels: [], whitelist_users: ['9007199254740997'], include_channels: [],
  } });
  await settle();
  assert.ok(requests.every((r) => r.method === 'POST'), 'picker reads use POST so a CDN cannot reuse them');
  // The API refuses scoped reads without the loaded page's membership.
  assert.deepEqual(requests.filter((r) => r.url.endsWith('/server-names')).map((r) => r.enrollment), ['page-membership']);
  assert.deepEqual(requests.filter((r) => r.url.endsWith('/members/names')).map((r) => r.enrollment), ['page-membership']);
  const chips = (label) => [...modal.querySelectorAll(`ul.picker-chips[aria-label="${label}"] .picker-chip-text`)].map(textOf);
  assert.deepEqual(chips('Skip roles'), ['@Moderators']);
  assert.deepEqual(chips('Skip users'), ['Known Member']);
  const control = (label) => findNode(modal, n => n.localName === 'label' && textOf(n) === label).control;
  const roleOptions = [...control('Skip roles').options].map((o) => o.textContent);
  assert.deepEqual(roleOptions, ['Add a role…', '@Moderators', '@Helpers'], '@everyone is not offered');
  assert.equal(h.app.isDirty(), false);
  await chooseOption(control('Skip roles'), '@Helpers');
  assert.equal(h.app.isDirty(), true);
  const channels = control('Skip channels');
  assert.deepEqual([...channels.querySelectorAll('optgroup')].map((g) => g.label), ['Staff']);
  await chooseOption(channels, '#mod-chat');
  assert.deepEqual(chips('Skip channels'), ['#mod-chat']);
  // IDs the snapshot lacks, such as a thread, can still be added by ID.
  const channelId = findNode(modal, n => n.getAttribute?.('aria-label') === 'Add a channel by ID');
  channelId.value = ['<#9007199254740995>', 'https://discord.com/channels/987654321098765432/9007199254741000',
    ...Array(40).fill('9007199254741000')].join(', ');
  await fire(channelId, 'input');
  await fire(channelId, 'keydown', { key: 'Enter' });
  assert.deepEqual(chips('Skip channels'), ['#mod-chat', 'Channel 9007199254741000']);
  await fire(findNode(modal, n => n.localName === 'button' && n.getAttribute('aria-label') === 'Remove @Moderators'), 'click');
  const search = control('Skip users');
  search.value = 'sear'; await fire(search, 'input');
  await settleMemberSearch(h);
  assert.match(requests.at(-1).url, /\/members\?q=sear&limit=8&status=current$/);
  await fire(findNode(modal, n => n.localName === 'button' && textOf(n).startsWith('Searched Member')), 'click');
  assert.deepEqual(chips('Skip users'), ['Known Member', 'Searched Member']);
  await fire(findNode(modal, n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  assert.deepEqual(saved.whitelist_roles, ['9007199254740994']);
  assert.deepEqual(saved.whitelist_channels, ['9007199254740995', '9007199254741000']);
  assert.deepEqual(saved.whitelist_users, ['9007199254740997', '9007199254740998']);
  assert.deepEqual(saved.include_channels, []);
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

test('ID text typed before server names arrive is still saved or refused once names replace the boxes', async () => {
  let release;
  let saved;
  const h = harness(async (url, options) => {
    if (url.endsWith('/server-names')) return new Promise(resolve => { release = () => resolve(response(pickerNames)); });
    if (options.method === 'PUT') saved = JSON.parse(options.body).data;
    return response({ settings: {}, rules: [], commands: [], log_channels: [], badwords: [] });
  });
  h.app.state.config = { enrollment_id: 'page-membership', rules: [] };
  for (const [rule, honeypot] of [
    [pickerRule, false],
    [{ name: 'Live pattern', rule_id: 'custom:0123456789abcdef', effective: { name: 'Live pattern', enabled: true, dry_run: false, params: { kind: 'honeypot_role' }, actions: [{ at: 1, action: 'kick' }] } }, true],
  ]) {
    saved = undefined;
    const modal = await h.app.editRule(rule);
    await settle();
    const save = () => findNode(modal, n => n.localName === 'button' && n.textContent === 'Save');
    const typeInto = async (control, value) => { control.value = value; await fire(control, 'input'); };
    const labels = honeypot ? ['Honeypot role'] : ['Skip roles', 'Skip channels', 'Only check these channels'];
    const typed = { 'Honeypot role': '111', 'Skip roles': '111', 'Skip channels': '222', 'Only check these channels': '333' };
    for (const label of labels) await typeInto(pickerLabelled(modal, label), typed[label]);
    release(); await settle();
    // The select replaced the text box: the pending text moved to the ID box beside it.
    const roleBox = pickerByName(modal, 'Add a role by ID');
    assert.equal(roleBox.value, typed[labels[0]], `${labels[0]} keeps its pending text when names arrive`);
    assert.ok(roleBox.isConnected);
    await typeInto(roleBox, 'oops');
    await fire(save(), 'click');
    assert.equal(saved, undefined, 'an invalid leftover ID still blocks the save');
    await typeInto(roleBox, typed[labels[0]]);
    await fire(save(), 'click');
    if (honeypot) assert.equal(saved.params.role_id, '111');
    else {
      assert.deepEqual(saved.whitelist_roles, ['111']);
      assert.deepEqual(saved.whitelist_channels, ['222']);
      assert.deepEqual(saved.include_channels, ['333']);
    }
  }
});

test('member search results only select for the query they answer', async () => {
  const pending = new Map();
  let saved;
  const members = { alice: { user_id: '9007199254740998', display_name: 'Alice' }, bob: { user_id: '9007199254740999', display_name: 'Bob' } };
  const h = harness(async (url, options) => {
    if (url.endsWith('/server-names')) return response(pickerNames);
    const query = new URL(url, 'https://ui.example.test').searchParams.get('q');
    if (query) return new Promise(resolve => { pending.set(query, () => resolve(response({ members: [members[query.toLowerCase()]] }))); });
    if (options.method === 'PUT') saved = JSON.parse(options.body).data;
    return response({ settings: {}, rules: [], commands: [], log_channels: [], badwords: [] });
  });
  h.app.state.config = { enrollment_id: 'page-membership', rules: [] };
  const modal = await h.app.editRule(pickerRule);
  await settle();
  const search = pickerLabelled(modal, 'Skip users');
  const chips = () => [...modal.querySelectorAll('ul.picker-chips[aria-label="Skip users"] .picker-chip-text')].map(textOf);
  const results = () => modal.querySelector('ul.picker-results');
  const typeQuery = async (value) => { search.value = value; await fire(search, 'input'); await settleMemberSearch(h); };
  await typeQuery('Alice'); pending.get('Alice')(); await settle();
  assert.match(textOf(results()), /Alice/);
  await typeQuery('Bob');
  assert.ok(!results(), 'old rows are not selectable while the new query is pending');
  await fire(search, 'keydown', { key: 'Enter' });
  assert.deepEqual(chips(), [], 'Enter never adds the previous query\'s only result');
  assert.equal(search.value, 'Bob');
  // A response for text that was since discarded must not bring its rows back.
  await typeQuery('Alice');
  pending.get('Alice')(); await settle();
  assert.match(textOf(results()), /Alice/);
  await fire(findNode(results(), n => n.localName === 'button' && textOf(n).startsWith('Alice')), 'click');
  assert.deepEqual(chips(), ['Alice']);
  pending.get('Bob')(); await settle();
  assert.ok(!results(), 'a late response for a discarded query shows nothing');
  await typeQuery('Bob'); pending.get('Bob')(); await settle();
  await fire(search, 'keydown', { key: 'Enter' });
  assert.deepEqual(chips(), ['Alice', 'Bob']);
  await fire(findNode(modal, n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  assert.deepEqual(saved.whitelist_users, ['9007199254740998', '9007199254740999']);
});

test('picker chip removal stays locked while the rule saves', async () => {
  let acknowledge;
  const h = harness(async (url, options) => {
    if (url.endsWith('/server-names')) return response(pickerNames);
    if (options.method === 'PUT') return new Promise(resolve => { acknowledge = () => resolve(response({ ok: true })); });
    return response({ settings: {}, rules: [], commands: [], log_channels: [], badwords: [] });
  });
  h.app.state.config = { enrollment_id: 'page-membership', rules: [] };
  const modal = await h.app.editRule({ ...pickerRule, effective: { ...pickerRule.effective, whitelist_roles: ['9007199254740993'] } });
  await settle();
  const remove = () => findNode(modal, n => n.localName === 'button' && n.getAttribute('aria-label') === 'Remove @Moderators');
  assert.equal(remove().disabled, false);
  await fire(findNode(modal, n => n.localName === 'button' && n.textContent === 'Save'), 'click');
  try {
    assert.equal(h.app.isBusy(), true);
    assert.equal(remove().disabled, true, 'a chip cannot be removed while the old list is saving');
    await fire(remove(), 'click');
    assert.ok(remove(), 'the chip stays');
  } finally {
    acknowledge(); await settle();
  }
  assert.equal(h.app.isBusy(), false);
});

test('global rules take exception IDs without server name reads', async () => {
  const requests = [];
  let saved;
  const h = harness(async (url, options) => {
    requests.push(url);
    if (options.method === 'PUT') saved = JSON.parse(options.body).data;
    return response({ settings: {}, rules: [], commands: [], log_channels: [], badwords: [] });
  });
  h.app.state.guildId = '0';
  h.app.state.me.is_bot_owner = true;
  const modal = await h.app.editRule({ name: 'Mention spam', rule_id: 'mention_spam', effective: { enabled: true, dry_run: true, params: {}, actions: [{ at: 1, action: 'warn' }] } });
  assert.deepEqual(requests, []);
  assert.match(textOf(modal), /Global rules use IDs/);
  const users = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Skip users').control;
  users.value = '<@9007199254740997>, nope'; await fire(users, 'input'); await fire(users, 'keydown', { key: 'Enter' });
  assert.match(textOf(modal), /Enter IDs as digits, mentions or links/);
  users.value = '<@9007199254740997>'; await fire(users, 'input'); await fire(users, 'keydown', { key: 'Enter' });
  assert.equal(requests.length, 0, 'no member search for global rules');
  assert.equal(h.app.isDirty(), true);
  // Text left in an ID box is saved, or stops the save, never dropped silently.
  const roles = findNode(modal, n => n.localName === 'label' && textOf(n) === 'Skip roles').control;
  const save = findNode(modal, n => n.localName === 'button' && n.textContent === 'Save');
  roles.value = '111, oops'; await fire(roles, 'input');
  await fire(save, 'click');
  assert.equal(saved, undefined, 'an invalid leftover ID blocks the save');
  assert.match(h.toast().textContent, /Fix the ID fields/);
  roles.value = '111, <@&222>'; await fire(roles, 'input');
  await fire(save, 'click');
  assert.deepEqual(saved.whitelist_users, ['9007199254740997']);
  assert.deepEqual(saved.whitelist_roles, ['111', '222']);
});

test('changing only a rule action in the configuration dialog marks unsaved edits', async () => {
  const h = harness();
  const modal = await h.app.editRule({name: 'Mentions', rule_id: 'mention_spam', effective: {enabled: true, dry_run: true, params: {}, actions: [{at: 1, action: 'warn'}]}});
  assert.equal(h.app.isDirty(), false);
  await chooseOption(modal.querySelector('.escalation-step select'), 'Ban');
  assert.equal(modal.querySelector('.escalation-step select').value, 'ban');
  assert.equal(h.app.isDirty(), true);
});

test('activity-log events from the config payload render template and log-channel cards', async () => {
  const h = harness();
  h.app.state.config = {
    templates: [
      { event: 'voice_join', effective: '**:loud_sound: {user} joined voice**\n\n**Channel:** {channel}\n**Time:** `{time}`' },
      { event: 'member_role_update', effective: '**:label: {user} roles updated**\n\n**Added:** {added}\n**Removed:** {removed}' },
    ],
    log_channels: [
      { event: 'voice_join', effective: '0', guild_override: null, global: null, ignore: { users: [], channels: [] } },
      { event: 'thread_create', effective: '222', guild_override: '222', global: null, ignore: { users: ['42'], channels: [] } },
    ],
  };
  h.app.navigate('templates');
  await settle();
  const reference = h.document.querySelector('.reference-panel');
  assert.match(reference.textContent, /\{added\}/);
  assert.match(reference.textContent, /don't include message text/);
  const cards = [...h.document.querySelectorAll('.template-card')];
  assert.equal(cards.length, 2);
  assert.match(cards[0].textContent, /Voice join/);
  assert.match(cards[0].textContent, /voice_join/);
  assert.match(cards[0].querySelector('.log-embed-description').textContent, /Alice/);
  assert.match(cards[0].querySelector('.log-embed-description').textContent, /#general/);
  assert.match(cards[1].textContent, /Member role update/);
  assert.match(cards[1].querySelector('.log-embed-description').textContent, /@Member/);
  h.app.navigate('logchannels');
  await settle();
  const logs = [...h.document.querySelectorAll('.log-channel-card')];
  assert.equal(logs.length, 2);
  assert.match(logs[0].textContent, /Voice join/);
  assert.equal(logs[0].querySelector('input').value, '');
  assert.match(logs[1].textContent, /Thread create/);
  assert.equal(logs[1].querySelector('input').value, '222');
  assert.match(logs[1].querySelector('textarea').value, /^42$/);
});

test('server switcher shows each server icon or letter avatar, with the selected icon on the closed control', async () => {
  const { h, calls, trigger, list, options } = await switcherHarness(switcherGuilds);
  // The closed control shows the selected server's CDN icon (hash from /api/me) beside its name.
  const closedIcon = trigger().querySelector('img.server-icon');
  assert.ok(closedIcon, 'selected server icon on the closed control');
  assert.equal(closedIcon.getAttribute('src'), iconUrl(switcherGuilds[0]));
  assert.equal(closedIcon.getAttribute('alt'), '');
  assert.equal(trigger().querySelector('.server-picker-name').textContent, 'Alpha');
  const label = h.document.querySelector('label[for="guild-select"]');
  assert.equal(label.textContent, 'Your server');
  assert.equal(trigger().localName, 'button');
  assert.deepEqual(trigger().getAttribute('aria-labelledby').split(' ').map(id => h.document.getElementById(id).textContent), ['Your server', 'Alpha']);
  assert.equal(trigger().getAttribute('aria-haspopup'), 'listbox');
  assert.equal(trigger().getAttribute('aria-expanded'), 'false');
  assert.equal(list().hidden, true);
  assert.equal(options().length, 0);

  const before = calls.length;
  await fire(trigger(), 'click');
  assert.equal(trigger().getAttribute('aria-expanded'), 'true');
  assert.equal(list().hidden, false);
  assert.equal(list().getAttribute('role'), 'listbox');
  assert.equal(h.document.getElementById(list().getAttribute('aria-labelledby')).textContent, 'Your server');
  assert.equal(h.document.activeElement, list());
  assert.deepEqual(options().map(option => option.querySelector('.server-picker-name').textContent), switcherGuilds.map(guild => guild.name));
  assert.deepEqual(options().map(option => option.getAttribute('aria-selected')), ['true', 'false', 'false']);
  assert.equal(list().getAttribute('aria-activedescendant'), options()[0].id);
  assert.equal(options()[0].querySelector('img.server-icon').getAttribute('src'), iconUrl(switcherGuilds[0]));
  assert.equal(options()[1].querySelector('img'), null, 'a server without an icon hash has no image');
  assert.equal(options()[1].querySelector('.server-icon-letter').textContent, 'B');
  assert.equal(options()[2].querySelector('img.server-icon').getAttribute('src'), iconUrl(switcherGuilds[2]));
  // Long names keep the full name available while the visible text is truncated.
  const longName = options()[2].querySelector('.server-picker-name');
  assert.equal(longName.title, switcherGuilds[2].name);
  assert.equal(longName.textContent, switcherGuilds[2].name);
  assert.deepEqual(calls.slice(before), [], 'opening the switcher makes no API or Discord requests');

  await fire(h.document.body, 'mousedown');
  assert.equal(trigger().getAttribute('aria-expanded'), 'false', 'an outside click closes the list');
  assert.equal(h.app.state.guildId, switcherGuilds[0].id);
});

test('server switcher name truncation keeps open rows inside the list and reuses the compact select sizing', () => {
  const css = fs.readFileSync(new URL('../../frontend/style.css', import.meta.url), 'utf8');
  const rule = selector => css.match(new RegExp('^' + selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&') + '\\s*\\{([^}]*)\\}', 'm'))?.[1] ?? '';
  for (const declaration of [/min-width:\s*0/, /overflow:\s*hidden/, /text-overflow:\s*ellipsis/, /white-space:\s*nowrap/])
    assert.match(rule('.server-picker-name'), declaration);
  assert.match(rule('.server-icon'), /width:\s*1\.25rem/);
  assert.match(rule('.server-icon'), /border-radius:\s*50%/);
  assert.match(rule('.server-picker-trigger'), /width:\s*100%/);
  assert.match(rule('.server-picker-trigger'), /min-height:\s*var\(--compact-height\)/);
  assert.match(rule('.server-picker-list > li'), /flex-wrap:\s*nowrap/);
  assert.match(rule('.server-picker-list > li'), /(?:^|;)\s*min-width:\s*0/);
  for (const declaration of [/(?:^|;)\s*width:\s*100%/, /max-width:\s*100%/, /(?:^|;)\s*min-width:\s*0/, /display:\s*flex/])
    assert.match(rule('.server-picker-list [role=option]'), declaration);
  assert.match(rule('.server-icon'), /flex:\s*0 0 auto/);
  // The trigger reuses the shared compact control height token, not a new size scale.
  const source = fs.readFileSync(new URL('../../frontend/app.js', import.meta.url), 'utf8');
  assert.match(source, /className: "w-full server-picker-trigger"/);
});

test('server switcher keyboard moves the active option, selects with Enter and closes with Escape', async () => {
  const { h, calls, trigger, list, options, key } = await switcherHarness(switcherGuilds);
  const active = () => list().getAttribute('aria-activedescendant');
  await key(trigger(), 'ArrowDown');
  assert.equal(trigger().getAttribute('aria-expanded'), 'true');
  assert.equal(active(), options()[0].id);
  await key(list(), 'ArrowDown');
  assert.equal(active(), options()[1].id);
  assert.ok(options()[1].classList.contains('menu-focus'));
  await key(list(), 'ArrowDown');
  await key(list(), 'ArrowDown');
  assert.equal(active(), options()[2].id, 'ArrowDown stops at the last option');
  await key(list(), 'ArrowUp');
  assert.equal(active(), options()[1].id);
  await key(list(), 'Home');
  assert.equal(active(), options()[0].id);
  await key(list(), 'End');
  assert.equal(active(), options()[2].id);
  const before = calls.length;
  await key(list(), 'Escape');
  assert.equal(trigger().getAttribute('aria-expanded'), 'false');
  assert.equal(h.document.activeElement, trigger(), 'Escape returns focus to the trigger');
  assert.equal(h.app.state.guildId, switcherGuilds[0].id, 'Escape keeps the selection');
  assert.deepEqual(calls.slice(before), []);

  // Enter on the current server is a no-op.
  await key(trigger(), 'ArrowDown');
  await key(list(), 'Enter');
  assert.equal(trigger().getAttribute('aria-expanded'), 'false');
  assert.equal(h.app.state.guildId, switcherGuilds[0].id);
  assert.deepEqual(calls.slice(before), [], 'selecting the current server does not reload it');

  // Tab closes the list and returns focus to the trigger.
  await fire(trigger(), 'click');
  await key(list(), 'Tab');
  assert.equal(trigger().getAttribute('aria-expanded'), 'false');
  assert.equal(h.document.activeElement, trigger());

  await key(trigger(), 'ArrowUp');
  await key(list(), 'End');
  await key(list(), 'Enter');
  assert.equal(trigger().getAttribute('aria-expanded'), 'false');
  assert.equal(h.document.activeElement, trigger());
  assert.equal(h.app.state.guildId, switcherGuilds[2].id);
  assert.ok(calls.slice(before).includes(`POST /api/guilds/${switcherGuilds[2].id}/config`), 'the new server configuration loads');
  assert.equal(JSON.parse(h.storage.get(h.app.workspaceKey())).guildId, switcherGuilds[2].id);
  assert.equal(trigger().querySelector('img.server-icon').getAttribute('src'), iconUrl(switcherGuilds[2]));
  assert.equal(trigger().querySelector('.server-picker-name').title, switcherGuilds[2].name);

  // Space selects too.
  await fire(trigger(), 'click');
  assert.equal(active(), options()[2].id, 'the list opens on the selected server');
  await key(list(), 'ArrowUp');
  await key(list(), ' ');
  assert.equal(h.app.state.guildId, switcherGuilds[1].id);
  assert.equal(trigger().querySelector('img'), null);
  assert.equal(trigger().querySelector('.server-icon-letter').textContent, 'B');
});

test('server switcher selection runs the guarded switch and keeps drafts when leaving is cancelled', async () => {
  let allow = false;
  const { h, calls, trigger, options } = await switcherHarness(switcherGuilds, () => allow);
  h.app.state.config = { templates: [{event: 'member_join', effective: 'Welcome'}] };
  h.app.navigate('templates');
  await settle();
  const draft = h.document.querySelector('.template-card textarea');
  draft.value = 'Unsaved template';
  await fire(draft, 'input');
  const before = calls.length;
  await fire(trigger(), 'click');
  await fire(options()[1], 'click');
  assert.equal(h.app.state.guildId, switcherGuilds[0].id);
  assert.equal(trigger().querySelector('.server-picker-name').textContent, 'Alpha');
  assert.equal(draft.value, 'Unsaved template');
  assert.equal(h.app.isDirty(), true);
  assert.deepEqual(calls.slice(before), []);

  allow = true;
  await fire(trigger(), 'click');
  await fire(options()[1], 'click');
  assert.equal(h.app.state.guildId, switcherGuilds[1].id);
  assert.equal(h.app.isDirty(), false, 'switching discards the confirmed drafts');
  assert.equal(h.app.state.tab, 'analytics');
  assert.deepEqual(calls.slice(before), [
    `POST /api/guilds/${switcherGuilds[1].id}/config`,
    `POST /api/guilds/${switcherGuilds[1].id}/analytics?days=30`,
  ]);
});

test('rule exception name batches keep edits and discard the prior guild response', async () => {
  const saved = '9007199254740997';
  const draft = '9007199254740998';
  const pending = [];
  const { h, trigger, options } = await switcherHarness(switcherGuilds, () => true, (url, request) => {
    if (url.endsWith('/server-names')) return response(pickerNames);
    if (url.endsWith('/members/names')) {
      return new Promise(resolve => pending.push({ url, signal: request.signal, resolve }));
    }
  });
  const rule = { ...pickerRule, effective: { ...pickerRule.effective, whitelist_users: [saved] } };

  await h.app.editRule(rule);
  assert.equal(pending[0].url, `/api/guilds/${switcherGuilds[0].id}/members/names`);
  await fire(trigger(), 'click');
  await fire(options()[1], 'click');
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

test('server switcher with one server or none', async () => {
  const one = await switcherHarness([switcherGuilds[0]]);
  assert.equal(one.trigger().querySelector('img.server-icon').getAttribute('src'), iconUrl(switcherGuilds[0]));
  assert.equal(one.trigger().querySelector('.server-picker-name').textContent, 'Alpha');
  await fire(one.trigger(), 'click');
  assert.equal(one.options().length, 1);
  assert.equal(one.options()[0].getAttribute('aria-selected'), 'true');

  const none = await switcherHarness([]);
  assert.equal(none.trigger(), null);
  assert.equal(none.h.nodes.get('#guild-select-list'), null);
  assert.equal(none.options().length, 0);
});

test('server switcher falls back to the letter avatar when an icon fails to load', async () => {
  const { h, trigger, options } = await switcherHarness(switcherGuilds);
  await fire(trigger().querySelector('img.server-icon'), 'error');
  assert.equal(trigger().querySelector('img'), null);
  assert.equal(trigger().querySelector('.server-icon-letter').textContent, 'A');
  await fire(trigger(), 'click');
  await fire(options()[2].querySelector('img.server-icon'), 'error');
  assert.equal(options()[2].querySelector('img'), null);
  assert.equal(options()[2].querySelector('.server-icon-letter').textContent, 'C');
  assert.equal(h.app.state.guildId, switcherGuilds[0].id);
});

test('failed copy-source load reports the error and leaves copy unavailable', async () => {
  let writes = 0;
  const { app, elements, toast } = harness(async (url, opts) => {
    if (url.endsWith('/copy')) writes++;
    throw new Error('Source unavailable');
  });
  app.state.config = { enrollment_id: 'destination', settings: { prefix: '!', bot_name: '' }, settings_override: {}, global_settings: { prefix: '!' } };
  app.state.tab = 'settings';
  app.tabSettings();
  const source = elements.find(n => n.localName === 'select' && Array.from(n.options).some(option => option.textContent === 'Select a source server'));
  await chooseOption(source, 'Second');
  assert.match(toast().textContent, /Source unavailable/);
  const copy = elements.find(n => n.localName === 'button' && n.textContent === 'Copy');
  assert.equal(copy.disabled, false);
  await fire(copy, 'click', {});
  assert.equal(writes, 0);
  assert.match(toast().textContent, /Select a source server/);
});
