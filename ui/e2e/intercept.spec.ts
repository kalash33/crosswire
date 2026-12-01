import { test, expect, type Page } from '@playwright/test';

// No backend: `vite preview` serves the bundle; every API call is mocked.

const COUNTS = {
  bytes_inline: 0, bytes_packs: 0, committed: 0, error: 0, exchanges: 0,
  history: 0, intruder: 0, markers: 0, repeater: 0,
};
const RULES = {
  skip_extensions: ['png'],
  skip_out_of_scope: false,
  overflow: 'forward-newest',
  on_timeout: 'forward',
  skip_mime_types: ['image/', 'font/'],
  hold_responses: false,
  response_on_timeout: 'forward',
};
const ID_A = '01HZZZZZZZZZZZZZZZZZZZZZAA';
const ID_B = '01HZZZZZZZZZZZZZZZZZZZZZBB';
const HEAD = 'POST /a HTTP/1.1\r\nHost: a.test\r\nContent-Length: 3\r\n\r\n';
const BODY = 'abc';
const ID_R = '01HZZZZZZZZZZZZZZZZZZZZZRR';
const ID_S = '01HZZZZZZZZZZZZZZZZZZZZZSS';
const RESP_HEAD = 'HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 5\r\n\r\n';
const RESP_BODY = 'hello';

interface Harness {
  forwards: { id: string; body: string | null }[];
  drops: string[];
  rulesPuts: unknown[];
  enabledPuts: unknown[];
}

async function mockApi(page: Page, held: unknown[]): Promise<Harness> {
  const h: Harness = { forwards: [], drops: [], rulesPuts: [], enabledPuts: [] };
  let enabled = false;
  await page.route('**/api/v1/counts', (r) => r.fulfill({ status: 200, json: COUNTS }));
  await page.route('**/api/v1/scope', (r) => r.fulfill({ status: 200, json: { include: [], exclude: [] } }));
  await page.route(/\/api\/v1\/repeater\/tabs/, (r) => r.fulfill({ status: 200, json: [] }));
  await page.route(/\/api\/v1\/intercept$/, (r) =>
    r.fulfill({ status: 200, json: { enabled, rules: RULES, held: enabled ? held : [] } }),
  );
  await page.route(/\/api\/v1\/intercept\/enabled$/, (r) => {
    const b = r.request().postDataJSON() as { enabled: boolean };
    h.enabledPuts.push(b);
    enabled = b.enabled;
    r.fulfill({ status: 200, body: '' });
  });
  await page.route(/\/api\/v1\/intercept\/rules$/, (r) => {
    h.rulesPuts.push(r.request().postDataJSON());
    r.fulfill({ status: 200, body: '' });
  });
  await page.route(/\/api\/v1\/intercept\/held\/[^/]+\/forward$/, (r) => {
    const id = r.request().url().split('/').slice(-2)[0];
    h.forwards.push({ id, body: r.request().postData() });
    r.fulfill({ status: 200, body: '' });
  });
  await page.route(/\/api\/v1\/intercept\/held\/[^/]+\/drop$/, (r) => {
    h.drops.push(r.request().url().split('/').slice(-2)[0]);
    r.fulfill({ status: 200, body: '' });
  });
  const isResp = (url: string) => url.includes(ID_R);
  await page.route(/\/api\/v1\/intercept\/held\/[^/]+\/head$/, (r) =>
    r.fulfill({
      status: 200,
      contentType: 'application/octet-stream',
      body: Buffer.from(isResp(r.request().url()) ? RESP_HEAD : HEAD, 'latin1'),
    }),
  );
  await page.route(/\/api\/v1\/intercept\/held\/[^/]+\/body$/, (r) => {
    if (isResp(r.request().url())) {
      return r.fulfill({ status: 200, contentType: 'application/octet-stream', body: Buffer.from(RESP_BODY, 'latin1') });
    }
    if (r.request().url().includes(ID_B)) {
      return r.fulfill({ status: 404, json: { error: { code: 'not_found', message: 'no body' } } });
    }
    return r.fulfill({ status: 200, contentType: 'application/octet-stream', body: Buffer.from(BODY, 'latin1') });
  });
  return h;
}

const A = {
  id: ID_A, kind: 'request', host: 'a.test', method: 'POST', path: '/a', size: 60, editable: true, tls: false, port: 80,
};
const B = {
  id: ID_B, kind: 'request', host: 'b.test', method: 'POST', path: '/b', size: 9999999, editable: false, tls: false, port: 80,
};
const R = {
  id: ID_R, kind: 'response', host: 'a.test', method: 'GET', path: '/page', status: 200, content_encoding: 'gzip',
  size: 5, editable: true, tls: true, port: 443,
};
// An HTTPS request held for a non-default upstream port.
const S = {
  id: ID_S, kind: 'request', host: 's.test', method: 'GET', path: '/secure', size: 0, editable: true, tls: true, port: 8443,
};

async function openIntercept(page: Page) {
  await page.goto('/');
  await expect(page.getByTestId('app-shell')).toBeVisible();
  await page.getByTestId('nav-intercept').click();
  await expect(page.getByTestId('intercept-view')).toBeVisible();
}

