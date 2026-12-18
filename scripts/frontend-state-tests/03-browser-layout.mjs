import {
  browserAnalytics,
  findNode,
  fire,
  harness,
  launchFirefox,
  response,
  seedTheme,
  serveBuiltApp,
  test,
  textOf,
  withBuiltFirefox,
} from '../frontend-state-harness.mjs';
import assert from '../frontend-test-assert.mjs';
import {
  ANALYTICS_CONFIG,
  CASE_ID,
  caseNames,
  caseRecord,
  platformMembersPath,
  platformSnapshot,
  resourceSnapshot,
  usageDatabase,
  usageOverview,
} from './shared.mjs';

test('browser Back and Forward restore workspace pages, servers and case links', { timeout: 90000 }, async t => {
  const guilds = [
    { id: '200000000000000002', name: 'First server' },
    { id: '200000000000000003', name: 'Second server' },
  ];
  const session = await withBuiltFirefox(t, () => serveBuiltApp(() => false, guilds, {}, (url, json, res) => {
    if (url.pathname === '/before-workspace') {
      res.writeHead(200, { 'content-type': 'text/html' });
      res.end('<title>Before workspace</title>');
    } else if (url.pathname.endsWith('/config')) {
      json({ enrollment_id: 'e1', settings: { prefix: '!' }, global_settings: { prefix: '!' },
        rules: [], commands: [], log_channels: [], badwords: [] });
    } else if (url.pathname.endsWith('/cases')) {
      json({ cases: [CASE_ID], summaries: { [CASE_ID]: caseRecord() } });
    } else if (url.pathname.endsWith(`/cases/${CASE_ID}`)) {
      json({ case: caseRecord(), names: caseNames });
    } else {
      return false;
    }
    return true;
  }));
  if (!session) return;
  const { browser, origin } = session;
  const open = url => browser.send('browsingContext.navigate', { context: browser.context, url, wait: 'complete' });
  const read = async expression => {
    const result = await browser.send('script.evaluate', {
      target: { context: browser.context }, awaitPromise: true, expression,
    });
    assert.equal(result.type, 'success', result.exceptionDetails?.text);
    return result.result.value;
  };
  const wait = async (expression, message) => assert.equal(await read(`(async () => {
    for (let frame = 0; frame < 180; frame++) {
      if (${expression}) return true;
      await new Promise(resolve => requestAnimationFrame(resolve));
    }
    return false;
  })()`), true, message);
  const node = selector => `document.querySelector(${JSON.stringify(selector)})`;
  const click = async selector => {
    await wait(node(selector), `expected ${selector}`);
    await read(`${node(selector)}.click()`);
  };
  const page = hub => `${node(`[data-hub="${hub}"]`)}?.getAttribute('aria-current')`;
  const tab = name => `${node(`[data-tab="${name}"]`)}?.getAttribute('aria-current') === 'page'`;
  const dialog = node('.case-view');
  const search = node('#content input[type="search"]');
  const query = name => `new URLSearchParams(location.search).get(${JSON.stringify(name)})`;

  await open(`${origin}/before-workspace`);
  await open(`${origin}/`);
  await wait(`${page('command')} && Boolean(${node('#content')})`, 'workspace mounts before skip link focus');
  await click('.skip-link');
  assert.equal(await read('document.activeElement.id'), 'content', 'the skip link focuses the workspace');
  assert.equal(await read('location.hash'), '', 'the skip link does not push a fragment-only history entry');
  await click('[data-hub="analytics"]');
  await browser.send('browsingContext.traverseHistory', { context: browser.context, delta: -1 });
  await wait(`${page('command')} && location.pathname === '/'`, 'Back after changing pages must return to the first workspace page');
  await read('history.forward()');
  await wait(page('analytics'), 'Forward must restore Analytics');

  await click('[data-hub="records"]');
  await click('[data-tab="cases"]');
  await wait(search, 'Cases loads list filters');
  const size = '[...document.querySelectorAll("#content label")].find(label => label.firstChild?.textContent === "Rows per page")?.control';
  await wait(`(${size})?.value === '50'`, 'the first server starts at 50 rows');
  await click('[aria-label="Second server"]');
  await wait(`${query('guild')} === '${guilds[1].id}' && (${size})?.value === '50'`, 'the second server starts at the default');
  await read(`const select = ${size}; select.value = '100'; select.dispatchEvent(new Event('change', { bubbles: true }));`);
  await wait(`${query('page_size')} === '100'`, 'changing the second server size updates the URL');
  await read('history.back()');
  await wait(`${query('guild')} === '${guilds[0].id}' && (${size})?.value === '50'`, 'Back restores the first server size');
  await read('history.forward()');
  await wait(`${query('guild')} === '${guilds[1].id}' && (${size})?.value === '100'`, 'Forward restores the second server size');
  await read('history.back()');
  await wait(`${query('guild')} === '${guilds[0].id}' && (${size})?.value === '50'`, 'the first server keeps 50 rows');
  await read(`Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(${search}, 'lookup');
    ${search}.dispatchEvent(new Event('input', { bubbles: true }))`);
  await wait(`${query('q')} === 'lookup'`, 'the Cases filter updates the current URL');
  await click(`[aria-label="Open case ${CASE_ID}"]`);
  const caseQuery = `${query('case')} === '${CASE_ID}'`;
  await wait(`${dialog} && ${caseQuery}`, 'the opened case has its own URL');
  await read('history.back()');
  await wait(`${tab('cases')} && !${dialog} && ${search}?.value === 'lookup'`, 'Back closes the case and restores the Cases filter');
  await read('history.forward()');
  await wait(`${dialog} && ${caseQuery}`, 'Forward reopens the case');

  const caseUrl = await read('location.href');
  await click('[aria-label="Close case"]');
  await wait(`!${dialog} && !${query('case')}`, 'Close removes the case from the list URL');
  await read('history.back()');
  await wait(`${dialog} && ${caseQuery}`, 'Back from the list reopens the explicitly closed case');
  await read('history.forward()');
  await wait(`!${dialog} && !${query('case')}`, 'Forward returns to the list after an explicit Close');
  await click('[aria-label="Second server"]');
  const secondGuildQuery = `${query('guild')} === '${guilds[1].id}'`;
  await wait(`${secondGuildQuery} && ${search}?.value === ''`, 'the new server has its own Cases view');
  await read('history.back()');
  await wait(`${query('guild')} === '${guilds[0].id}' && ${search}?.value === 'lookup'`, 'Back restores the previous server and its filter');
  await read('history.forward()');
  await wait(secondGuildQuery, 'Forward restores the second server');

  await click('[data-hub="config"]');
  await click('[data-tab="settings"]');
  const settingsUrl = await read('location.href');
  const setting = node('#content input[type="text"]');
  await wait(setting, 'Settings has an editable field');
  await read(`window.nativeConfirmCalled = false;
    window.confirm = () => { window.nativeConfirmCalled = true; return false; };
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(${setting}, 'unsaved');
    ${setting}.dispatchEvent(new Event('input', { bubbles: true }))`);
  await wait(`${node('#workspace-status')}.textContent === 'Unsaved changes'`, 'editing creates a draft');
  await read('history.back()');
  await wait(`Boolean(${node('[data-confirm-dialog]')})`, 'Back opens the in-app confirmation modal');
  assert.equal(await read('window.nativeConfirmCalled'), false, 'native window.confirm must never be called');
  await click('[data-confirm-cancel]');
  await wait(`!${node('[data-confirm-dialog]')} && location.href === ${JSON.stringify(settingsUrl)}`, 'declining Back restores the current history entry');
  assert.equal(await read(`${setting}.value`), 'unsaved');
  // Back -> Forward while prompt is pending -> Keep editing must release the guard so subsequent tab clicks work.
  await read('history.back()');
  await wait(`Boolean(${node('[data-confirm-dialog]')})`, 'Back opens confirmation before Forward');
  await read('history.forward()');
  await wait(`location.href === ${JSON.stringify(settingsUrl)} && Boolean(${node('[data-confirm-dialog]')})`, 'Forward returns to Settings while confirmation remains open');
  await click('[data-confirm-cancel]');
  await wait(`!${node('[data-confirm-dialog]')} && location.href === ${JSON.stringify(settingsUrl)}`, 'Keep editing after Forward keeps Settings without stalling');
  assert.equal(await read(`${setting}.value`), 'unsaved');
  await click('[data-hub="records"]');
  await wait(`Boolean(${node('[data-confirm-dialog]')})`, 'next hub click after Back->Forward->Keep editing still opens its own discard prompt');
  await click('[data-confirm-cancel]');
  await wait(`!${node('[data-confirm-dialog]')}`, 'canceling the follow-up navigation prompt closes cleanly');
  await read('history.back()');
  await wait(`Boolean(${node('[data-confirm-dialog]')})`, 'second Back opens the in-app confirmation modal');
  await click('[data-confirm-accept]');
  await wait(`!${node('[data-confirm-dialog]')} && ${page('config')} && !(${tab('settings')})`, 'accepting Back leaves Settings');
  await read('history.forward()');
  await wait(`${tab('settings')} && ${setting} && ${setting}.value !== 'unsaved'`, 'Forward returns to Settings with the draft discarded');

  await open(caseUrl);
  await wait(`${dialog} && ${caseQuery} && ${search}.value === 'lookup'`, 'a copied case URL overrides the last saved settings page');
  await browser.send('browsingContext.reload', { context: browser.context, wait: 'complete' });
  await wait(`${dialog} && ${caseQuery}`, 'refresh reopens the case');
  await open(`${origin}/before-workspace`);
  await open(settingsUrl);
  await wait(`${tab('settings')} && ${secondGuildQuery}`, 'a non-list URL restores its page and server');
  await browser.send('browsingContext.traverseHistory', { context: browser.context, delta: -1 });
  await wait("location.pathname === '/before-workspace'", 'Back can leave the workspace from its first entry');
});

test('a fragment-only preview stays read-only on the round trip through Administration', { timeout: 60000 }, async t => {
  const preview = 'fixture-preview';
  const calls = [];
  const session = await withBuiltFirefox(t, () => serveBuiltApp(() => false, undefined, {}, (url, json, _res, req) => {
    if (url.pathname !== '/api/me' && url.pathname !== '/api/updates') return false;
    const token = req.headers['x-jmodguard-preview'];
    const previewActive = token === preview;
    calls.push([url.pathname, token]);
    if (url.pathname === '/api/updates') {
      if (previewActive) json({ error: 'preview is read-only' }, 403);
      else json({ components: [] });
    } else {
      json({
        user: { id: '42' }, guilds: [{ id: '10', name: 'Guild', access: previewActive ? 'dashboard' : 'manage' }],
        is_bot_owner: !previewActive, preview: previewActive ? { profile: 'moderator', guild_id: '10' } : null,
      });
    }
    return true;
  }));
  if (!session) return;
  const { browser, origin } = session;
  await browser.send('script.addPreloadScript', {
    functionDeclaration: '() => Object.defineProperty(window, "sessionStorage", { get() { throw new Error("storage disabled"); } })',
  });
  const open = url => browser.send('browsingContext.navigate', { context: browser.context, url, wait: 'complete' });
  const read = async (selector, resultExpression) => {
    const { result } = await browser.send('script.evaluate', {
      target: { context: browser.context }, awaitPromise: true, expression: `(async () => {
        for (let i = 0; i < 100; i++) {
          const element = document.querySelector(${JSON.stringify(selector)});
          if (element) return ${resultExpression};
          await new Promise(resolve => setTimeout(resolve, 50));
        }
        return null;
      })()`,
    });
    return result.value;
  };
  const dashboardHubs = 'command,analytics,records';
  const hubs = () => read('#hub-nav', '[...element.querySelectorAll("[data-hub]")].map(hub => hub.dataset.hub).join(",")');
  await open(`${origin}/#preview=${preview}`);
  assert.equal(await hubs(), dashboardHubs);
  await open(`${origin}/administration/index.html#preview=${preview}`);
  const back = await read('#content section a', 'element.href');
  assert.ok(back, 'the denied Administration page offers a workspace link');
  await open(back);
  assert.equal(await hubs(), dashboardHubs, 'return opens the same Dashboard-level navigation');
  assert.ok(await read('#preview-banner', 'element.textContent'));
  assert.equal(await read('#workspace-status', 'element.textContent'), 'Preview — changes disabled');
  assert.deepEqual(calls, [['/api/me', preview], ['/api/updates', preview], ['/api/me', preview]]);
});

