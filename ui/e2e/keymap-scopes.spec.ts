import { test, expect, type Page } from '@playwright/test';
import { mockApp, mockEvents, row, RULES } from './fixtures/app-mock';

// V1 scoped keymap: the viewer's Find is a keymap action that shares Ctrl+F
// with Intercept's Forward, conflicts are per scope, and Settings and the `?`
// sheet group shortcuts by scope.

const ROW_ID = '01HZZZZZZZZZZZZZZZZZZZZKEY2';
const HELD_ID = '01HZZZZZZZZZZZZZZZZZZZZHELD';
const HELD_HEAD = 'POST /h HTTP/1.1\r\nHost: held.example\r\nContent-Length: 2\r\n\r\n';
const b64 = (s: string) => Buffer.from(s, 'latin1').toString('base64');

interface Harness {
  forwards: string[];
}

/** mockApp plus one openable exchange and one held request (counted forwards). */
async function mockKeys(page: Page): Promise<Harness> {
  const h: Harness = { forwards: [] };
  await mockApp(page, { rows: () => [row(ROW_ID)] });
  await mockEvents(page);
  const msg = (head: string) => ({
    kind: 'http1-raw', fidelity: 'raw',
    head: { type: 'http1-raw', bytes: b64(head), parser_version: 1 },
    diagnostics: [], body: { type: 'none' },
  });
  await page.route(/\/api\/v1\/exchanges\/[^/?]+$/, (r) =>
    r.fulfill({
      status: 200,
      json: {
        id: ROW_ID,
        request: msg('GET / HTTP/1.1\r\nHost: a.example\r\n\r\n'),
        response: msg('HTTP/1.1 200 OK\r\n\r\n'),
        scope_state: 'in', state: 'committed', tags: [], notes: '',
      },
    }),
  );
  await page.route(/\/api\/v1\/exchanges\/[^/]+\/body\/(req|resp)$/, (r) =>
    r.fulfill({ status: 404, json: { error: { code: 'not_found', message: 'no body' } } }),
  );
  await page.route(/\/api\/v1\/repeater\/tabs\/[^/]+$/, (r) => r.fulfill({ status: 200, body: '' }));
  await page.route(/\/api\/v1\/intercept$/, (r) =>
    r.fulfill({
      status: 200,
      json: {
        enabled: true,
        rules: RULES,
        held: [{ id: HELD_ID, host: 'held.example', kind: 'request', method: 'POST', path: '/h', size: 60, editable: true, tls: false, port: 80 }],
      },
    }),
  );
  await page.route(/\/api\/v1\/intercept\/held\/[^/]+\/forward$/, (r) => {
    h.forwards.push(r.request().url().split('/').slice(-2)[0]);
    return r.fulfill({ status: 200, body: '' });
  });
  await page.route(/\/api\/v1\/intercept\/held\/[^/]+\/head$/, (r) =>
    r.fulfill({ status: 200, contentType: 'application/octet-stream', body: Buffer.from(HELD_HEAD, 'latin1') }),
  );
  await page.route(/\/api\/v1\/intercept\/held\/[^/]+\/body$/, (r) =>
    r.fulfill({ status: 200, contentType: 'application/octet-stream', body: Buffer.from('ok', 'latin1') }),
  );
  return h;
}

const shortcutRow = (page: Page, action: string) =>
  page.getByTestId('settings-shortcuts').locator('tr', { has: page.getByTestId(`shortcut-change-${action}`) });

async function openResponse(page: Page) {
  await page.getByTestId('history-row').locator('td.open').first().click();
  await expect(page.getByTestId('detail-id')).toHaveText(ROW_ID);
  const side = page.getByTestId('detail-side-resp');
  if ((await side.count()) > 0) await side.click();
  return page.getByTestId('detail-response');
}