test('toggle on from the status bar shows the held list; edit + forward posts edited head', async ({ page }) => {
  const h = await mockApi(page, [A]);
  await openIntercept(page);
  await expect(page.getByTestId('status-intercept')).toContainText('OFF');
  await expect(page.getByTestId('held-row')).toHaveCount(0);

  await page.getByTestId('intercept-toggle').click();
  await expect.poll(() => h.enabledPuts).toEqual([{ enabled: true }]);
  // Hold arrives via an event-driven refresh in production; here re-GET via reload of view.
  await page.getByTestId('nav-history').click();
  await page.getByTestId('nav-intercept').click();
  await expect(page.getByTestId('held-row')).toHaveCount(1);
  await expect(page.getByTestId('held-row')).toContainText('/a');

  const content = page.locator('.cm-content').first();
  await expect(content).toContainText('POST /a HTTP/1.1');
  await content.click();
  // Move the caret to the end of the document (the body tail) deterministically
  // across platforms: select-all, then collapse the selection to its right edge.
  // A doc-end key chord (Mod-ArrowDown/End) is not honoured identically on
  // headless-Linux Chromium, which would land the edit in the head.
  await page.keyboard.press('ControlOrMeta+a');
  await page.keyboard.press('ArrowRight');
  await page.keyboard.type('X');

  await page.getByTestId('forward').click();
  await expect.poll(() => h.forwards.length).toBe(1);
  const fb = JSON.parse(h.forwards[0].body!) as { head: string; body?: string };
  const head = Buffer.from(fb.head, 'base64').toString('latin1');
  // An edited body always travels with the (re-sent) head.
  expect(head).toBe(HEAD);
  expect(Buffer.from(fb.body!, 'base64').toString('latin1')).toBe(BODY + 'X');
});

test('unedited forward posts no body (original bytes)', async ({ page }) => {
  const h = await mockApi(page, [A]);
  await openIntercept(page);
  await page.getByTestId('intercept-toggle').click();
  await page.getByTestId('nav-history').click();
  await page.getByTestId('nav-intercept').click();
  await expect(page.getByTestId('held-row')).toHaveCount(1);
  await expect(page.locator('.cm-content').first()).toContainText('POST /a');
  await page.getByTestId('forward').click();
  await expect.poll(() => h.forwards.length).toBe(1);
  expect(h.forwards[0].body === null || h.forwards[0].body === '').toBe(true);
});

test('a non-editable item is read-only with the badge and forwards the original', async ({ page }) => {
  const h = await mockApi(page, [B]);
  await openIntercept(page);
  await page.getByTestId('intercept-toggle').click();
  await page.getByTestId('nav-history').click();
  await page.getByTestId('nav-intercept').click();
  await expect(page.getByTestId('not-editable-badge')).toBeVisible();
  const content = page.locator('.cm-content').first();
  await expect(content).toContainText('POST /a');
  await expect(content).toHaveAttribute('contenteditable', 'false');
  await page.getByTestId('forward').click();
  await expect.poll(() => h.forwards.length).toBe(1);
  expect(h.forwards[0].id).toBe(ID_B);
  expect(h.forwards[0].body === null || h.forwards[0].body === '').toBe(true);
});

test('rules editor round-trips a RulesDto PUT', async ({ page }) => {
  const h = await mockApi(page, []);
  await openIntercept(page);
  await page.getByText('Rules', { exact: true }).click();
  await expect(page.getByTestId('rules-skip-ext')).toHaveValue('png');
  await page.getByTestId('rules-skip-ext').fill('png, .jpg css');
  await page.getByTestId('rules-skip-oos').check();
  await page.getByTestId('rules-overflow').selectOption('forward-oldest');
  await page.getByTestId('rules-timeout').selectOption('respond-504');
  await page.getByTestId('rules-save').click();
  await expect.poll(() => h.rulesPuts.length).toBe(1);
  expect(h.rulesPuts[0]).toEqual({
    skip_extensions: ['png', 'jpg', 'css'],
    skip_out_of_scope: true,
    overflow: 'forward-oldest',
    on_timeout: 'respond-504',
    skip_mime_types: ['image/', 'font/'],
    hold_responses: false,
    response_on_timeout: 'forward',
  });
});

test('rules editor round-trips the response fields', async ({ page }) => {
  const h = await mockApi(page, []);
  await openIntercept(page);
  await page.getByText('Rules', { exact: true }).click();
  await expect(page.getByTestId('rules-skip-mime')).toHaveValue('image/, font/');
  await page.getByTestId('rules-skip-mime').fill('image/ text/css');
  await page.getByTestId('rules-hold-responses').check();
  await page.getByTestId('rules-response-timeout').selectOption('drop');
  await page.getByTestId('rules-save').click();
  await expect.poll(() => h.rulesPuts.length).toBe(1);
  expect(h.rulesPuts[0]).toMatchObject({
    skip_extensions: ['png'],
    skip_mime_types: ['image/', 'text/css'],
    hold_responses: true,
    response_on_timeout: 'drop',
  });
});