// Scrolls a tall workspace page, then records where the pinned navigation and rail render.
const workspaceNavigationLayoutProbe = `(async () => {
  const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  const element = async selector => {
    for (let i = 0; i < 200; i++) {
      const match = document.querySelector(selector);
      if (match) return match;
      await new Promise(resolve => setTimeout(resolve, 50));
    }
    throw new Error('Missing ' + selector);
  };
  await element('#logout-btn');
  const preview = Boolean(document.querySelector('.preview-banner'));
  const hub = await element(preview ? '#hub-nav [data-hub="records"]' : '#hub-nav [data-hub="config"]');
  hub.click();
  await element('.sf-sub-bar');
  if (!preview) (await element('.sf-workbench')).style.minHeight = '1800px';
  const content = document.querySelector('#content');
  content.style.minHeight = '3000px';
  await frame();
  const box = selector => {
    const element = document.querySelector(selector);
    if (!element) return null;
    const { top, bottom } = element.getBoundingClientRect();
    return { top, bottom };
  };
  const initial = { rail: box('.sidebar'), header: box('.sf-hub-bar'), subBar: box('.sf-sub-bar'), content: box('#content') };
  if (innerWidth <= 720) {
    const footer = [...document.querySelectorAll('.sf-rail-bottom :is(a, button, select)')];
    const footerInView = () => footer.length > 0 && footer.every(control => {
      const { left, right, width } = control.getBoundingClientRect();
      return width >= 24 && left >= 0 && right <= document.documentElement.clientWidth + 0.5;
    });
    initial.footerVisible = footerInView();
    const servers = document.querySelector('.sf-rail-guilds');
    servers.scrollLeft = servers.scrollWidth;
    await frame();
    const last = servers.lastElementChild.getBoundingClientRect();
    const strip = servers.getBoundingClientRect();
    initial.lastServerVisible = servers.scrollLeft > 0 && last.left >= strip.left - 0.5 && last.right <= strip.right + 0.5;
    initial.footerAfterScroll = footerInView();
  }
  scrollTo(0, 1200);
  await frame();
  const sidebar = document.querySelector('.sidebar');
  const railGuildTops = [...document.querySelectorAll('.sf-rail-guilds .sf-srv-btn')].map(el => Math.round(el.getBoundingClientRect().top));
  const result = { viewport: innerHeight, scrollY, position: getComputedStyle(sidebar).position,
    initial, ribbon: box('.sf-ribbon'), sidebar: box('.sidebar'), banner: box('.preview-banner'),
    header: box('.sf-hub-bar'), subBar: box('.sf-sub-bar'), inspector: box('.sf-wb-inspector'),
    railGuildDir: getComputedStyle(document.querySelector('.sf-rail-guilds')).flexDirection,
    railGuildRows: new Set(railGuildTops).size };
  sidebar.scrollTop = sidebar.scrollHeight;
  await frame();
  result.account = box('#server-rail #logout-btn');
  if (!preview && innerHeight >= 480) {
    const picker = await element('#guild-select');
    picker.click();
    const list = await element('#guild-select-list');
    await frame();
    const listRect = list.getBoundingClientRect();
    result.picker = box('#guild-select-list');
    result.pickerOnTop = list.contains(document.elementFromPoint(listRect.left + 10, listRect.top + 10));
    list.dispatchEvent(new KeyboardEvent('keydown', { key: 'End', bubbles: true }));
    await frame();
    const last = list.lastElementChild.querySelector('[role="option"]').getBoundingClientRect();
    result.pickerLastVisible = last.top >= listRect.top - 0.5 && last.bottom <= listRect.bottom + 0.5;
    result.pickerPageScroll = scrollY;
    list.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    await frame();

    const add = await element('.automod-rules .page-header-actions button');
    add.click();
    const dialog = await element('[role="dialog"]');
    await frame();
    result.dialogLabel = dialog.getAttribute('aria-label');
    result.dialogOnTop = ['.sf-ribbon', '.sf-hub-bar', '.sf-sub-bar'].every(selector => {
      const { left, width, top, height } = document.querySelector(selector).getBoundingClientRect();
      const hit = document.elementFromPoint(left + width / 2, top + height / 2);
      return hit?.closest('.mantine-Modal-root');
    });
    dialog.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    await frame();
  }

  document.querySelector('.skip-link').click();
  await frame();
  result.skipTarget = box('#content').top;
  const heading = document.createElement('h2');
  heading.id = 'navigation-layout-heading';
  heading.style.marginTop = '1000px';
  heading.textContent = 'More settings';
  content.append(heading);
  const link = document.createElement('a');
  link.href = '#' + heading.id;
  link.click();
  await frame();
  result.heading = box('#navigation-layout-heading');
  return JSON.stringify(result);
})()`;

test('workspace navigation and desktop rail stay in view while a tall page scrolls', { timeout: 180000 }, async t => {
  let preview = false;
  const guilds = Array.from({ length: 12 }, (_, i) => ({ id: `2000000000000000${String(i + 10)}`, name: `Guild ${i + 1}` }));
  const session = await withBuiltFirefox(t, () => serveBuiltApp(() => preview, guilds, {}, (url, json) => {
    if (!url.pathname.endsWith('/config')) return false;
    json({
      ...ANALYTICS_CONFIG,
      rules: [{ rule_id: 'spam', name: 'Spam filter', effective: { enabled: true, dry_run: true, params: {}, actions: [] } }],
    });
    return true;
  }));
  if (!session) return;
  const { server, browser } = session;
  const within = (box, top, bottom, label) =>
    assert.ok(box && box.top >= top - 0.5 && box.bottom <= bottom + 0.5, `${label} ${JSON.stringify(box)} outside ${top}-${bottom}`);

  for (const [width, height, previewMode] of [
    [1280, 713, false], [1280, 480, false], [1280, 713, true], [1280, 480, true],
    [1280, 300, false], [1280, 300, true], [700, 713, false],
    [390, 713, false], [390, 713, true],
    [390, 480, false], [390, 480, true],
  ]) {
    preview = previewMode;
    const name = `${width}x${height}${previewMode ? ' preview' : ''}`;
    await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width, height } });
    await browser.send('browsingContext.navigate', { context: browser.context, url: `http://127.0.0.1:${server.address().port}/?layout=${width}-${height}-${previewMode}`, wait: 'complete' });
    const evaluation = await browser.send('script.evaluate', { expression: workspaceNavigationLayoutProbe, target: { context: browser.context }, awaitPromise: true });
    assert.equal(evaluation.type, 'success', `${name}: ${evaluation.exceptionDetails?.text}`);
    const layout = JSON.parse(evaluation.result.value);
    assert.ok(layout.scrollY >= 1100, `${name}: the workspace page must scroll (got ${layout.scrollY})`);
    const bannerBottom = layout.banner?.bottom ?? 0;
    if (layout.banner) assert.equal(layout.banner.top, 0, `${name}: the preview banner stays at the top`);
    within(layout.ribbon, bannerBottom, layout.viewport, `${name}: telemetry ribbon below banner`);
    within(layout.header, layout.ribbon.bottom, layout.viewport, `${name}: hub bar below ribbon`);
    within(layout.subBar, layout.header.bottom, layout.viewport, `${name}: tabs below hub bar`);
    assert.ok(layout.initial.content.top >= layout.initial.subBar.bottom - 0.5, `${name}: initial content follows the navigation`);
    assert.ok(layout.skipTarget >= layout.subBar.bottom - 0.5, `${name}: skip link exposes the start of the content`);
    within(layout.heading, layout.subBar.bottom, layout.viewport, `${name}: in-page jump exposes the heading`);
    if (!previewMode && width >= 961) {
      assert.ok(layout.inspector && layout.inspector.top >= layout.subBar.bottom, `${name}: inspector starts below the tabs`);
    }
    if (!previewMode && height >= 480) {
      within(layout.picker, layout.ribbon.bottom, layout.viewport, `${name}: picker opens within the viewport`);
      assert.equal(layout.pickerOnTop, true, `${name}: picker options are pointer-accessible`);
      assert.equal(layout.pickerLastVisible, true, `${name}: the keyboard can scroll to the last option`);
      assert.equal(layout.pickerPageScroll, layout.scrollY, `${name}: navigating the picker leaves the page where it was`);
      assert.equal(layout.dialogLabel, 'Configuration editor');
      assert.equal(layout.dialogOnTop, true, `${name}: dialog blocks interaction with the navigation`);
    }
    if (width <= 720) {
      assert.ok(layout.initial.rail.bottom <= layout.initial.header.top + 0.5, `${name}: mobile rail is above the header at page start`);
      assert.equal(layout.position, 'static', `${name}: the stacked layout keeps a static rail`);
      assert.equal(layout.railGuildDir, 'row', `${name}: mobile server rail stays horizontal`);
      assert.equal(layout.railGuildRows, 1, `${name}: all 12 mobile server icons stay in one row`);
      assert.equal(layout.initial.footerVisible, true, `${name}: rail actions fit without scrolling sideways`);
      assert.equal(layout.initial.lastServerVisible, true, `${name}: the server strip reaches its last icon`);
      assert.equal(layout.initial.footerAfterScroll, true, `${name}: server scrolling leaves the rail actions visible`);
      continue;
    }
    assert.equal(layout.position, 'sticky', name);
    const railTop = layout.ribbon.bottom;
    within(layout.sidebar, railTop - 1, layout.viewport, `${name}: server rail below ribbon and inside viewport`);
    within(layout.account, railTop - 1, layout.viewport, `${name}: sign out reachable at end of rail`);
  }
});

const ROOT_UI_SCALE = 1.0625;