test('defaults: Ctrl+F finds in the viewer and forwards in Intercept', async ({ page }) => {
  const h = await mockKeys(page);
  await page.goto('/');
  const resp = await openResponse(page);
  await resp.getByTestId('detail-tab-raw').click();
  await resp.getByTestId('detail-viewer').focus();
  await page.keyboard.press('Control+KeyF');
  await expect(resp.getByTestId('detail-findbar-input')).toBeFocused();
  expect(h.forwards).toHaveLength(0);

  await page.getByTestId('nav-intercept').click();
  await expect(page.getByTestId('intercept-view')).toBeVisible();
  await expect(page.getByTestId('held-row')).toHaveCount(1);
  await page.getByTestId('held-row').first().focus();
  await expect(page.locator('.cm-content').first()).toContainText('POST /h');
  await page.keyboard.press('Control+KeyF');
  await expect.poll(() => h.forwards.length).toBe(1);
});

test('remapping Find updates the viewer hint and the new chord opens find', async ({ page }) => {
  await mockKeys(page);
  await page.goto('/settings');
  await page.getByTestId('shortcut-change-find').click();
  await page.keyboard.press('Control+Shift+KeyF');
  await expect(shortcutRow(page, 'find').locator('kbd')).toHaveText('Ctrl+Shift+F');
  await expect(page.getByTestId('shortcut-error-find')).toHaveCount(0);

  await page.getByTestId('nav-history').click();
  const resp = await openResponse(page);
  await expect(resp.getByTestId('detail-find')).toHaveAttribute(
    'title',
    'Find in message (Ctrl+Shift+F in the viewer)',
  );
  await resp.getByTestId('detail-tab-raw').click();
  await resp.getByTestId('detail-viewer').focus();
  await page.keyboard.press('Control+Shift+KeyF');
  await expect(resp.getByTestId('detail-findbar-input')).toBeFocused();
});

test('conflicts are per scope: a global chord clashes with Forward, disjoint scopes share', async ({ page }) => {
  await mockKeys(page);
  await page.goto('/settings');
  await page.getByTestId('shortcut-change-copy-raw').click();
  await page.keyboard.press('Control+KeyF');
  await expect(page.getByTestId('shortcut-error-copy-raw')).toHaveText(
    'Ctrl+F is already used by "Forward the held request (Intercept)" (Intercept).',
  );
  await page.keyboard.press('Escape');
  await expect(shortcutRow(page, 'copy-raw').locator('kbd')).toHaveText('Ctrl+Shift+S');

  // Drop is Intercept's; Send is the Repeater's: the scopes never overlap.
  await page.getByTestId('shortcut-change-send').click();
  await page.keyboard.press('Control+KeyD');
  await expect(shortcutRow(page, 'send').locator('kbd')).toHaveText('Ctrl+D');
  await expect(page.getByTestId('shortcut-error-send')).toHaveCount(0);
  await expect(shortcutRow(page, 'drop').locator('kbd')).toHaveText('Ctrl+D');
});

test('hints follow a remap: top-bar switch and the selection toolbar Send', async ({ page }) => {
  await mockKeys(page);
  await page.goto('/settings');
  const sw = page.getByTestId('topbar-intercept');
  await expect(sw).toHaveAttribute('title', 'Hold requests at the proxy (Ctrl+I)');
  await page.getByTestId('shortcut-change-toggle-intercept').click();
  await page.keyboard.press('Control+Alt+KeyI');
  await expect(sw).toHaveAttribute('title', 'Hold requests at the proxy (Ctrl+Alt+I)');
  await page.getByTestId('shortcut-change-send-to-repeater').click();
  await page.keyboard.press('Control+Shift+KeyE');
  await expect(shortcutRow(page, 'send-to-repeater').locator('kbd')).toHaveText('Ctrl+Shift+E');

  await page.getByTestId('nav-history').click();
  await page.getByTestId('history-row').locator('td.open').first().click();
  await expect(page.getByTestId('detail-id')).toHaveText(ROW_ID);
  await expect(
    page.getByTestId('selection-toolbar').getByTestId('send-to-repeater').locator('kbd'),
  ).toHaveText('Ctrl+Shift+E');
});