async function showHeld(page: Page) {
  await page.getByTestId('intercept-toggle').click();
  await page.getByTestId('nav-history').click();
  await page.getByTestId('nav-intercept').click();
}

test('a held response shows RESP and its status, edits and forwards head and body', async ({ page }) => {
  const h = await mockApi(page, [R]);
  await openIntercept(page);
  await showHeld(page);
  const row = page.getByTestId('held-row');
  await expect(row).toHaveCount(1);
  await expect(row).toHaveAttribute('data-kind', 'response');
  await expect(row).toContainText('RESP');
  await expect(row).toContainText('200');
  // Responses have no repeater replay and no "intercept its response" control.
  await expect(page.getByTestId('to-repeater')).toHaveCount(0);
  await expect(page.getByTestId('intercept-response')).toHaveCount(0);
  await expect(page.getByTestId('held-chips')).toContainText('Content-Encoding: gzip, edits apply to encoded bytes');

  const content = page.locator('.cm-content').first();
  await expect(content).toContainText('HTTP/1.1 200 OK');
  await content.click();
  await page.keyboard.press('ControlOrMeta+a');
  await page.keyboard.press('ArrowRight');
  await page.keyboard.type('!');
  await page.getByTestId('forward').click();
  await expect.poll(() => h.forwards.length).toBe(1);
  const fb = JSON.parse(h.forwards[0].body!) as Record<string, string>;
  expect(Buffer.from(fb.head, 'base64').toString('latin1')).toBe(RESP_HEAD);
  expect(Buffer.from(fb.body, 'base64').toString('latin1')).toBe(RESP_BODY + '!');
  expect('intercept_response' in fb).toBe(false);
});

test('a held response can be dropped', async ({ page }) => {
  const h = await mockApi(page, [R]);
  await openIntercept(page);
  await showHeld(page);
  await expect(page.getByTestId('held-row')).toHaveCount(1);
  await page.getByTestId('drop').click();
  await expect.poll(() => h.drops).toEqual([ID_R]);
});

test('Alt+R toggles Intercept response on a held request and Forward sends the flag', async ({ page }) => {
  const h = await mockApi(page, [A]);
  await openIntercept(page);
  await showHeld(page);
  await expect(page.getByTestId('held-row')).toHaveCount(1);
  const box = page.getByTestId('intercept-response');
  await expect(box).not.toBeChecked();
  await expect(page.locator('.cm-content').first()).toContainText('POST /a');
  await page.locator('.cm-content').first().click();
  await page.keyboard.press('Alt+r');
  await expect(box).toBeChecked();
  await page.keyboard.press('Alt+r');
  await expect(box).not.toBeChecked();
  await page.keyboard.press('Alt+r');
  await expect(box).toBeChecked();
  await page.getByTestId('forward').click();
  await expect.poll(() => h.forwards.length).toBe(1);
  expect(JSON.parse(h.forwards[0].body!)).toEqual({ intercept_response: true });
});

test('send to Repeater from an HTTPS hold keeps the hold port and turns TLS on', async ({ page }) => {
  await mockApi(page, [S]);
  await openIntercept(page);
  await showHeld(page);
  await expect(page.getByTestId('held-row')).toHaveCount(1);
  await expect(page.locator('.cm-content').first()).toContainText('POST /a');
  await page.getByTestId('to-repeater').click();
  await expect(page.getByTestId('repeater-view')).toBeVisible();
  await expect(page.getByTestId('conn-host')).toHaveValue('s.test');
  await expect(page.getByTestId('conn-port')).toHaveValue('8443');
  await expect(page.getByTestId('conn-tls')).toBeChecked();
});

test('Copy raw copies the EDITED bytes, by button and by chord', async ({ page }) => {
  await page.addInitScript(() => {
    (window as unknown as { __clip: string[] }).__clip = [];
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText: async (t: string) => void (window as unknown as { __clip: string[] }).__clip.push(t) },
    });
  });
  await mockApi(page, [A]);
  await openIntercept(page);
  await page.getByTestId('intercept-toggle').click();
  await page.getByTestId('nav-history').click();
  await page.getByTestId('nav-intercept').click();
  await expect(page.getByTestId('held-row')).toHaveCount(1);
  // The inline editor button is gone; the toolbar one carries the chord hint.
  await expect(page.locator('[data-testid="copy-raw"]')).toHaveCount(1);
  await expect(page.getByTestId('copy-raw')).toContainText('Ctrl+Shift+S');

  const content = page.locator('.cm-content').first();
  await expect(content).toContainText('POST /a HTTP/1.1');
  await content.click();
  await page.keyboard.press('ControlOrMeta+a');
  await page.keyboard.press('ArrowRight');
  await page.keyboard.type('X');

  const clip = () => page.evaluate(() => (window as unknown as { __clip: string[] }).__clip);
  await page.getByTestId('copy-raw').click();
  await expect.poll(async () => (await clip()).length).toBe(1);
  expect((await clip())[0]).toBe(HEAD + BODY + 'X');
  await page.keyboard.press('Control+Shift+S');
  await expect.poll(async () => (await clip()).length).toBe(2);
  expect((await clip())[1]).toBe(HEAD + BODY + 'X');
});