test('server rail enlarges icons, toggles via keyboard, persists across reload, and expands cleanly on desktop and mobile', { timeout: 180000 }, async t => {
  const guilds = [
    { id: '200000000000000010', name: 'Operations Command', enrollment_status: 'set_up' },
    { id: '200000000000000011', name: 'Super Long Community Server Name Designed To Test Wrapping Without Overflow East', enrollment_status: 'pending' },
    { id: '200000000000000012', name: 'Super Long Community Server Name Designed To Test Wrapping Without Overflow West', enrollment_status: 'set_up' },
    ...Array.from({ length: 8 }, (_, i) => ({
      id: `2000000000000000${String(i + 13)}`,
      name: `Guild ${i + 4}`,
      enrollment_status: i % 2 === 0 ? 'set_up' : 'pending',
    })),
    { id: '200000000000000021', name: 'Guild 12' }, // One line without an enrollment status.
  ];
  const session = await withBuiltFirefox(t, () => serveBuiltApp(() => false, guilds, {}, (url, json) => {
    if (!url.pathname.endsWith('/config')) return false;
    json({
      ...ANALYTICS_CONFIG,
      rules: [{ rule_id: 'spam', name: 'Spam filter', effective: { enabled: true, dry_run: false, params: {}, actions: [] } }],
    });
    return true;
  }));
  if (!session) return;
  const { server, browser } = session;
  const evalJson = async expression => {
    const res = await browser.send('script.evaluate', { expression, target: { context: browser.context }, awaitPromise: true });
    assert.equal(res.type, 'success', res.exceptionDetails?.text);
    return JSON.parse(res.result.value);
  };
  const pressKey = key => browser.send('input.performActions', {
    context: browser.context,
    actions: [{ type: 'key', id: 'kbd', actions: [{ type: 'keyDown', value: key }, { type: 'keyUp', value: key }] }],
  });
  const waitReady = `(async () => {
    const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    for (let i = 0; i < 200; i++) {
      if (document.querySelector('[data-rail-toggle]') && document.querySelector('#guild-select')) break;
      await new Promise(resolve => setTimeout(resolve, 50));
    }
    await frame();
    return JSON.stringify({ ready: true });
  })()`;
  const measureRail = `(async () => {
    const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    await frame();
    const rail = document.querySelector('#server-rail');
    const toggle = document.querySelector('[data-rail-toggle]');
    const guildsEl = document.querySelector('.sf-rail-guilds');
    const buttons = [...document.querySelectorAll('.sf-rail-guilds .sf-srv-btn')];
    const iconRect = buttons[0].querySelector('.server-icon').getBoundingClientRect();
    const pickerIconRect = document.querySelector('#guild-select .server-icon').getBoundingClientRect();
    const railRect = rail.getBoundingClientRect();
    const headerRect = document.querySelector('.sf-hub-bar').getBoundingClientRect();
    const ribbonRect = document.querySelector('.sf-ribbon').getBoundingClientRect();
    const longName = buttons[1].querySelector('.sf-srv-name');
    const appearance = rail.querySelector('select[aria-label="Appearance"]');
    const account = rail.querySelector('#logout-btn');
    const tops = buttons.map(b => Math.round(b.getBoundingClientRect().top));
    return JSON.stringify({
      expanded: rail.classList.contains('sf-rail-expanded'),
      ariaExpanded: toggle.getAttribute('aria-expanded'),
      position: getComputedStyle(rail).position,
      railWidth: railRect.width,
      rootFont: parseFloat(getComputedStyle(document.documentElement).fontSize),
      rowHeights: buttons.map(b => b.getBoundingClientRect().height),
      pinned: rail.querySelector('.sf-rail-head [aria-pressed]')?.getAttribute('aria-pressed'),
      railBottom: railRect.bottom,
      headerTop: headerRect.top,
      ribbonBottom: ribbonRect.bottom,
      railIconWidth: iconRect.width,
      railIconHeight: iconRect.height,
      pickerIconWidth: pickerIconRect.width,
      guildDir: getComputedStyle(guildsEl).flexDirection,
      guildRows: new Set(tops).size,
      guildsHeight: guildsEl.getBoundingClientRect().height,
      guildsScrollHeight: guildsEl.scrollHeight,
      firstName: buttons[0].querySelector('.sf-srv-name')?.textContent ?? null,
      firstStatus: buttons[0].querySelector('.sf-srv-status')?.textContent ?? null,
      readyDot: buttons[0].querySelector('.sf-srv-dot')?.getBoundingClientRect().width,
      secondStatus: buttons[1].querySelector('.sf-srv-status')?.textContent ?? null,
      signOutColor: getComputedStyle(account.querySelector('.sf-srv-status')).color,
      accountColor: getComputedStyle(account).color,
      longTruncated: longName ? longName.scrollWidth > longName.clientWidth : false,
      themeWidth: appearance.getBoundingClientRect().width,
      pageOverflowX: document.documentElement.scrollWidth > window.innerWidth,
      stored: localStorage.getItem('jmodguard.railExpanded'),
    });
  })()`;

  // Desktop: collapsed enlarged icons, keyboard Enter expand, truncation, persistence across reload, sticky scroll.
  await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width: 1280, height: 800 } });
  await browser.send('browsingContext.navigate', { context: browser.context, url: `http://127.0.0.1:${server.address().port}/`, wait: 'complete' });
  await evalJson(waitReady);
  const desktopCollapsed = await evalJson(measureRail);
  assert.equal(desktopCollapsed.expanded, false);
  assert.equal(desktopCollapsed.ariaExpanded, 'false');
  assert.ok(desktopCollapsed.railIconWidth >= 32 * ROOT_UI_SCALE - 1 && desktopCollapsed.railIconHeight >= 32 * ROOT_UI_SCALE - 1, `expected scaled 2rem rail icon, got ${desktopCollapsed.railIconWidth}x${desktopCollapsed.railIconHeight}`);
  assert.ok(desktopCollapsed.pickerIconWidth <= 20 * ROOT_UI_SCALE + 1, `picker icon stays compact (got ${desktopCollapsed.pickerIconWidth})`);
  assert.equal(desktopCollapsed.firstName, null);
  assert.equal(desktopCollapsed.pageOverflowX, false);

  await evalJson(`(() => { document.querySelector('[data-rail-toggle]').focus(); return JSON.stringify({ focused: document.activeElement?.matches('[data-rail-toggle]') }); })()`);
  await pressKey('\uE007');
  const desktopExpanded = await evalJson(measureRail);
  assert.equal(desktopExpanded.expanded, true, 'Enter on focused rail toggle expands rail');
  assert.equal(desktopExpanded.ariaExpanded, 'true');
  assert.ok(desktopExpanded.railWidth >= desktopCollapsed.railWidth + 120, `expanded rail widens (${desktopCollapsed.railWidth} -> ${desktopExpanded.railWidth})`);
  assert.ok(desktopExpanded.railWidth <= 13 * 16 * ROOT_UI_SCALE, 'expanded rail fits in 13rem');
  for (const [i, height] of desktopExpanded.rowHeights.entries()) {
    assert.ok(height >= 2.375 * desktopExpanded.rootFont, `server row ${i + 1} must be at least 2.375rem tall (got ${height}px)`);
    assert.ok(height < desktopCollapsed.rowHeights[i], 'expanded server rows stay shorter than collapsed buttons');
  }
  assert.equal(desktopExpanded.firstName, 'Operations Command');
  assert.equal(desktopExpanded.firstStatus, null);
  assert.ok(desktopExpanded.readyDot > 0);
  assert.equal(desktopExpanded.secondStatus, 'Pending');
  assert.equal(desktopExpanded.signOutColor, desktopExpanded.accountColor, 'Sign out keeps the account color');
  assert.equal(desktopExpanded.longTruncated, true, 'long server name truncates cleanly inside expanded rail');
  assert.ok(desktopExpanded.themeWidth >= 24 && desktopExpanded.themeWidth <= 48, 'theme switcher stays compact when expanded');
  assert.equal(desktopExpanded.stored, 'true');
  assert.equal(desktopExpanded.pageOverflowX, false);

  // Real browser reload preserves expanded rail.
  await browser.send('browsingContext.reload', { context: browser.context, wait: 'complete' });
  await evalJson(waitReady);
  const desktopReloaded = await evalJson(measureRail);
  assert.equal(desktopReloaded.expanded, true, 'expanded rail persists across reload');
  assert.equal(desktopReloaded.firstName, 'Operations Command');

  // Mobile (390x713): expanded state renders bounded vertical list above sticky header without clipping or horizontal overflow, and Space collapses back to 1-row icon rail.
  await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width: 390, height: 713 } });
  const mobileExpanded = await evalJson(measureRail);
  assert.equal(mobileExpanded.expanded, true);
  assert.equal(mobileExpanded.position, 'static', 'mobile expanded rail stays in normal flow above sticky header');
  assert.equal(mobileExpanded.guildDir, 'column', 'mobile expanded rail switches to vertical list');
  assert.ok(mobileExpanded.guildRows > 1, 'mobile expanded list stacks server rows vertically');
  assert.ok(mobileExpanded.railBottom <= mobileExpanded.headerTop + 0.5, 'mobile expanded rail does not cover sticky header');
  assert.ok(mobileExpanded.guildsHeight <= 325, `mobile expanded server list height stays bounded (got ${mobileExpanded.guildsHeight})`);
  assert.ok(mobileExpanded.guildsScrollHeight > mobileExpanded.guildsHeight, '12 guilds scroll internally inside bounded mobile list');
  const mobileListScroll = await evalJson(`(async () => {
    const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    const guildsEl = document.querySelector('.sf-rail-guilds');
    const buttons = [...guildsEl.querySelectorAll('.sf-srv-btn')];
    const last = buttons[buttons.length - 1];
    const overflowY = getComputedStyle(guildsEl).overflowY;
    guildsEl.scrollTop = guildsEl.scrollHeight;
    await frame();
    const listRect = guildsEl.getBoundingClientRect();
    const lastRect = last.getBoundingClientRect();
    guildsEl.scrollTop = 0;
    await frame();
    return JSON.stringify({
      overflowY,
      scrollTop: guildsEl.scrollTop === 0,
      lastVisible: lastRect.top >= listRect.top - 1 && lastRect.bottom <= listRect.bottom + 1,
      scrolledPastZero: lastRect.top < listRect.bottom && guildsEl.scrollHeight > guildsEl.clientHeight,
    });
  })()`);
  assert.ok(mobileListScroll.overflowY === 'auto' || mobileListScroll.overflowY === 'scroll', `mobile expanded list must be scrollable (got overflow-y: ${mobileListScroll.overflowY})`);
  assert.equal(mobileListScroll.lastVisible, true, 'scrolling expanded mobile list reaches the last server row');
  assert.equal(mobileExpanded.longTruncated, false, 'mobile expanded server names wrap instead of clipping distinguishing suffixes');
  assert.equal(mobileExpanded.pageOverflowX, false, 'mobile expanded rail causes no horizontal overflow');

  await evalJson(`(() => { document.querySelector('.sf-rail-head [aria-pressed]').focus(); return JSON.stringify(true); })()`);
  await pressKey(' ');
  const unpinned = await evalJson(measureRail);
  assert.equal(unpinned.expanded, true, 'Space unpins without collapsing the rail');
  assert.equal(unpinned.pinned, 'false');
  await pressKey('\uE007');
  assert.equal((await evalJson(measureRail)).pinned, 'true', 'Enter pins the rail again');

  // Scroll down on mobile while expanded: sticky header pins cleanly below ribbon.
  const mobileScrolled = await evalJson(`(async () => {
    const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    document.querySelector('#content').style.minHeight = '2400px';
    scrollTo(0, 900);
    await frame();
    return JSON.stringify({
      scrollY,
      ribbonBottom: document.querySelector('.sf-ribbon').getBoundingClientRect().bottom,
      headerTop: document.querySelector('.sf-hub-bar').getBoundingClientRect().top,
      headerBottom: document.querySelector('.sf-hub-bar').getBoundingClientRect().bottom,
    });
  })()`);
  assert.ok(mobileScrolled.scrollY >= 800);
  assert.ok(mobileScrolled.headerTop >= mobileScrolled.ribbonBottom - 0.5 && mobileScrolled.headerBottom <= 713.5, 'sticky hub bar pins below ribbon when scrolling past expanded mobile rail');

  // Scroll back to top and collapse with keyboard Space: returns to 1-row horizontal icon rail.
  await evalJson(`(async () => {
    const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    scrollTo(0, 0);
    await frame();
    document.querySelector('[data-rail-toggle]').focus();
    return JSON.stringify({ ok: true });
  })()`);
  await pressKey(' ');
  const mobileCollapsed = await evalJson(measureRail);
  assert.equal(mobileCollapsed.expanded, false, 'Space collapses mobile rail');
  assert.equal(mobileCollapsed.ariaExpanded, 'false');
  assert.equal(mobileCollapsed.guildDir, 'row', 'collapsed mobile rail returns to horizontal row');
  assert.equal(mobileCollapsed.guildRows, 1, 'all 12 collapsed mobile icons sit on one row');
  assert.ok(mobileCollapsed.railBottom <= mobileCollapsed.headerTop + 0.5);
  assert.equal(mobileCollapsed.stored, 'false');
  assert.equal(mobileCollapsed.pageOverflowX, false);

  // Enlarged browser default font (32px) at 721x800: expanding the rail stacks above the workspace without horizontal overflow or an oversized sticky hub header.
  const largeBrowser = await launchFirefox(32);
  try {
    await largeBrowser.send('browsingContext.setViewport', { context: largeBrowser.context, viewport: { width: 721, height: 800 } });
    await largeBrowser.send('browsingContext.navigate', { context: largeBrowser.context, url: `http://127.0.0.1:${server.address().port}/`, wait: 'complete' });
    const evalLarge = async expression => {
      const res = await largeBrowser.send('script.evaluate', { expression, target: { context: largeBrowser.context }, awaitPromise: true });
      assert.equal(res.type, 'success', res.exceptionDetails?.text);
      return JSON.parse(res.result.value);
    };
    await evalLarge(waitReady);
    const largeExpanded = await evalLarge(`(async () => {
      const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
      document.querySelector('[data-rail-toggle]').click();
      await frame();
      const rail = document.querySelector('#server-rail');
      const header = document.querySelector('.sf-hub-bar');
      const longName = document.querySelectorAll('.sf-rail-guilds .sf-srv-name')[1];
      return JSON.stringify({
        expanded: rail.classList.contains('sf-rail-expanded'),
        position: getComputedStyle(rail).position,
        scrollWidth: document.documentElement.scrollWidth,
        innerWidth: window.innerWidth,
        headerHeight: header.getBoundingClientRect().height,
        longTruncated: longName ? longName.scrollWidth > longName.clientWidth : true,
      });
    })()`);
    assert.equal(largeExpanded.expanded, true);
    assert.equal(largeExpanded.position, 'static', 'enlarged-text expanded rail stacks instead of crowding workspace');
    assert.ok(largeExpanded.scrollWidth <= largeExpanded.innerWidth + 0.5, `enlarged-text expanded rail causes no horizontal overflow (${largeExpanded.scrollWidth} > ${largeExpanded.innerWidth})`);
    assert.ok(largeExpanded.headerHeight < 800, `sticky hub header fits inside 800px viewport (got ${largeExpanded.headerHeight})`);
    assert.equal(largeExpanded.longTruncated, false, 'stacked enlarged-text rail wraps long server names without clipping');

    // Side-by-side just above the 42rem stacking breakpoint (1366x800 at 32px browser default font): expanded rail stays beside workspace with zero horizontal overflow and Shield controls in view.
    await largeBrowser.send('browsingContext.setViewport', { context: largeBrowser.context, viewport: { width: 1366, height: 800 } });
    const sideBySideLarge = await evalLarge(`(async () => {
      const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
      await frame();
      const rail = document.querySelector('#server-rail');
      const shieldControls = [...document.querySelectorAll('.sf-shield-row button')];
      const maxControlRight = shieldControls.reduce((max, el) => Math.max(max, el.getBoundingClientRect().right), 0);
      return JSON.stringify({
        expanded: rail.classList.contains('sf-rail-expanded'),
        position: getComputedStyle(rail).position,
        scrollWidth: document.documentElement.scrollWidth,
        innerWidth: window.innerWidth,
        shieldControlCount: shieldControls.length,
        maxControlRight,
      });
    })()`);
    assert.equal(sideBySideLarge.expanded, true);
    assert.equal(sideBySideLarge.position, 'sticky', '1366x800 at 32px font exercises the side-by-side expanded rail just above 42rem');
    assert.ok(sideBySideLarge.shieldControlCount > 0, 'Shield row controls rendered');
    assert.ok(sideBySideLarge.scrollWidth <= sideBySideLarge.innerWidth + 0.5, `side-by-side enlarged-text expanded rail causes no horizontal overflow (${sideBySideLarge.scrollWidth} > ${sideBySideLarge.innerWidth})`);
    assert.ok(sideBySideLarge.maxControlRight <= sideBySideLarge.innerWidth + 0.5, `Shield row controls stay inside viewport (${sideBySideLarge.maxControlRight} > ${sideBySideLarge.innerWidth})`);
  } finally {
    await largeBrowser.close();
  }
});