test('Settings groups shortcuts by scope in order', async ({ page }) => {
  await mockKeys(page);
  await page.goto('/settings');
  const groups = page.getByTestId('settings-shortcuts').locator('section[data-testid^="shortcut-group-"]');
  await expect(groups.locator('h3')).toHaveText([
    'Everywhere',
    'History',
    'Repeater',
    'Intercept',
    'Match & replace',
    'Message viewer',
  ]);
  const members: Record<string, string[]> = {
    global: ['send-to-repeater', 'toggle-intercept', 'decode-selection', 'copy-as-curl', 'copy-raw', 'show-shortcuts'],
    history: ['focus-search'],
    repeater: ['send', 'tab-next', 'tab-prev'],
    intercept: ['forward', 'drop', 'intercept-response'],
    rules: ['rule-new', 'rule-toggle', 'rule-move-up', 'rule-move-down', 'rule-test'],
    viewer: ['find'],
  };
  for (const [scope, actions] of Object.entries(members)) {
    const g = page.getByTestId(`shortcut-group-${scope}`);
    for (const a of actions) await expect(g.getByTestId(`shortcut-change-${a}`)).toHaveCount(1);
  }
});

test('a stored U2 chord that Find now shadows is flagged on the Find row', async ({ page }) => {
  await page.addInitScript(() =>
    localStorage.setItem(
      'crosswire.keymap',
      JSON.stringify({ forward: 'ctrl+alt+f', 'toggle-intercept': 'ctrl+f' }),
    ),
  );
  await mockKeys(page);
  await page.goto('/settings');
  await expect(shortcutRow(page, 'find').locator('kbd')).toHaveText('Ctrl+F');
  await expect(page.getByTestId('shortcut-shadow-find')).toBeVisible();
  await expect(page.getByTestId('shortcut-shadow-forward')).toHaveCount(0);
});

test('the ? sheet groups shortcuts by scope and lists the History list keys', async ({ page }) => {
  await mockKeys(page);
  await page.goto('/');
  await page.getByTestId('nav-scope').focus();
  await page.keyboard.press('?');
  const dialog = page.getByTestId('shortcuts-dialog');
  await expect(dialog).toBeVisible();
  await expect(dialog.locator('h3')).toHaveText([
    'Everywhere',
    'History',
    'Repeater',
    'Intercept',
    'Match & replace',
    'Message viewer',
    'History list',
  ]);
  await expect(dialog.locator('[data-testid="shortcut-group-viewer"] [data-action="find"]')).toContainText('Ctrl+F');
  const fixed = dialog.getByTestId('shortcut-fixed-row');
  await expect(fixed.first()).toBeVisible();
  // The keys History's list really handles (spec §3.1: Enter opens, Space
  // toggles the checkbox, Esc returns from search or the detail).
  await expect(fixed.locator('td.label')).toHaveText([
    'Next / previous row',
    'Open the row',
    'Select / unselect the row',
    'First / last loaded row',
    'Page up / down',
    'Back to the list from search or detail',
  ]);
  await expect(dialog.getByTestId('shortcut-group-history-list')).toContainText('Page Down');
});

test('with request and response side by side, Ctrl+F finds only in the focused viewer', async ({ page }) => {
  await page.setViewportSize({ width: 1800, height: 900 });
  await mockKeys(page);
  await page.goto('/');
  await page.getByTestId('history-row').locator('td.open').first().click();
  await expect(page.getByTestId('detail-id')).toHaveText(ROW_ID);
  // The layout follows the detail pane's own width: require side-by-side mode.
  await expect.poll(async () => (await page.getByTestId('history-detail').boundingBox())?.width ?? 0).toBeGreaterThanOrEqual(760);
  const req = page.getByTestId('detail-request');
  const resp = page.getByTestId('detail-response');
  await expect(req).toBeVisible();
  await expect(resp).toBeVisible();
  await req.getByTestId('detail-tab-raw').click();
  await resp.getByTestId('detail-tab-raw').click();

  await req.getByTestId('detail-viewer').focus();
  await page.keyboard.press('Control+KeyF');
  await expect(req.getByTestId('detail-findbar-input')).toBeFocused();
  await expect(resp.getByTestId('detail-findbar-input')).toHaveCount(0);

  // Reverse, from a fresh page so neither find bar is open.
  await page.reload();
  await page.getByTestId('history-row').locator('td.open').first().click();
  await expect(page.getByTestId('detail-id')).toHaveText(ROW_ID);
  await req.getByTestId('detail-tab-raw').click();
  await resp.getByTestId('detail-tab-raw').click();
  await resp.getByTestId('detail-viewer').focus();
  await page.keyboard.press('Control+KeyF');
  await expect(resp.getByTestId('detail-findbar-input')).toBeFocused();
  await expect(req.getByTestId('detail-findbar-input')).toHaveCount(0);
});