test('wrapped navigation leaves content and picker options reachable at enlarged text', { timeout: 90000 }, async t => {
  let preview = false;
  const guilds = Array.from({ length: 12 }, (_, i) => ({ id: String(i + 10), name: `Server ${i + 1}` }));
  const session = await withBuiltFirefox(t, () => serveBuiltApp(() => preview, guilds, {}, (url, json) => {
    if (!url.pathname.endsWith('/config')) return false;
    json({
      ...ANALYTICS_CONFIG,
      rules: [{ rule_id: 'spam', name: 'Spam filter', effective: { enabled: true, dry_run: true, params: {}, actions: [] } }],
    });
    return true;
  }), { defaultFontSize: 24 });
  if (!session) return;
  const { server, browser } = session;
  for (const [width, height, checkPicker, previewMode = false] of [
    [320, 640, false], [360, 640, true], [844, 390, false], [780, 275, true], [720, 275, true, true],
  ]) {
    preview = previewMode;
    await t.test(`${width}×${height}${preview ? ' preview' : ''}`, async () => {
      await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width, height } });
      await browser.send('browsingContext.navigate', { context: browser.context,
        url: `http://127.0.0.1:${server.address().port}/?stress=${width}`, wait: 'complete' });
      const { type, result, exceptionDetails } = await browser.send('script.evaluate', {
        target: { context: browser.context }, awaitPromise: true, expression: `(async () => {
          const find = async selector => {
            for (let i = 0; i < 180; i++) {
              const node = document.querySelector(selector);
              if (node) return node;
              await new Promise(resolve => requestAnimationFrame(resolve));
            }
            throw new Error('Missing ' + selector);
          };
          const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
          const numericFont = parseFloat(getComputedStyle(document.documentElement).fontSize);
          const hub = await find('[data-hub="${preview ? 'records' : 'config'}"]');
          hub.click();
          const content = await find('#content');
          content.style.minHeight = '3000px';
          await find('.sf-sub-bar');
          if (${checkPicker}) {
            const trigger = await find('#guild-select');
            trigger.click();
            const list = await find('#guild-select-list');
            await frame();
            const reachable = option => {
              const rect = option.getBoundingClientRect();
              const hit = document.elementFromPoint(rect.left + rect.width / 2, rect.top + rect.height / 2);
              return option.contains(hit);
            };
            const first = list.firstElementChild.querySelector('[role="option"]');
            const last = list.lastElementChild.querySelector('[role="option"]');
            const firstOnOpen = reachable(first);
            list.dispatchEvent(new KeyboardEvent('keydown', { key: 'End', bubbles: true }));
            await frame();
            const bounds = list.getBoundingClientRect();
            const lastBounds = last.getBoundingClientRect();
            const fullOption = lastBounds.top >= bounds.top - 0.5 && lastBounds.bottom <= bounds.bottom + 0.5;
            const lastAfterEnd = reachable(last);
            list.dispatchEvent(new KeyboardEvent('keydown', { key: 'Home', bubbles: true }));
            await frame();
            return JSON.stringify({
              numericFont, dropdown: bounds.toJSON(), viewport: innerHeight, viewportWidth: innerWidth,
              scrollWidth: document.documentElement.scrollWidth, fullOption,
              firstOnOpen, lastAfterEnd, firstAfterHome: reachable(first),
              above: list.hasAttribute('data-picker-above'),
            });
          }
          const add = await find('.automod-rules .page-header-actions button');
          scrollTo(0, 1200);
          await frame();
          add.scrollIntoView({ block: 'start' });
          await frame();
          const button = add.getBoundingClientRect();
          const hit = document.elementFromPoint(button.left + button.width / 2, button.top + button.height / 2);
          return JSON.stringify({ numericFont, button: button.toJSON(), viewport: innerHeight, reachable: add.contains(hit) });
        })()`,
      });
      assert.equal(type, 'success', exceptionDetails?.text);
      const layout = JSON.parse(result.value);
      assert.equal(layout.numericFont, 24 * ROOT_UI_SCALE);
      if (checkPicker) {
        if (previewMode) assert.equal(layout.above, true, 'the preview picker opens above the trigger');
        assert.ok(layout.fullOption && layout.dropdown.bottom <= layout.viewport + 0.5, JSON.stringify(layout));
        assert.ok(layout.dropdown.left >= -0.5 && layout.dropdown.right <= layout.viewportWidth + 0.5,
          `open picker stays within viewport inline edges: ${JSON.stringify(layout)}`);
        assert.ok(layout.scrollWidth <= layout.viewportWidth + 0.5,
          `open picker causes no horizontal page overflow: ${JSON.stringify(layout)}`);
        assert.ok(layout.firstOnOpen && layout.lastAfterEnd && layout.firstAfterHome, JSON.stringify(layout));
      } else {
        assert.ok(layout.reachable, JSON.stringify(layout));
      }
    });
  }
  await t.test('360×640 at 32px font keeps configuration dialog actions unclipped', async () => {
    preview = false;
    const dialogBrowser = await launchFirefox(32);
    try {
      await dialogBrowser.send('browsingContext.setViewport', { context: dialogBrowser.context, viewport: { width: 360, height: 640 } });
      await dialogBrowser.send('browsingContext.navigate', { context: dialogBrowser.context,
        url: `http://127.0.0.1:${server.address().port}/?stress=dialog360`, wait: 'complete' });
      const { type, result, exceptionDetails } = await dialogBrowser.send('script.evaluate', {
        target: { context: dialogBrowser.context }, awaitPromise: true, expression: `(async () => {
          const find = async selector => {
            for (let i = 0; i < 180; i++) {
              const node = document.querySelector(selector);
              if (node) return node;
              await new Promise(resolve => requestAnimationFrame(resolve));
            }
            throw new Error('Missing ' + selector);
          };
          const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
          const hub = await find('[data-hub="config"]');
          hub.click();
          const add = await find('.automod-rules .page-header-actions button');
          add.click();
          const modal = await find('.mantine-Modal-content');
          await frame();
          const modalRect = modal.getBoundingClientRect();
          const actions = [...modal.querySelectorAll('.sf-modal-footer button')].filter(b => !b.hidden && b.offsetParent).map(button => {
            const rect = button.getBoundingClientRect();
            const label = button.querySelector('.mantine-Button-label') ?? button;
            return {
              text: button.textContent.trim(),
              left: rect.left, right: rect.right,
              scrollWidth: label.scrollWidth, clientWidth: label.clientWidth,
            };
          });
          return JSON.stringify({ modalRect: modalRect.toJSON(), viewportWidth: innerWidth, actions });
        })()`,
      });
      assert.equal(type, 'success', exceptionDetails?.text);
      const data = JSON.parse(result.value);
      assert.ok(data.actions.length >= 2, JSON.stringify(data));
      assert.ok(data.modalRect.width >= 300, `narrow dialog retains usable width: ${JSON.stringify(data)}`);
      for (const action of data.actions) {
        assert.ok(action.right <= data.modalRect.right + 0.5, `action fits inside dialog: ${JSON.stringify(action)}`);
        assert.ok(action.scrollWidth <= action.clientWidth + 1, `action label is not clipped: ${JSON.stringify(action)}`);
      }
    } finally {
      await dialogBrowser.close();
    }
  });
  await t.test('wheel chaining preserves the open picker scroll position', async () => {
    preview = false;
    await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width: 1280, height: 700 } });
    await browser.send('browsingContext.navigate', { context: browser.context,
      url: `http://127.0.0.1:${server.address().port}/?stress=wheel`, wait: 'complete' });
    const evaluate = async expression => {
      const evaluation = await browser.send('script.evaluate', {
        target: { context: browser.context }, awaitPromise: true, expression,
      });
      assert.equal(evaluation.type, 'success', evaluation.exceptionDetails?.text);
      return JSON.parse(evaluation.result.value);
    };
    const pickerState = (condition) => evaluate(`(async () => {
      const frame = () => new Promise(resolve => requestAnimationFrame(resolve));
      for (let i = 0; i < 180; i++) {
        const list = document.querySelector('#guild-select-list');
        if (list && !list.hidden && (${condition})) {
          await frame();
          const { top, left, width, height } = list.getBoundingClientRect();
          return JSON.stringify({ top, left, width, height, page: scrollY, scroll: list.scrollTop,
            end: list.scrollHeight - list.clientHeight, active: list.getAttribute('aria-activedescendant') });
        }
        await frame();
      }
      throw new Error('picker scroll condition not reached');
    })()`);
    await evaluate(`(async () => {
      for (let i = 0; i < 180; i++) {
        const button = document.querySelector('#guild-select');
        if (button && document.querySelector('.sf-sub-bar')) {
          document.querySelector('#content').style.minHeight = '3000px';
          scrollTo(0, 600);
          button.click();
          return JSON.stringify(true);
        }
        await new Promise(resolve => requestAnimationFrame(resolve));
      }
      throw new Error('picker trigger not ready');
    })()`);
    const start = await pickerState('scrollY >= 590');
    const wheel = deltaY => browser.send('input.performActions', { context: browser.context, actions: [{
      type: 'wheel', id: 'server-picker-wheel',
      actions: [{ type: 'scroll', x: Math.round(start.left + start.width / 2),
        y: Math.round(start.top + start.height / 2), deltaX: 0, deltaY }],
    }] });
    assert.ok(start.end > 0, 'the list must overflow');
    await wheel(Math.ceil(start.end));
    const end = await pickerState('list.scrollTop >= list.scrollHeight - list.clientHeight - 1');
    assert.equal(end.page, start.page, 'the first wheel gesture scrolls the list');
    await wheel(200);
    const chained = await pickerState(`scrollY > ${end.page}`);
    assert.equal(chained.top, end.top, 'the sticky picker stays in place when the page scrolls');
    assert.equal(chained.height, end.height, 'chaining does not resize the picker');
    assert.equal(chained.active, end.active, 'wheel gestures do not change the keyboard-active option');
    assert.equal(chained.scroll, end.scroll, 'document scrolling preserves the user’s position in the list');
  });
});

// Measures the dashboard and the compact control sizes in the real layout engine (#590).
const densityProbe = `(async () => {
  const wait = () => new Promise(resolve => setTimeout(resolve, 50));
  const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  for (let i = 0; i < 200 && !document.querySelector('[data-testid="dashboard-stats"]'); i++) await wait();
  for (let i = 0; i < 200 && /Loading/.test(document.querySelector('[data-testid="dashboard-stats"]').textContent); i++) await wait();
  await frame();
  const rect = element => { const { left, top, bottom, width, height } = element.getBoundingClientRect(); return { left, top, bottom, width, height }; };
  const statBoxes = [...document.querySelectorAll('[data-testid="dashboard-stats"] [data-testid="dashboard-stat"]')].map(rect);
  const lastStatTop = Math.max(...statBoxes.map(stat => stat.top));
  const result = { theme: document.documentElement.dataset.theme, viewport: innerHeight, scrollY,
    rootFont: parseFloat(getComputedStyle(document.documentElement).fontSize),
    bodyFont: parseFloat(getComputedStyle(document.body).fontSize),
    statFont: parseFloat(getComputedStyle(document.querySelector('[data-testid="dashboard-stat-value"]')).fontSize),
    pageOverflow: document.documentElement.scrollWidth - innerWidth,
    workspace: rect(document.querySelector('.workspace')), content: rect(document.querySelector('#content')),
    stats: rect(document.querySelector('[data-testid="dashboard-stats"]')), header: rect(document.querySelector('.page-header')),
    statRows: new Set(statBoxes.map(stat => Math.round(stat.top))).size,
    lastStatWidths: statBoxes.filter(stat => stat.top === lastStatTop).map(stat => stat.width),
    setupSections: document.querySelectorAll('.getting-started, .setup-guidance').length,
    setupActions: [...document.querySelectorAll('.getting-started button')].map(button => {
      const label = button.querySelector('.mantine-Button-label');
      return { height: rect(button).height, fits: label.scrollWidth <= label.clientWidth };
    }),
    tabs: Math.min(...[...document.querySelectorAll('#hub-nav button, #tabs button')].map(button => rect(button).height)) };
  const probes = document.createElement('div');
  probes.style.cssText = 'position:absolute;top:0;left:0;visibility:hidden';
  probes.innerHTML = '<button class="mantine-Button-root" data-size="md">B</button><button class="mantine-Button-root" data-size="sm">B</button><button class="mantine-Button-root" data-size="xs">B</button>' +
    '<button class="mantine-ActionIcon-root" data-size="sm">B</button>' +
    '<div class="mantine-Input-wrapper" data-size="md"><input class="mantine-Input-input"></div>' +
    '<div class="mantine-Input-wrapper" data-size="md"><select class="mantine-Input-input"><option>x</option></select></div>' +
    '<div class="mantine-Checkbox-root"><input type="checkbox" class="mantine-Checkbox-input"></div>' +
    '<div class="mantine-Switch-root"><span class="mantine-Switch-track" style="display:inline-flex"></span></div>';
  document.body.append(probes);
  await frame();
  result.controls = Object.fromEntries(['btn', 'sm', 'xs', 'square', 'input', 'select', 'checkbox', 'switch']
    .map((name, index) => {
      const node = probes.children[index];
      const target = node.querySelector('input, select, .mantine-Switch-track') ?? node;
      return [name, rect(target)];
    }));
  probes.remove();
  const trigger = document.querySelector('.tooltip-trigger');
  result.trigger = rect(trigger);
  trigger.focus();
  await frame();
  const style = getComputedStyle(trigger);
  const tip = document.getElementById(trigger.getAttribute('aria-describedby'));
  Object.assign(result, { outline: style.outlineStyle + ' ' + style.outlineWidth, tipShown: Boolean(tip && !tip.hidden), tip: tip ? rect(tip) : { width: 0 }, width: innerWidth });
  return JSON.stringify(result);
})()`;

test('dashboard density fits 1280x800 and keeps 24px targets in both themes', { timeout: 180000 }, async t => {
  // The stub configuration has no rules, commands or log channels, so Getting started is shown too.
  const session = await withBuiltFirefox(t, () => serveBuiltApp(() => false));
  if (!session) return;
  const { server, browser } = session;
  const url = `http://127.0.0.1:${server.address().port}/`;
  for (const theme of ['light', 'dark']) {
    const preload = await seedTheme(browser, theme);
    for (const [width, height] of [[1280, 800], [1920, 1080], [700, 800]]) {
      const name = `${theme} ${width}x${height}`;
      await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width, height } });
      await browser.send('browsingContext.navigate', { context: browser.context, url, wait: 'complete' });
      const { result } = await browser.send('script.evaluate', { expression: densityProbe, target: { context: browser.context }, awaitPromise: true });
      const m = JSON.parse(result.value);
      const expectedWidth = Math.min(m.workspace.width, 1440);
      assert.equal(m.content.width, expectedWidth, `${name}: workspace content width`);
      const expectedLeft = m.workspace.left + (m.workspace.width - expectedWidth) / 2;
      assert.ok(Math.abs(m.content.left - expectedLeft) < 1, `${name}: workspace content is centered`);
      assert.equal(m.theme, theme, name);
      assert.equal(m.setupSections, 1, `${name}: incomplete setup has exactly one checklist`);
      assert.equal(m.setupActions.length, 3, name);
      assert.ok(m.setupActions.every(a => a.height >= 24 && a.fits), `${name}: guidance actions fit`);
      assert.ok(m.pageOverflow <= 0, `${name}: no horizontal page overflow (${m.pageOverflow}px)`);
      assert.equal(m.rootFont, 16 * ROOT_UI_SCALE, `${name}: root font scale`);
      assert.ok(Math.abs(m.bodyFont - 16 * ROOT_UI_SCALE * 0.875) <= 0.05, `${name}: body text (${m.bodyFont}px)`);
      assert.ok(m.bodyFont > 14 && m.bodyFont <= 16, `${name}: body text scaled slightly above 14px (${m.bodyFont}px)`);
      assert.ok(m.statFont > 20 && m.statFont <= 22, `${name}: stat numeral ${m.statFont}px`);
      for (const control of ['sm', 'xs', 'square', 'checkbox', 'switch'])
        assert.ok(m.controls[control].height >= 24 && m.controls[control].width >= 24, `${name}: ${control} ${JSON.stringify(m.controls[control])}`);
      assert.ok(m.trigger.height >= 24 && m.trigger.width >= 24, `${name}: tooltip trigger ${JSON.stringify(m.trigger)}`);
      assert.ok(m.tabs >= 24, `${name}: navigation targets ${m.tabs}px`);
      assert.equal(m.outline, 'solid 2px', `${name}: focus ring`);
      assert.ok(m.tipShown && m.tip.width > 0, `${name}: focus shows the tooltip`);
      const lastRowTiles = width > 1100 ? 3 : 1;
      assert.equal(m.lastStatWidths.length, lastRowTiles, `${name}: final row tile count`);
      const lastTileWidth = (m.stats.width - 2) / lastRowTiles; // Exclude the two 1px borders.
      for (const tileWidth of m.lastStatWidths)
        assert.ok(Math.abs(tileWidth - lastTileWidth) < 1, `${name}: final row shares the available width evenly`);
      if (width <= 720) {
        // Narrow screens scale fields back up to the touch size.
        for (const control of ['btn', 'input', 'select'])
          assert.ok(Math.abs(m.controls[control].height - 40 * ROOT_UI_SCALE) <= 0.75, `${name}: ${control} ${m.controls[control].height}px`);
        continue;
      }
      for (const control of ['btn', 'input', 'select'])
        assert.ok(m.controls[control].height > 30 && m.controls[control].height <= 33, `${name}: ${control} ${m.controls[control].height}px`);
      assert.ok(m.header.height <= 40, `${name}: one-line page header ${m.header.height}px`);
      // Protection, activity and configuration each occupy one desktop row.
      assert.equal(m.statRows, 3, `${name}: stat grid rows`);
      // Acceptance: every stat is visible without scrolling.
      assert.equal(m.scrollY, 0, name);
      assert.ok(m.stats.bottom <= m.viewport, `${name}: stat grid ends at ${m.stats.bottom}px of ${m.viewport}px`);
    }
    await browser.send('script.removePreloadScript', { script: preload });
  }
});

// Opens the sidebar server switcher and measures the rendered list, rows and names (#589).
const switcherProbe = `(async () => {
  const wait = () => new Promise(resolve => setTimeout(resolve, 50));
  const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  for (let i = 0; i < 200 && !document.querySelector('#guild-select:enabled'); i++) await wait();
  const trigger = document.querySelector('#guild-select');
  trigger.click();
  await frame();
  const list = document.getElementById(trigger.getAttribute('aria-controls'));
  const size = element => ({ client: element.clientWidth, scroll: element.scrollWidth, width: element.getBoundingClientRect().width });
  const name = element => ({ ...size(element), textOverflow: getComputedStyle(element).textOverflow, text: element.textContent });
  const options = [...list.querySelectorAll('[role=option]')];
  return JSON.stringify({ expanded: trigger.getAttribute('aria-expanded'), list: size(list),
    options: options.map(size), names: options.map(option => name(option.querySelector('.server-picker-name'))),
    icons: options.map(option => size(option.querySelector('.server-icon'))),
    trigger: name(trigger.querySelector('.server-picker-name')) });
})()`;

test('open server switcher keeps long names inside the list with an ellipsis', { timeout: 180000 }, async t => {
  const longName = 'Charlie has a very long server name that cannot fit in the sidebar';
  const session = await withBuiltFirefox(t, () => serveBuiltApp(() => false, [
    { id: '200000000000000002', name: longName, icon: null, manage: true, access: 'manage' },
    { id: '200000000000000003', name: 'Bravo', icon: null, manage: true, access: 'manage' },
  ]));
  if (!session) return;
  const { server, browser } = session;
  for (const [width, height] of [[1280, 800], [390, 800]]) {
    const name = `${width}x${height}`;
    await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width, height } });
    await browser.send('browsingContext.navigate', { context: browser.context, url: `http://127.0.0.1:${server.address().port}/`, wait: 'complete' });
    const { result } = await browser.send('script.evaluate', { expression: switcherProbe, target: { context: browser.context }, awaitPromise: true });
    const m = JSON.parse(result.value);
    assert.equal(m.expanded, 'true', `${name}: the switcher opens`);
    assert.equal(m.options.length, 2, name);
    assert.ok(m.list.scroll <= m.list.client + 1, `${name}: list scrolls horizontally ${JSON.stringify(m.list)}`);
    for (const [index, option] of m.options.entries()) {
      assert.ok(option.scroll <= option.client + 1, `${name}: option ${index} overflows ${JSON.stringify(option)}`);
      assert.ok(option.width <= m.list.client + 1, `${name}: option ${index} wider than the list ${JSON.stringify(option)}`);
      assert.ok(m.icons[index].width >= 19.5, `${name}: option ${index} icon shrank ${JSON.stringify(m.icons[index])}`);
    }
    // The long name is visibly truncated with an ellipsis, open and closed; the short one is not.
    for (const [label, element] of [['open option', m.names[0]], ['closed control', m.trigger]]) {
      assert.equal(element.text, longName, `${name}: ${label}`);
      assert.equal(element.textOverflow, 'ellipsis', `${name}: ${label}`);
      assert.ok(element.scroll > element.client, `${name}: ${label} is not truncated ${JSON.stringify(element)}`);
    }
    assert.ok(m.names[1].scroll <= m.names[1].client + 1, `${name}: short name ${JSON.stringify(m.names[1])}`);
  }
});

const analyticsLayoutProbe = `(async () => {
  const wait = () => new Promise(resolve => setTimeout(resolve, 50));
  const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  for (let i = 0; i < 200 && !document.querySelector('#hub-nav [data-hub="analytics"]'); i++) await wait();
  document.querySelector('#hub-nav [data-hub="analytics"]').click();
  for (let i = 0; i < 200 && !document.querySelector('.an-kpis'); i++) await wait();
  for (let i = 0; i < 200 && !document.querySelector('.an-heatmap'); i++) await wait();
  await frame();
  const rect = element => { const { top, bottom, left, right, width, height } = element.getBoundingClientRect(); return { top, bottom, left, right, width, height }; };
  const values = [...document.querySelectorAll('.an-kpi-value')];
  const metric = document.querySelector('select[aria-label="Enforcement metric"]');
  metric.focus({ preventScroll: true });
  const metricStyle = getComputedStyle(metric);
  return JSON.stringify({
    theme: document.documentElement.dataset.theme, viewport: innerHeight, width: innerWidth,
    metricControl: { height: rect(metric).height, outline: metricStyle.outlineStyle, outlineWidth: parseFloat(metricStyle.outlineWidth) },
    pageOverflow: document.documentElement.scrollWidth - innerWidth,
    header: rect(document.querySelector('.page-header')),
    kpis: rect(document.querySelector('.an-kpis')),
    kpiRows: new Set([...document.querySelectorAll('.an-kpi')].map(tile => Math.round(tile.getBoundingClientRect().top))).size,
    wrapped: values.filter(value => value.getBoundingClientRect().height > parseFloat(getComputedStyle(value).lineHeight) * 1.5).map(value => value.textContent),
    clipped: [...document.querySelectorAll('.an-kpi')].filter(tile => tile.scrollWidth > tile.clientWidth + 1).map(tile => tile.textContent),
    valueFont: parseFloat(getComputedStyle(values[0]).fontSize),
    panels: [...document.querySelectorAll('.an-panel')].map(panel => ({ title: panel.querySelector('.an-panel-title').textContent, ...rect(panel) })),
    bar: getComputedStyle(document.querySelector('.an-row.an-warns .an-bar')).fill,
    rankOverflow: [...document.querySelectorAll('.an-rank-row')].some(row => row.scrollWidth > row.clientWidth + 1),
  });
})()`;