// `/` is the History-scoped, remappable "Focus the History search".
const historyRow = (page: Page) => page.getByTestId('history-row').first();
const searchSelection = (page: Page) =>
  page.getByTestId('history-search').evaluate((el) => {
    const i = el as HTMLInputElement;
    return { value: i.value, start: i.selectionStart, end: i.selectionEnd };
  });

test('/ on History focuses the search box and selects its text', async ({ page }) => {
  const errors: string[] = [];
  page.on('pageerror', (e) => errors.push(e.message));
  await mockKeys(page);
  await page.goto('/');
  const search = page.getByTestId('history-search');
  // A query that still matches the row, so the row stays focusable.
  await search.fill('a.ex');
  await historyRow(page).focus();
  await page.keyboard.press('/');
  await expect(search).toBeFocused();
  expect(await searchSelection(page)).toEqual({ value: 'a.ex', start: 0, end: 4 });
  expect(errors).toEqual([]);
});

test('/ typed in the search box or a filter field is a slash, not a shortcut', async ({ page }) => {
  await mockKeys(page);
  await page.goto('/');
  const search = page.getByTestId('history-search');
  await search.fill('a.example');
  await search.press('/');
  await expect(search).toBeFocused();
  await expect(search).toHaveValue('a.example/');

  const host = page.getByTestId('filter-host');
  if (!(await host.isVisible())) await page.getByTestId('filter-toggle').click();
  await host.click();
  await page.keyboard.type('x/y');
  await expect(host).toBeFocused();
  await expect(host).toHaveValue('x/y');
  await expect(search).toHaveValue('a.example/');
});

test('/ inside the column menu does nothing', async ({ page }) => {
  await mockKeys(page);
  await page.goto('/');
  await page.getByTestId('column-picker').click();
  const menu = page.getByTestId('column-menu');
  await expect(menu).toBeVisible();
  const item = menu.getByRole('menuitem').first();
  await item.focus();
  await page.keyboard.press('/');
  await expect(page.getByTestId('history-search')).not.toBeFocused();
  await expect(item).toBeFocused();
});

test('remapping Focus-search to Alt+/ makes / inert and Alt+/ focus the search', async ({ page }) => {
  await mockKeys(page);
  await page.goto('/settings');
  await expect(shortcutRow(page, 'focus-search').locator('kbd')).toHaveText('/');
  await page.getByTestId('shortcut-change-focus-search').click();
  await page.keyboard.press('Alt+Slash');
  await expect(page.getByTestId('shortcut-error-focus-search')).toHaveCount(0);
  await expect(shortcutRow(page, 'focus-search').locator('kbd')).toHaveText('Alt+/');

  await page.getByTestId('nav-history').click();
  const search = page.getByTestId('history-search');
  await historyRow(page).focus();
  await page.keyboard.press('/');
  await expect(historyRow(page)).toBeFocused();
  await expect(search).not.toBeFocused();
  await page.keyboard.press('Alt+Slash');
  await expect(search).toBeFocused();
});

test('rules chords: Alt+N does nothing outside Match & replace, and conflicts are per scope', async ({ page }) => {
  await mockKeys(page);
  await page.goto('/');
  await page.keyboard.press('Alt+n');
  await expect(page.getByTestId('rules-view')).toHaveCount(0);

  await page.goto('/settings');
  // Ctrl+R is the global Send to Repeater: co-active with every scope.
  await page.getByTestId('shortcut-change-rule-new').click();
  await page.keyboard.press('Control+KeyR');
  await expect(page.getByTestId('shortcut-error-rule-new')).toContainText('already used by "Send to Repeater"');
  await page.keyboard.press('Escape');
  // Ctrl+F is Forward's (Intercept) and Find's (viewer): both disjoint from rules.
  await page.getByTestId('shortcut-change-rule-test').click();
  await page.keyboard.press('Control+KeyF');
  await expect(shortcutRow(page, 'rule-test').locator('kbd')).toHaveText('Ctrl+F');
  await expect(page.getByTestId('shortcut-error-rule-test')).toHaveCount(0);
});