test('Mantine metrics, Automod actions, and editor focus work in the built workspace', { timeout: 180000 }, async t => {
  const session = await withBuiltFirefox(t, () => serveBuiltApp(() => false));
  if (!session) return;
  const { server, browser } = session;
  await browser.send('browsingContext.navigate', { context: browser.context, url: `http://127.0.0.1:${server.address().port}/`, wait: 'complete' });
  const { result } = await browser.send('script.evaluate', { expression: `(async () => {
    async function element(selector) {
      for (let i = 0; i < 200; i++) {
        const match = document.querySelector(selector);
        if (match) return match;
        await new Promise(resolve => setTimeout(resolve, 50));
      }
      throw new Error("Missing " + selector);
    }
    const prompts = [];
    window.confirm = message => { prompts.push(message); return false; };
    (await element('#hub-nav [data-hub="analytics"]')).click();
    const metric = await element('select[aria-label="Enforcement metric"]');
    metric.value = 'bans';
    metric.dispatchEvent(new Event('change', { bubbles: true }));
    (await element('#hub-nav [data-hub="config"]')).click();
    if (prompts.length || document.querySelector('[data-confirm-dialog]')) {
      return JSON.stringify({ prompts, confirmOpen: Boolean(document.querySelector('[data-confirm-dialog]')) });
    }
    await element('#tabs [data-tab="rules"][aria-current="page"]');
    const actions = [...document.querySelectorAll('.automod-rules .page-header-actions button')].map(button => {
      const style = getComputedStyle(button);
      return {
        text: button.textContent, padding: parseFloat(style.paddingInlineStart) > 0,
        filled: style.backgroundColor !== 'rgba(0, 0, 0, 0)', border: parseFloat(style.borderInlineStartWidth) > 0,
      };
    });
    const add = await element('.automod-rules .page-header-actions button');
    add.focus();
    add.click();
    const focused = await element('[role="dialog"] :focus');
    const dialogLabel = focused.closest('[role="dialog"]').getAttribute('aria-label');
    focused.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    await element('.automod-rules .page-header-actions button:focus');
    return JSON.stringify({ prompts, actions, dialogLabel, dialogClosed: !document.querySelector('[role="dialog"]') });
  })()`, target: { context: browser.context }, awaitPromise: true });
  const state = JSON.parse(result.value);
  assert.deepEqual(state.prompts, [], 'a metric change must not trigger a discard prompt');
  assert.deepEqual(state.actions, [
    { text: 'Add custom rule', padding: true, filled: true, border: true },
    { text: 'No links or media', padding: true, filled: true, border: true },
  ]);
  assert.equal(state.dialogLabel, 'Configuration editor');
  assert.equal(state.dialogClosed, true, 'Escape closes the editor and returns focus to its opener');
});

test('analytics dashboard shows enforcement and membership above the fold in both themes without wrapping numbers', { timeout: 180000 }, async t => {
  const session = await withBuiltFirefox(t, () => serveBuiltApp(() => false));
  if (!session) return;
  const { server, browser } = session;
  const url = `http://127.0.0.1:${server.address().port}/`;
  const bars = new Set();
  for (const theme of ['light', 'dark']) {
    const preload = await seedTheme(browser, theme);
    for (const [width, height] of [[1280, 800], [1920, 1080], [700, 800]]) {
      const name = `${theme} ${width}x${height}`;
      await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width, height } });
      await browser.send('browsingContext.navigate', { context: browser.context, url, wait: 'complete' });
      const { result } = await browser.send('script.evaluate', { expression: analyticsLayoutProbe, target: { context: browser.context }, awaitPromise: true });
      const m = JSON.parse(result.value);
      assert.equal(m.theme, theme, name);
      assert.ok(m.metricControl.height >= 24, `${name}: metric selector has a 24px target`);
      assert.equal(m.metricControl.outline, 'solid', `${name}: the metric selector has visible focus`);
      assert.ok(m.metricControl.outlineWidth >= 2, `${name}: 2px focus ring`);
      bars.add(m.bar);
      assert.ok(m.pageOverflow <= 0, `${name}: no horizontal page scroll (${m.pageOverflow}px)`);
      assert.deepEqual(m.wrapped, [], `${name}: KPI numbers stay on one line`);
      assert.deepEqual(m.clipped, [], `${name}: KPI tiles fit their content`);
      assert.equal(m.rankOverflow, false, `${name}: long rule names truncate inside their row`);
      assert.ok(m.valueFont <= 20, `${name}: no oversized headline numbers (${m.valueFont}px)`);
      assert.equal(m.panels.length, 6, name);
      const [enforcement, membership] = m.panels;
      if (width <= 720) {
        // One column: every panel starts at the same left edge, stacked.
        assert.equal(new Set(m.panels.map(panel => Math.round(panel.left))).size, 1, `${name}: single column`);
        continue;
      }
      assert.ok(m.header.height <= 40, `${name}: one-line header ${m.header.height}px`);
      assert.ok(m.kpiRows <= 2, `${name}: compact KPI strip (${m.kpiRows} rows)`);
      // Acceptance: enforcement and membership trends visible together without scrolling or toggling.
      assert.equal(Math.round(enforcement.top), Math.round(membership.top), `${name}: side by side`);
      assert.ok(enforcement.bottom <= m.viewport && membership.bottom <= m.viewport,
        `${name}: both trend panels above the fold (${enforcement.bottom}/${membership.bottom} of ${m.viewport})`);
    }
    await browser.send('script.removePreloadScript', { script: preload });
  }
  assert.equal(bars.size, 2, 'series colors follow the theme');
});

const heatmapGeometryProbe = `(async () => {
  await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  const plot = document.querySelector('.an-heatmap');
  const box = node => {
    const { x, y, width, height } = node.getBBox();
    return { x, y, width, height };
  };
  return JSON.stringify({
    font: parseFloat(getComputedStyle(document.body).fontSize),
    width: plot.clientWidth, height: plot.clientHeight,
    cells: [...plot.querySelectorAll('.an-heat')].map(box),
    labels: [...plot.querySelectorAll('text')].map(node => ({ ...box(node), text: node.textContent,
      name: node.getAttribute('aria-label'), center: Number(node.getAttribute('y')), anchorX: Number(node.getAttribute('x')),
      markX: node.parentElement.querySelector('line')?.x1.baseVal.value ?? null })),
  });
})()`;

function assertHeatmapGeometry(m, defaultFontSize) {
  const expectedFont = defaultFontSize * ROOT_UI_SCALE * 0.875;
  assert.ok(Math.abs(m.font - expectedFont) <= 0.05,
    `browser font preference applied: expected ~${expectedFont}, got ${m.font}`);
  assert.ok(m.height > 0 && m.height <= 280, 'heatmap stays within the height cap');
  assert.equal(m.cells.length, 168, 'seven weekdays have 24 cells each');
  const fits = ({ x, y, width, height }) => width > 0 && height > 0 && x >= -0.01 && y >= -0.01
    && x + width <= m.width + 0.01 && y + height <= m.height + 0.01;
  const outside = m.cells.find(cell => !fits(cell));
  assert.equal(outside, undefined, `all cells fit the ${m.width}px plot, including the first and last hour`);
  assert.ok(m.cells[0].x <= m.width / 2, 'at least half the width is reserved for cells');
  const rows = [...new Map(m.cells.map(cell => [cell.y, cell.height]))];
  assert.equal(rows.length, 7, 'seven rows are visible');
  const weekdays = m.labels.filter(({ text }) => /^[A-Z][a-z]{0,2}$/.test(text));
  const names = ['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday'];
  const compact = ['U', 'M', 'T', 'W', 'R', 'F', 'S'];
  assert.equal(weekdays.length, 7, 'all rows have visible weekday labels');
  assert.equal(new Set(weekdays.map(({ text }) => text)).size, 7, 'labels distinguish every weekday');
  weekdays.forEach(({ text, name, center, x, width }, i) => {
    assert.ok([names[i].slice(0, 3), names[i].slice(0, 2), compact[i]].includes(text), `${text} identifies ${names[i]}`);
    if (text.length < 3) assert.equal(name, names[i], 'compact labels carry the full weekday name');
    assert.ok(rows[i][0] < center && center < rows[i][0] + rows[i][1], `${text} aligns with its row`);
    assert.ok(x + width <= m.cells[0].x, `${text} stays in the gutter`);
  });
  assert.ok(m.labels.some(({ text }) => text === '00:00' || text === '00'), 'midnight is labeled');
  assert.ok(m.labels.some(({ text }) => text === '18:00' || text === '18'), '18:00 is labeled');
  for (const { text, anchorX, markX } of m.labels.filter(({ text }) => /^\d{2}(:00)?$/.test(text)).reverse()) {
    const column = m.cells[parseInt(text, 10)].x;
    assert.ok(Math.abs(anchorX - column) < 0.01, `${text} anchors at ${anchorX}px for its column at ${column}px`);
    assert.ok(markX !== null && Math.abs(markX - column) < 0.01, `${text} has a tick at its column`);
  }
  for (const [i, a] of m.labels.entries()) {
    assert.ok(fits({ ...a, y: a.y + 1, height: a.height - 2 }), `${a.text} fits the chart`);
    for (const b of m.labels.slice(i + 1)) {
      const overlaps = a.x < b.x + b.width - 1 && b.x < a.x + a.width - 1
        && a.y < b.y + b.height - 1 && b.y < a.y + a.height - 1;
      assert.equal(overlaps, false, `${a.text} and ${b.text} have separate space`);
    }
  }
}

for (const { defaultFontSize, heatmapOnly, resourceOnly, widths } of [
  { defaultFontSize: 16, widths: [2560, 1280, 1920, 3440, 320] },
  { defaultFontSize: 24, heatmapOnly: true, widths: [360, 320, 390, 480, 1280] },
  { defaultFontSize: 32, widths: [1280, 320] },
  { defaultFontSize: 48, heatmapOnly: true, widths: [1280, 320] },
  { defaultFontSize: 64, resourceOnly: true, widths: [308, 319, 320, 321, 417, 418, 419, 420] },
]) test(`${heatmapOnly ? 'heatmap cells and labels' : 'chart plots and labels'} fit with a ${defaultFontSize}px browser default font`, { timeout: 120000 }, async t => {
  const session = await withBuiltFirefox(t, () => serveBuiltApp(() => false, undefined, {}, (url, json) => {
    const days = Number(url.searchParams.get('days')) || 30;
    if (url.pathname === '/api/owner/resources') {
      const snapshot = resourceSnapshot();
      for (const { history } of Object.values(snapshot.processes)) {
        history.breakdowns.db_primary_paths = [['guild db/guild_data/moderation:1281', 60], ['guild db/guild_data/moderation:1282', 45]];
      }
      json(snapshot);
    } else if (url.pathname === platformMembersPath) json(platformSnapshot().members);
    else if (url.pathname.endsWith('/analytics')) {
      const analytics = browserAnalytics(days);
      const series = days === 90 ? analytics.series.map((day, i) => ({ ...day, warns: 9900 + i })) : analytics.series;
      if (url.pathname === '/api/platform/analytics') {
        // A positive bar for every day lets the test match bars and hit targets in order.
        json({ ...platformSnapshot(days), series: days === 90 ? series : series.map((day, i) => ({ ...day, joins: i % 5, leaves: 1 })) });
      } else json({ ...analytics, series });
    }
    else if (url.pathname === '/api/database-usage') json(usageOverview([usageDatabase(), usageDatabase({ id: 'shared', kind: 'guild' })]));
    else return false;
    return true;
  }), { defaultFontSize });
  if (!session) return;
  const { server, browser } = session;
  const evaluate = async (expression) => {
    const result = await browser.send('script.evaluate', {
      expression, target: { context: browser.context }, awaitPromise: true,
    });
    assert.equal(result.type, 'success', result.exceptionDetails?.text);
    return result.result.value;
  };
  await browser.send('browsingContext.navigate', {
    context: browser.context, url: `http://${server.address().address}:${server.address().port}/`, wait: 'complete',
  });

  const chartPages = [
    ['resources', '.br-legend', '#resources-cards > .br-card'],
    ['analytics', '.an-heatmap', '.an-grid > .an-span-7, .an-grid > .an-span-5'],
    ['platform-analytics', '#an-membership-readout', '.an-grid > .an-span-7, .an-grid > .an-span-5'],
    ['usage', '.du-gauge-scale', '#usage-cards > .du-card'],
  ];
  for (const [tab, ready, cards] of chartPages) {
    if ((heatmapOnly && tab !== 'analytics') || (resourceOnly && tab !== 'resources')) continue;
    await evaluate(`(async () => {
      const waitFor = async selector => {
        for (let i = 0; i < 100; i++) {
          const node = document.querySelector(selector);
          if (node) return node;
          await new Promise(resolve => setTimeout(resolve, 50));
        }
        throw new Error('Missing ' + selector);
      };
      (await waitFor('#hub-nav [data-hub="analytics"]')).click();
      (await waitFor('#tabs [data-tab="${tab}"]')).click();
      await waitFor('${ready}');
    })()`);
    let heights;
    for (const width of widths) {
      const name = `${tab} at ${width}px`;
      await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width, height: 900 } });
      if (tab === 'analytics' && defaultFontSize > 16) await t.test(`${name}: heatmap cells and labels fit`, async () => {
        assertHeatmapGeometry(JSON.parse(await evaluate(heatmapGeometryProbe)), defaultFontSize);
      });
      if (heatmapOnly) continue;
      const m = JSON.parse(await evaluate(`(async () => {
        await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
        const main = document.querySelector('#content');
        const all = selector => [...main.querySelectorAll(selector)];
        const box = node => node.getBoundingClientRect();
        const font = node => parseFloat(getComputedStyle(node).fontSize);
        const resourcePlots = all('.br-chart svg');
        const plots = ${resourceOnly === true}
          ? resourcePlots
          : all('.br-chart svg, .an-figure svg, .an-spark, .du-gauge-track, .du-share');
        const labels = ${resourceOnly === true}
          ? plots.flatMap(plot => [...plot.querySelectorAll('text')])
          : all('.br-chart svg text, .an-figure svg text, .br-legend-item, .an-readout-item, .du-legend, .du-gauge-scale span');
        const fontLabels = ${resourceOnly === true}
          ? labels.filter(node => node.matches('.an-axis-day') || (${width >= 340} && node.closest('svg').getAttribute('aria-label').startsWith('Bot CPU,')))
          : labels;
        const overlaps = (a, b) => a.left < b.right - 1 && b.left < a.right - 1 && a.top < b.bottom - 1 && b.top < a.bottom - 1;
        const collision = groups => groups.flatMap(group => group.flatMap((a, i) =>
          group.slice(i + 1).filter(b => overlaps(box(a), box(b))).map(b => a.textContent + ' / ' + b.textContent)));
        return JSON.stringify({
          bodyFont: font(document.body),
          labels: fontLabels.map(node => {
            const transform = node.getScreenCTM?.();
            return [node.textContent, font(node) * (transform?.a ?? 1), font(node) * (transform?.d ?? 1)];
          }),
          clipped: labels.flatMap(node => {
            const bounds = node.closest('svg, .du-gauge-scale');
            if (!bounds) return [];
            const a = box(node), b = box(bounds);
            const overflow = Math.max(b.left - a.left, a.right - b.right, b.top - a.top, a.bottom - b.bottom);
            return overflow > 1 ? [node.textContent + ' by ' + overflow.toFixed(1) + 'px'] : [];
          }),
          collisions: collision(plots.map(plot => [...plot.querySelectorAll('text')])
            .concat(all('.du-gauge-scale').map(scale => [...scale.querySelectorAll('span')]))),
          resourceRanges: resourcePlots.map(plot => {
            const axis = plot.querySelector('.an-gridline line');
            return { chart: plot.getAttribute('aria-label').split(',')[0], endpoints: [axis.x1.baseVal.value, axis.x2.baseVal.value],
              valueLabels: [...plot.querySelectorAll('.an-gridline text')].map(node => {
                const { top, bottom } = box(node);
                return { top, bottom };
              }),
              labels: [...plot.querySelectorAll('.an-axis-day')].map(node => ({ text: node.textContent,
                anchor: node.x.baseVal.getItem(0).value, mark: node.parentElement.querySelector('line').x1.baseVal.value,
                top: box(node).top })) };
          }),
          heights: plots.map(plot => box(plot).height),
          sparks: all('.an-spark').length,
          contentWidth: box(main).width,
          overflow: document.documentElement.scrollWidth - innerWidth,
          cardTops: all('${cards}').map(card => Math.round(box(card).top)),
        });
      })()`));
      const expectedBody = defaultFontSize * ROOT_UI_SCALE * 0.875;
      assert.ok(Math.abs(m.bodyFont - expectedBody) <= 0.05,
        `${name}: browser font preference applied (expected ~${expectedBody}, got ${m.bodyFont})`);
      assert.ok(m.labels.length > 0, `${name}: chart labels rendered`);
      const labelTolerance = (defaultFontSize * ROOT_UI_SCALE) / 16 + 0.1;
      for (const [label, horizontal, vertical] of m.labels) {
        assert.ok(Math.abs(horizontal - m.bodyFont) <= labelTolerance && Math.abs(vertical - m.bodyFont) <= labelTolerance,
          `${name}: ${label} renders at ${horizontal.toFixed(1)} × ${vertical.toFixed(1)} CSS px near ${m.bodyFont}px body text`);
      }
      if (resourceOnly) {
        const botCpu = m.resourceRanges.find(({ chart }) => chart === 'Bot CPU');
        assert.ok(botCpu, 'bot CPU chart rendered');
        assert.ok(m.heights.every(height => height === 280), `${name}: plots reach the height cap`);
        for (const { chart, valueLabels, labels } of m.resourceRanges) {
          assert.equal(valueLabels.length, 2, `${chart} shows both value labels`);
          const [upper, lower] = valueLabels;
          const overlap = upper.bottom - lower.top;
          assert.ok(overlap <= 1, `${chart} value labels overlap by ${overlap.toFixed(1)}px`);
          assert.ok(labels.length > 0, `${chart} shows a date label`);
          assert.ok(labels.every(({ top }) => lower.bottom <= top + 1), `${chart} value labels stay above the date rows`);
        }
        assert.equal(new Set(botCpu.labels.map(({ top }) => top)).size, 2, 'Bot CPU uses two date rows at the cap');
      }
      assert.deepEqual(m.clipped, [], `${name}: labels fit the plot`);
      assert.deepEqual(m.collisions, [], `${name}: axis labels have space`);
      if (tab === 'resources' && (resourceOnly || (width === 320 && defaultFontSize === 32))) {
        assert.ok(m.resourceRanges.some(({ chart }) => chart === 'Bot memory'), 'bot memory chart rendered');
        assert.ok(m.resourceRanges.some(({ chart }) => chart === 'API memory'), 'API memory chart rendered');
        for (const { chart, endpoints, labels } of m.resourceRanges) {
          const plotWidth = endpoints[1] - endpoints[0];
          const minimumPlotWidth = resourceOnly ? 32 : 1;
          assert.ok(plotWidth >= minimumPlotWidth, `${chart} needs a usable plot width at ${name}, got ${plotWidth}px`);
          assert.deepEqual(labels.map(({ text }) => text.slice(0, 6)), ['Nov 17', 'Nov 18'], `${chart} shows both dates`);
          labels.forEach(({ anchor, mark }, i) => {
            assert.equal(anchor, endpoints[i], `${chart} date stays at its endpoint`);
            assert.equal(mark, endpoints[i], `${chart} tick stays at its endpoint`);
          });
        }
      }
      assert.ok(m.heights.length > 0 && m.heights.every(height => height > 0 && height <= 280), `${name}: bounded plots`);
      heights ??= m.heights;
      assert.deepEqual(m.heights, heights, `${name}: plot heights are independent of width`);
      if (tab.includes('analytics')) assert.ok(m.sparks > 0, `${name}: KPI sparklines are covered`);
      assert.ok(m.contentWidth <= 1440, `${name}: capped content`);
      if (defaultFontSize === 16 && width === 2560) {
        // The previous stylesheet capped chart pages only when the app supplied chart-page.
        const legacyWidth = await evaluate(`(() => {
          const style = document.createElement('style');
          style.textContent = '#content { max-width: none; } #content:has(> .chart-page) { max-width: 1440px; }';
          document.head.append(style);
          try {
            return document.querySelector('#content').getBoundingClientRect().width;
          } finally {
            style.remove();
          }
        })()`);
        assert.equal(legacyWidth, 1440, `${name}: capped content with the previous stylesheet's width rules`);
      }
      assert.equal(m.cardTops.length, 2, `${name}: both cards present`);
      if (defaultFontSize === 16) {
        assert.ok(m.overflow <= 0, `${name}: no horizontal page overflow`);
        assert.equal(m.cardTops[0] === m.cardTops[1], width >= 1280, `${name}: desktop cards align and mobile cards stack`);
      }
    }
    if (tab === 'resources' && defaultFontSize === 16) {
      const paths = JSON.parse(await evaluate(`(() => {
        const details = document.querySelector('[aria-labelledby="resources-costs"] details');
        details.querySelector('summary').click();
        return JSON.stringify([...details.querySelectorAll('ol[aria-label$="by code path"] .an-rank-label')]
          .filter(node => node.clientWidth && node.scrollWidth <= node.clientWidth).map(node => node.textContent));
      })()`));
      assert.deepEqual(paths, ['guild db/guild_data/moderation:1281', 'guild db/guild_data/moderation:1282',
        'guild db/guild_data/moderation:1281', 'guild db/guild_data/moderation:1282'], 'both processes show distinct, unclipped code paths at 320px');
    }
    if (tab.includes('analytics') && defaultFontSize === 32) await t.test(`${tab} at 320px: 90-day bars stay inside their hover columns`, async () => {
      const probes = JSON.parse(await evaluate(`(async () => {
        const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
        document.querySelector('[aria-label="Last 90 days"]').click();
        const charts = [
          ['enforcement', '.an-warns .an-bar'],
          ['membership', '.an-joins.an-bar'],
        ];
        const plot = kind => document.querySelector('svg[aria-describedby="an-' + kind + '-readout"]');
        for (let i = 0; i < 100 && charts.some(([kind]) => plot(kind)?.querySelectorAll('.an-hit').length !== 90); i++) await frame();
        const results = [];
        for (const [kind, selector] of charts) {
          const svg = plot(kind);
          const bars = [...svg.querySelectorAll(selector)];
          const hits = [...svg.querySelectorAll('.an-hit')];
          const escaped = bars.flatMap((bar, i) => {
            const target = hits[i]?.getBBox();
            const mark = bar.getBBox();
            const fits = target && mark.width > 0 && mark.x >= target.x - 0.001 && mark.x + mark.width <= target.x + target.width + 0.001
              && mark.y >= target.y - 0.01 && mark.y + mark.height <= target.y + target.height + 0.01;
            return fits ? [] : [i];
          });
          const bar = bars[0];
          svg.scrollIntoView({block: 'center'});
          await frame();
          const box = bar.getBoundingClientRect();
          const hovered = document.elementFromPoint(box.x + box.width / 2, box.y + box.height / 2);
          hovered?.dispatchEvent(new MouseEvent('mouseover', {bubbles: true}));
          await frame();
          const target = hits[0].getBBox();
          const cursor = svg.querySelector('.an-cursor')?.getBBox();
          results.push({ kind, bars: bars.length, hits: hits.length, slotWidth: hits[0].getBBox().width, escaped,
            hoveredIndex: hits.indexOf(hovered), day: document.querySelector('#an-' + kind + '-readout strong')?.textContent,
            cursorAligned: cursor?.x === target.x && cursor?.width === target.width });
        }
        return JSON.stringify(results);
      })()`));
      for (const { kind, bars, hits, slotWidth, escaped, hoveredIndex, day, cursorAligned } of probes) {
        assert.equal(hits, 90, `${kind}: every day has a hover column`);
        assert.equal(bars, hits, `${kind}: every day has a bar in the tested series`);
        assert.ok(slotWidth < 1, `${kind}: exercises subpixel day slots (${slotWidth}px)`);
        assert.deepEqual(escaped, [], `${kind}: every bar lies inside its own day column`);
        assert.equal(hoveredIndex, 0, `${kind}: hit testing the first bar selects the first day`);
        assert.equal(day, 'Aug 15', `${kind}: hover readout reports the first day`);
        assert.ok(cursorAligned, `${kind}: cursor matches the hovered day column`);
      }
    });
  }
});

// Opens the Members partial-import explanation, which sits mid-line after the status badge (#620).
const memberHelpProbe = `(async () => {
  const wait = () => new Promise(resolve => setTimeout(resolve, 50));
  const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  for (let i = 0; i < 200 && !document.querySelector('#hub-nav [data-hub="records"]'); i++) await wait();
  document.querySelector('#hub-nav [data-hub="records"]').click();
  for (let i = 0; i < 200 && !document.querySelector('#tabs [data-tab="members"]'); i++) await wait();
  document.querySelector('#tabs [data-tab="members"]').click();
  // A reload reopens the saved tab, so Members may already show the explanation; the click
  // then remounts it. Wait for that render before looking, not at the page it replaces.
  await frame();
  for (let i = 0; i < 200 && !document.querySelector('[aria-label="About partial results"]'); i++) await wait();
  await frame();
  const trigger = document.querySelector('[aria-label="About partial results"]');
  const before = document.documentElement.scrollWidth;
  trigger.focus();
  await frame();
  const tip = document.getElementById(trigger.getAttribute('aria-describedby'));
  const { left, right } = tip.getBoundingClientRect();
  return JSON.stringify({ shown: Boolean(tip && !tip.hidden), text: tip.textContent, left, right, viewport: document.documentElement.clientWidth,
    before, after: document.documentElement.scrollWidth, trigger: trigger.getBoundingClientRect().left });
})()`;

test('Members partial-import explanation opens inside narrow screens', { timeout: 180000 }, async t => {
  const session = await withBuiltFirefox(t, () => serveBuiltApp(() => false, undefined,
    { status: 'running', phase: 'members', run_id: 'one', progress_revision: 2, processed: 42, total_estimate: 100, percent: 42, as_of: 1790000000000 }));
  if (!session) return;
  const { server, browser } = session;
  const url = `http://127.0.0.1:${server.address().port}/`;
  for (const width of [320, 390, 1280]) {
    await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width, height: 800 } });
    await browser.send('browsingContext.navigate', { context: browser.context, url, wait: 'complete' });
    const { result } = await browser.send('script.evaluate', { expression: memberHelpProbe, target: { context: browser.context }, awaitPromise: true });
    const m = JSON.parse(result.value);
    assert.ok(m.shown, `${width}px: focus shows the explanation`);
    assert.equal(m.text, 'Results stay partial until the import finishes. Older join or ban dates may be missing.');
    assert.ok(m.left >= 0 && m.right <= m.viewport, `${width}px: explanation ${m.left}-${m.right} outside 0-${m.viewport} (trigger at ${m.trigger})`);
    assert.equal(m.after, m.before, `${width}px: opening the explanation widens the page`);
  }
});

// #624: in the real layout engine, viewing the last case of a full page opens its file on screen.
const caseFileProbe = `(async () => {
  const wait = () => new Promise(resolve => setTimeout(resolve, 50));
  const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  for (let i = 0; i < 200 && !document.querySelector('#hub-nav [data-hub="records"]'); i++) await wait();
  document.querySelector('#hub-nav [data-hub="records"]').click();
  for (let i = 0; i < 200 && !document.querySelector('#tabs [data-tab="cases"]'); i++) await wait();
  document.querySelector('#tabs [data-tab="cases"]').click();
  for (let i = 0; i < 200 && document.querySelectorAll('tbody tr').length < 50; i++) await wait();
  const buttons = [...document.querySelectorAll('button[aria-label^="Open case"]')];
  const pageHeight = document.documentElement.scrollHeight;
  buttons.at(-1).click();
  for (let i = 0; i < 200 && !document.querySelector('.case-view .case-who'); i++) await wait();
  for (let i = 0; i < 100 && !document.querySelector('.case-file img')?.naturalWidth; i++) await wait();
  await frame();
  const rect = element => { const { top, bottom, left, right } = element.getBoundingClientRect(); return { top, bottom, left, right }; };
  const view = document.querySelector('.case-view');
  const cards = [...document.querySelectorAll('.case-person-card')].map(rect);
  return JSON.stringify({ rows: buttons.length, pageHeight, viewport: { width: innerWidth, height: innerHeight },
    dialog: rect(view), header: document.querySelector('.case-header h2').textContent, cards,
    overflow: view.scrollWidth - view.clientWidth, image: document.querySelector('.case-file img')?.naturalWidth || 0,
    actions: rect(document.querySelector('.case-actions')) });
})()`;

test('the last case of a full page opens on screen and its file stacks on narrow screens', { timeout: 180000 }, async t => {
  const ids = Array.from({ length: 50 }, (_, i) => (i + 1).toString(16).padStart(32, '0'));
  const names = { '300000000000000001': { display_name: 'Spammy', username: 'spammer' }, '300000000000000002': { display_name: 'Kit Mod', username: 'kit.mod' } };
  const summary = { action: 'ban', outcome: 'succeeded', subject_id: '300000000000000001', actor_id: '300000000000000002', occurred_at_ms: 1790000000000 };
  // A 1x1 PNG: the evidence preview recognises it by its signature.
  const png = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC', 'base64');
  const session = await withBuiltFirefox(t, () => serveBuiltApp(() => false, undefined, {}, (url, json, res) => {
    if (url.pathname.endsWith('/cases')) return json({ cases: ids, names, can_delete: true, summaries: Object.fromEntries(ids.map(id => [id, summary])) }), true;
    if (/\/evidence\/[0-9a-f]{32}$/.test(url.pathname)) { res.writeHead(200, { 'content-type': 'application/octet-stream' }); res.end(png); return true; }
    if (url.pathname.endsWith('/evidence')) return json({ evidence: [{ id: 'e'.repeat(32), bytes: png.length, channel_id: '400', message_id: '500', attachment_id: '600' }] }), true;
    if (url.pathname.endsWith('/history')) return json({ history: [{ id: 'h1', sequence: '1', entry: { actor_id: '300000000000000002', recorded_at_ms: 1790000100000, body: { note: { text: 'Checked.' } } } }], names }), true;
    if (/\/cases\/[0-9a-f]{32}$/.test(url.pathname)) return json({ case: { ...summary, source: { application: { operation_id: 'd'.repeat(32) } }, reason: 'Phishing link',
      evidence: { text: [{ channel_id: '400', message_id: '500', author_id: '300000000000000001', occurred_at_ms: 1789999990000, text: 'free nitro' }] } }, can_delete: true, names }), true;
    return false;
  }));
  if (!session) return;
  const { server, browser } = session;
  const url = `http://127.0.0.1:${server.address().port}/`;
  for (const [width, height] of [[1280, 800], [390, 800]]) {
    await browser.send('browsingContext.setViewport', { context: browser.context, viewport: { width, height } });
    await browser.send('browsingContext.navigate', { context: browser.context, url, wait: 'complete' });
    const { result } = await browser.send('script.evaluate', { expression: caseFileProbe, target: { context: browser.context }, awaitPromise: true });
    assert.ok(result?.value, `${width}px: probe failed ${JSON.stringify(result)}`);
    const m = JSON.parse(result.value);
    assert.equal(m.rows, 50);
    assert.ok(m.pageHeight > m.viewport.height * 2, `${width}px: the full page scrolls, so a card below it would be off screen`);
    assert.equal(m.header, `Case ${ids.at(-1).slice(0, 8)}`);
    assert.ok(m.dialog.top >= 0 && m.dialog.bottom <= m.viewport.height && m.dialog.left >= 0 && m.dialog.right <= m.viewport.width,
      `${width}px: case file ${JSON.stringify(m.dialog)} outside the viewport ${JSON.stringify(m.viewport)}`);
    assert.ok(m.actions.bottom <= m.viewport.height, `${width}px: the action bar stays reachable`);
    assert.ok(m.overflow <= 0, `${width}px: the case file scrolls sideways by ${m.overflow}px`);
    assert.ok(m.image > 0, `${width}px: the image evidence shows a preview`);
    const [subject, moderator] = m.cards;
    if (width < 720) assert.ok(moderator.top >= subject.bottom, `${width}px: Who cards stack`);
    else assert.equal(Math.round(moderator.top), Math.round(subject.top), `${width}px: Who cards sit side by side`);
  }

  // Enlarged text on short/narrow viewports: unified dialog scrolling keeps case content and footer actions reachable.
  const enlargedBrowser = await launchFirefox(32);
  try {
    for (const [width, height] of [[360, 640], [667, 375]]) {
      await enlargedBrowser.send('browsingContext.setViewport', { context: enlargedBrowser.context, viewport: { width, height } });
      await enlargedBrowser.send('browsingContext.navigate', { context: enlargedBrowser.context, url, wait: 'complete' });
      const { type, result, exceptionDetails } = await enlargedBrowser.send('script.evaluate', {
        target: { context: enlargedBrowser.context },
        awaitPromise: true,
        expression: `(async () => {
          const wait = () => new Promise(resolve => setTimeout(resolve, 50));
          const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
          for (let i = 0; i < 200 && !document.querySelector('#hub-nav [data-hub="records"]'); i++) await wait();
          document.querySelector('#hub-nav [data-hub="records"]').click();
          for (let i = 0; i < 200 && !document.querySelector('#tabs [data-tab="cases"]'); i++) await wait();
          document.querySelector('#tabs [data-tab="cases"]').click();
          for (let i = 0; i < 200 && document.querySelectorAll('tbody tr').length < 50; i++) await wait();
          [...document.querySelectorAll('button[aria-label^="Open case"]')].at(-1).click();
          for (let i = 0; i < 200 && !document.querySelector('.case-view .case-who'); i++) await wait();
          await frame();
          const shell = document.querySelector('.sf-modal-shell');
          const body = shell.querySelector('.sf-modal-body');
          const removeBtn = [...shell.querySelectorAll('.sf-modal-footer button')].find(b => b.textContent.includes('Remove case record'));
          const shellRect = shell.getBoundingClientRect();
          const bodyHeight = body.getBoundingClientRect().height;
          shell.scrollTop = shell.scrollHeight;
          await frame();
          const removeRect = removeBtn.getBoundingClientRect();
          return JSON.stringify({
            viewport: { width: innerWidth, height: innerHeight },
            shellRect: shellRect.toJSON(),
            shellScrollHeight: shell.scrollHeight,
            shellClientHeight: shell.clientHeight,
            bodyHeight,
            removeRect: removeRect.toJSON(),
          });
        })()`,
      });
      assert.equal(type, 'success', exceptionDetails?.text);
      const m = JSON.parse(result.value);
      assert.ok(m.bodyHeight >= 100, `${width}×${height} @32px: case body must remain readable (${JSON.stringify(m)})`);
      assert.ok(m.shellScrollHeight > m.shellClientHeight, `${width}×${height} @32px: shell scrolls when dialog exceeds viewport`);
      assert.ok(m.removeRect.bottom <= m.shellRect.bottom + 1 && m.removeRect.bottom <= m.viewport.height + 1,
        `${width}×${height} @32px: Remove case record is reachable after scrolling (${JSON.stringify(m)})`);
    }
  } finally {
    await enlargedBrowser.close();
  }
});

test('text rule UI can save independent thresholds without generic escalation', async () => {
  const calls=[];
  const h=harness(async (url, options) => {
    if (options.method === 'PUT') calls.push(JSON.parse(options.body));
    return response({ settings:{}, rules:[], commands:[], log_channels:[], badwords:[] });
  });
  let modal=await h.app.editRule({name:'Text',rule_id:'repeat_text',effective:{enabled:true,dry_run:true,params:{mode:'exact_text',min_channels:3,window_secs:60,min_length:20},actions:[{action:'log'}]}});
  assert.equal(modal.querySelector('.escalation-step'), null, 'no strike ladder');
  assert.match(textOf(modal), /Minimum length/);
  await fire(findNode(modal,n=>n.textContent === 'Save'), 'click', {});
  assert.equal(calls[0].data.params.mode,'exact_text');
  assert.equal(calls[0].data.params.min_length,20);
  assert.equal(h.app.spamConfigured('repeat_text', calls[0].data),true);
  assert.match(textOf(h.app.ruleCard({name:'Text',rule_id:'repeat_text',effective:calls[0].data})), /dry-run/);
  modal = await h.app.editRule({name:'Text',rule_id:'repeat_text',effective:calls.at(-1).data});
  const toggle=findNode(modal,n=>n.localName==='label' && textOf(n).includes('Dry-run (log only)'));
  findNode(toggle,n=>n.localName==='input').checked=false;
  await fire(findNode(modal,n=>n.textContent==='Save'), 'click', {});
  assert.equal(calls.at(-1).data.dry_run,false);
  assert.deepEqual(calls.at(-1).data.actions.map(a=>a.action),['delete','ban']);
  const back=await h.app.editRule({name:'Text',rule_id:'repeat_text',effective:calls.at(-1).data});
  const backToggle=findNode(back,n=>n.localName==='label' && textOf(n).includes('Dry-run (log only)'));
  assert.equal(findNode(backToggle,n=>n.localName==='input').checked,false);
  findNode(backToggle,n=>n.localName==='input').checked=true;
  await fire(findNode(back,n=>n.textContent==='Save'), 'click', {});
  assert.equal(calls.at(-1).data.dry_run,true);
  assert.deepEqual(calls.at(-1).data.actions.map(a=>a.action),['log']);
});

test('image test UI rejects invalid thresholds before the API request', async () => {
  let sent=0;
  // Opening the editor reads picker names; only a save would mutate.
  const h=harness(async(url)=>{if (!url.endsWith('/server-names')) sent++;return response({});});
  const modal=await h.app.editRule({name:'Images',rule_id:'attachment_flood',effective:{enabled:true,params:{min_channels:1},actions:[]}});
  await fire(findNode(modal,n=>n.textContent === 'Save'), 'click', {});
  assert.equal(sent,0);
  assert.match(h.toast().textContent,/Channels must be/);
});
