import { test, expect, type Page } from '@playwright/test';
import { mockApp, mockEvents, row } from './fixtures/app-mock';
import { XSS_CORPUS } from './fixtures/xss-corpus';
import { watch, liveProbe } from './fixtures/xss-detect';

// Match & replace view: an in-memory stand-in for GET/PUT /rules and
// PUT /rules/enabled. A PUT with a rule whose pattern is `BAD(` is refused with
// the real 422 envelope (`error.errors`), everything else is stored.

const ID1 = '01JD0000000000000000000001';
const ID2 = '01JD0000000000000000000002';

interface R {
  id: string; name: string; enabled: boolean; target: string;
  match: { type: string; pattern: string; case_insensitive: boolean };
  replace: string; applies_to: string; comment: string;
}
const rule = (id: string, over: Partial<R> = {}): R => ({
  id, name: `rule ${id.slice(-1)}`, enabled: true, target: 'response-body',
  match: { type: 'literal', pattern: 'a', case_insensitive: false },
  replace: 'b', applies_to: 'in-scope', comment: '', ...over,
});
const ZERO = { hits: 0, messages: 0, failed: 0, capped: 0, skipped: { too_large: 0, encoded: 0, streaming: 0, expect_continue: 0, budget: 0 } };

interface Server {
  enabled: boolean;
  rules: R[];
  loadError?: string;
  puts: { enabled: boolean; rules: R[] }[];
  enabledPuts: boolean[];
}

async function mockRules(page: Page, init: Partial<Server> = {}, rowIds: string[] = []): Promise<Server> {
  const s: Server = { enabled: true, rules: [rule(ID1), rule(ID2, { enabled: false })], puts: [], enabledPuts: [], ...init };
  await mockApp(page, { rows: () => rowIds.map((id) => row(id)) });
  await page.route(/\/api\/v1\/rules$/, (r) => {
    const req = r.request();
    if (req.method() === 'GET') {
      const stats: Record<string, unknown> = {};
      for (const x of s.rules) if (x.enabled) stats[x.id] = { ...ZERO, hits: 5, messages: 9, skipped: { ...ZERO.skipped, encoded: 12 } };
      return r.fulfill({
        status: 200,
        json: { format: 'crosswire.match-replace', version: 1, enabled: s.enabled, rules: s.rules, stats, ...(s.loadError ? { load_error: s.loadError } : {}) },
      });
    }
    const body = req.postDataJSON() as { enabled: boolean; rules: R[] };
    s.puts.push(body);
    const errors = body.rules
      .filter((x) => x.match.pattern === 'BAD(')
      .map((x) => ({ rule_id: x.id, field: 'match.pattern', code: 'regex_invalid', message: 'regex parse error: unclosed group' }));
    if (errors.length > 0) {
      return r.fulfill({ status: 422, json: { error: { code: 'rules_invalid', message: 'the rules were not saved: 1 rule error', errors } } });
    }
    s.rules = body.rules;
    s.enabled = body.enabled;
    s.loadError = undefined;
    return r.fulfill({ status: 200, body: '' });
  });
  await page.route(/\/api\/v1\/rules\/enabled$/, (r) => {
    if (s.loadError) {
      return r.fulfill({ status: 409, json: { error: { code: 'rules_load_error', message: 'the stored rules did not load' } } });
    }
    const b = r.request().postDataJSON() as { enabled: boolean };
    s.enabledPuts.push(b.enabled);
    s.enabled = b.enabled;
    return r.fulfill({ status: 200, body: '' });
  });
  return s;
}

const rows = (page: Page) => page.getByTestId('rule-row');

test('lists rules with counters, the disabled state and the status chip', async ({ page }) => {
  await mockRules(page);
  await page.goto('/rules');
  await expect(page.getByTestId('rules-view')).toBeVisible();
  await expect(rows(page)).toHaveCount(2);
  await expect(rows(page).nth(0)).toContainText('rule 1');
  await expect(rows(page).nth(0).getByTestId('rule-hits')).toHaveText('5');
  await expect(rows(page).nth(0).getByTestId('rule-skips')).toContainText('12');
  await expect(rows(page).nth(1)).toHaveAttribute('data-enabled', 'false');
  await expect(page.getByTestId('status-rules')).toHaveText('M&R: 1 active');
  await expect(page.getByTestId('nav-match-replace')).toBeVisible();
});

test('master switch calls PUT /rules/enabled and the chip follows', async ({ page }) => {
  const s = await mockRules(page);
  await page.goto('/rules');
  await expect(page.getByTestId('rules-state')).toHaveText('Match & replace is ON');
  await page.getByTestId('rules-master').focus();
  await page.keyboard.press('Space');
  await expect.poll(() => s.enabledPuts).toEqual([false]);
  await expect(page.getByTestId('rules-state')).toHaveText('Match & replace is OFF');
  await expect(page.getByTestId('status-rules')).toHaveCount(0);
});

test('create a rule from the menu, edit it, save, and the PUT carries the whole document', async ({ page }) => {
  const s = await mockRules(page);
  await page.goto('/rules');
  await page.getByTestId('rule-new').click();
  await page.getByTestId('new-blank').click();
  await expect(rows(page)).toHaveCount(3);
  await expect(page.getByTestId('rules-unsaved')).toBeVisible();
  await page.getByTestId('rule-name').fill('admin flag');
  await page.getByTestId('rule-target').selectOption('request-body');
  await page.getByTestId('rule-type-literal').click();
  await page.getByTestId('rule-pattern').fill('admin=false');
  await page.getByTestId('rule-replace').fill('admin=true');
  await page.getByTestId('rules-save').click();
  await expect.poll(() => s.puts.length).toBe(1);
  const put = s.puts[0];
  expect(put.rules.map((r) => r.id).slice(0, 2)).toEqual([ID1, ID2]);
  expect(put.rules[2]).toMatchObject({
    name: 'admin flag', enabled: false, target: 'request-body', applies_to: 'in-scope', replace: 'admin=true',
    match: { type: 'literal', pattern: 'admin=false' },
  });
  await expect(page.getByTestId('rules-unsaved')).toHaveCount(0);
});

test('edit marks the rule unsaved; Revert restores it', async ({ page }) => {
  await mockRules(page);
  await page.goto('/rules');
  await expect(page.getByTestId('rule-editor')).toBeVisible();
  await page.getByTestId('rule-name').fill('changed');
  await expect(page.getByTestId('rule-unsaved')).toBeVisible();
  await expect(rows(page).first()).toContainText('changed');
  await page.getByTestId('rule-revert').click();
  await expect(rows(page).first()).toContainText('rule 1');
  await expect(page.getByTestId('rule-unsaved')).toHaveCount(0);
});

test('a 422 shows the error under the field, keeps the edit, and clears once fixed', async ({ page }) => {
  const s = await mockRules(page);
  await page.goto('/rules');
  await page.getByTestId('rule-type-regex').click();
  await page.getByTestId('rule-pattern').fill('BAD(');
  await page.getByTestId('rules-save').click();
  const err = page.getByTestId('rule-error');
  await expect(err).toHaveText('regex parse error: unclosed group');
  await expect(err).toHaveAttribute('data-field', 'match.pattern');
  await expect(page.getByTestId('rule-pattern')).toHaveValue('BAD(');
  await expect(rows(page).first().getByTestId('rule-row-error')).toBeVisible();
  await page.getByTestId('rule-pattern').fill('ok');
  await expect(err).toHaveCount(0);
  await page.getByTestId('rules-save').click();
  await expect.poll(() => s.puts.length).toBe(2);
  expect(s.rules[0].match.pattern).toBe('ok');
});

test('reorder with the buttons and with the Alt+Arrow chords', async ({ page }) => {
  const s = await mockRules(page);
  await page.goto('/rules');
  await rows(page).nth(1).getByTestId('rule-select').click();
  await page.getByTestId('rule-up').click();
  await expect(rows(page).first()).toContainText('rule 2');
  await page.keyboard.press('Alt+ArrowDown');
  await expect(rows(page).first()).toContainText('rule 1');
  await page.keyboard.press('Alt+ArrowUp');
  await expect(rows(page).first()).toContainText('rule 2');
  await page.getByTestId('rules-save').click();
  await expect.poll(() => s.puts.length).toBe(1);
  expect(s.puts[0].rules.map((r) => r.id)).toEqual([ID2, ID1]);
});

test('the strip Accept-Encoding preset arrives disabled, in scope', async ({ page }) => {
  await mockRules(page);
  await page.goto('/rules');
  await page.getByTestId('rule-new').click();
  await page.getByTestId('new-strip-ae').click();
  await expect(page.getByTestId('rule-name')).toHaveValue('Strip Accept-Encoding (in scope)');
  await expect(page.getByTestId('rule-enabled')).not.toBeChecked();
  await expect(page.getByTestId('rule-applies')).toHaveValue('in-scope');
  await expect(page.getByTestId('rule-target')).toHaveValue('request-header');
});

test('a stored-rules load error is shown, and Reset replaces it', async ({ page }) => {
  const s = await mockRules(page, { enabled: false, rules: [], loadError: 'the stored rules could not be read: x' });
  await page.goto('/rules');
  await expect(page.getByTestId('rules-load-error')).toContainText('could not be read');
  await page.getByTestId('rules-master').focus();
  await page.keyboard.press('Space');
  await expect(page.getByTestId('rules-error')).toContainText('did not load');
  await page.getByTestId('rules-reset').click();
  await expect.poll(() => s.puts.length).toBe(1);
  await expect(page.getByTestId('rules-load-error')).toHaveCount(0);
});

test('a rules event while editing raises a conflict; reload takes the new set', async ({ page }) => {
  const s = await mockRules(page);
  const sockets = await mockEvents(page);
  await page.goto('/rules');
  await expect(rows(page)).toHaveCount(2);
  await page.getByTestId('rule-name').fill('mine');
  s.rules = [rule(ID1, { name: 'theirs' })];
  await expect.poll(() => sockets.length).toBeGreaterThan(0);
  sockets[sockets.length - 1].send(JSON.stringify({ type: 'rules', version: 2 }));
  await expect(page.getByTestId('rules-conflict')).toBeVisible();
  await expect(page.getByTestId('rule-name')).toHaveValue('mine');
  await page.getByTestId('rules-conflict-reload').click();
  await expect(rows(page)).toHaveCount(1);
  await expect(page.getByTestId('rule-name')).toHaveValue('theirs');
});

test('keyboard-only: Alt+N, type, Alt+E, save by Enter on the focused button', async ({ page }) => {
  const s = await mockRules(page);
  await page.goto('/rules');
  await expect(rows(page)).toHaveCount(2);
  await page.getByTestId('rule-select').first().focus();
  await page.keyboard.press('Alt+n');
  await expect(rows(page)).toHaveCount(3);
  await expect(page.getByTestId('rule-name')).toBeFocused();
  await page.keyboard.type('kbd rule');
  await page.keyboard.press('Tab'); // enabled checkbox is before name; move on to target
  await page.keyboard.press('Alt+e'); // inside a field: Alt chords still fire
  await expect(page.getByTestId('rule-enabled')).toBeChecked();
  await page.keyboard.press('Alt+e');
  await expect(page.getByTestId('rule-enabled')).not.toBeChecked();
  await page.getByTestId('rules-save').focus();
  await page.keyboard.press('Enter');
  await expect.poll(() => s.puts.length).toBe(1);
  expect(s.puts[0].rules[2].name).toBe('kbd rule');
});

test('hostile rule name, comment and pattern are inert text', async ({ page, baseURL }) => {
  const origin = new URL(baseURL!).origin;
  const violations = watch(page, origin);
  const evil = XSS_CORPUS.map((p) => p.value).join(' ');
  await mockRules(page, {
    rules: [rule(ID1, {
      name: evil, comment: evil,
      match: { type: 'regex', pattern: evil, case_insensitive: false },
      replace: evil,
    })],
  });
  await page.goto('/');
  await page.getByTestId('nav-match-replace').click();
  await expect(rows(page).first()).toContainText(XSS_CORPUS[0].value);
  await expect(page.getByTestId('rule-name')).toHaveValue(evil);
  await expect(page.getByTestId('rule-comment')).toHaveValue(evil);
  await page.mouse.move(5, 5);
  await page.mouse.move(300, 300);
  await page.keyboard.press('Tab');
  await page.waitForTimeout(400);
  const live = await liveProbe(page);
  expect(live.pwned).toBe(0);
  expect(live.injected).toBe(0);
  expect(violations).toEqual([]);
});

// ---- the test pane ----------------------------------------------------------

const EX = '01HZZZZZZZZZZZZZZZZZZZZTEST';
const b64 = (t: string) => Buffer.from(t, 'latin1').toString('base64');
const OUT = 'HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nbye-ok';

function testResult(over: Record<string, unknown> = {}) {
  return {
    output: b64(OUT),
    changes: [{ op: 'replace', start: 40, end: 46, reason: { 'match-replace': { rule: ID1 } } }],
    per_rule: [{ id: ID1, outcome: 'applied', hits: 1 }, { id: ID2, outcome: 'skipped', hits: 0, detail: 'encoded' }],
    elapsed_us: 210,
    truncated_input: false,
    changes_truncated: false,
    ...over,
  };
}

test('test pane: runs the draft on a recorded exchange and shows output, changes and outcomes', async ({ page }) => {
  await mockRules(page, {}, [EX]);
  const bodies: Record<string, any>[] = [];
  await page.route(/\/api\/v1\/rules\/test$/, (r) => {
    bodies.push(r.request().postDataJSON());
    return r.fulfill({ status: 200, json: testResult() });
  });
  await page.goto('/rules');
  await expect(page.getByTestId('test-exchange')).toHaveValue(EX);
  await page.getByTestId('rule-name').fill('draft name'); // unsaved: the draft is what runs
  await page.getByTestId('test-run').click();
  await expect(page.getByTestId('test-output').locator('.cm-content')).toContainText('bye-ok');
  await expect(page.getByTestId('test-change')).toHaveText('replace 40–46 · draft name');
  await expect(page.getByTestId('test-outcome')).toHaveText(['draft name: applied (1 hit)', 'rule 2: skipped (encoded)']);
  await expect(page.getByTestId('test-summary')).toContainText('1 change');
  expect(bodies[0].source).toEqual({ exchange: EX, side: 'response' });
  expect(bodies[0].only).toEqual([ID1]);
  expect(bodies[0].include_disabled).toBe(true);
  expect(bodies[0].rules.rules[0].name).toBe('draft name');
});

test('test pane: pasted raw message and Ctrl+Enter from a field; notices for truncation', async ({ page }) => {
  await mockRules(page);
  const bodies: Record<string, any>[] = [];
  await page.route(/\/api\/v1\/rules\/test$/, (r) => {
    bodies.push(r.request().postDataJSON());
    return r.fulfill({ status: 200, json: testResult({ truncated_input: true, changes_truncated: true }) });
  });
  await page.goto('/rules');
  await page.getByTestId('test-src-raw').click();
  await page.getByTestId('test-raw').fill('GET /x HTTP/1.1\nHost: a.example');
  await page.getByTestId('test-raw-kind').selectOption('request');
  await page.getByTestId('test-raw').focus();
  await page.keyboard.press('Control+Enter');
  await expect(page.getByTestId('test-output')).toBeVisible();
  await expect(page.getByTestId('test-truncated-input')).toBeVisible();
  await expect(page.getByTestId('test-changes-truncated')).toBeVisible();
  expect(Buffer.from(bodies[0].source.raw, 'base64').toString('latin1')).toBe('GET /x HTTP/1.1\r\nHost: a.example\r\n\r\n');
  expect(bodies[0].source.kind).toBe('request');
});

test('test pane: a refused draft shows the server message as text', async ({ page }) => {
  await mockRules(page, {}, [EX]);
  await page.route(/\/api\/v1\/rules\/test$/, (r) =>
    r.fulfill({
      status: 422,
      json: { error: { code: 'rules_invalid', message: 'the rules were not saved: 1 rule error', errors: [{ rule_id: ID1, field: 'match.pattern', code: 'regex_invalid', message: 'unclosed <b>group</b>' }] } },
    }),
  );
  await page.goto('/rules');
  await page.getByTestId('test-run').click();
  await expect(page.getByTestId('test-error')).toContainText('unclosed <b>group</b>');
  await expect(page.getByTestId('test-error').locator('b')).toHaveCount(0);
});

test('test pane: hostile output bytes, rule names and error text stay inert', async ({ page, baseURL }) => {
  const origin = new URL(baseURL!).origin;
  const violations = watch(page, origin);
  const evil = XSS_CORPUS.map((p) => p.value).join(' ');
  await mockRules(page, { rules: [rule(ID1, { name: evil })] }, [EX]);
  await page.route(/\/api\/v1\/rules\/test$/, (r) =>
    r.fulfill({
      status: 200,
      json: testResult({
        output: b64(`HTTP/1.1 200 OK\r\n\r\n${evil}`),
        per_rule: [{ id: ID1, outcome: 'failed', hits: 0, detail: evil }],
      }),
    }),
  );
  await page.goto('/');
  await page.getByTestId('nav-match-replace').click();
  await page.getByTestId('test-run').click();
  await expect(page.getByTestId('test-output').locator('.cm-content')).toContainText(XSS_CORPUS[0].value);
  await expect(page.getByTestId('test-outcome')).toContainText(XSS_CORPUS[1].value);
  await page.mouse.move(5, 5);
  await page.mouse.move(300, 300);
  await page.waitForTimeout(400);
  const live = await liveProbe(page);
  expect(live.pwned).toBe(0);
  expect(live.injected).toBe(0);
  expect(violations).toEqual([]);
});

// ---- import and export ----------------------------------------------------------

test('export is a static download link to the rules document', async ({ page }) => {
  await mockRules(page);
  await page.goto('/rules');
  const link = page.getByTestId('rules-export');
  await expect(link).toHaveAttribute('href', '/api/v1/rules/export');
  await expect(link).toHaveAttribute('download', /.+/);
});

test('import a Burp options file: rules arrive disabled, skips are listed with reasons', async ({ page }) => {
  const s = await mockRules(page);
  const posts: { document: Record<string, unknown>; mode: string }[] = [];
  await page.route(/\/api\/v1\/rules\/import$/, (r) => {
    const b = r.request().postDataJSON() as { document: Record<string, unknown>; mode: string };
    posts.push(b);
    s.rules = [...s.rules, rule('01JD0000000000000000000009', { name: 'from burp', enabled: false })];
    return r.fulfill({ status: 200, json: { imported: 1, skipped: [{ index: 1, reason: 'rule type "request param name" is not supported' }] } });
  });
  await page.goto('/rules');
  await page.getByTestId('rules-import-toggle').click();
  const burp = { proxy: { match_replace_rules: [{ rule_type: 'request_header', string_match: 'a', string_replace: 'b', enabled: true }] } };
  await page.getByTestId('rules-import-file').setInputFiles({
    name: 'user-options.json', mimeType: 'application/json', buffer: Buffer.from(JSON.stringify(burp)),
  });
  await page.getByTestId('rules-import-run').click();
  await expect(page.getByTestId('rules-import-summary')).toContainText('Imported 1 rule, skipped 1. All of them are disabled');
  // The server's index is 0-based; the list is 1-based, as `Burp rule N` names are.
  await expect(page.getByTestId('rules-import-skip')).toHaveText('Entry 2: rule type "request param name" is not supported');
  expect(posts[0].mode).toBe('append');
  expect(posts[0].document).toEqual(burp);
  await expect(page.getByTestId('rules-imported-note')).toContainText('disabled');
  await expect(rows(page)).toHaveCount(3);
  await expect(rows(page).nth(2)).toHaveAttribute('data-enabled', 'false');
  await expect(rows(page).nth(2)).toContainText('from burp');
});

test('import: replace mode warns and is sent, a refused file shows the reasons, a non-JSON file is not sent', async ({ page }) => {
  await mockRules(page);
  const posts: { mode: string }[] = [];
  await page.route(/\/api\/v1\/rules\/import$/, (r) => {
    posts.push(r.request().postDataJSON());
    return r.fulfill({
      status: 422,
      json: { error: { code: 'rules_invalid', message: 'the rules were not saved: 1 rule error', errors: [{ rule_id: ID1, field: 'match.pattern', code: 'regex_invalid', message: 'bad <i>x</i>' }] } },
    });
  });
  await page.goto('/rules');
  await page.getByTestId('rules-import-toggle').click();
  await page.getByTestId('import-mode-replace').click();
  await expect(page.getByTestId('import-replace-warning')).toBeVisible();

  await page.getByTestId('rules-import-file').setInputFiles({ name: 'bad.txt', mimeType: 'text/plain', buffer: Buffer.from('not json') });
  await page.getByTestId('rules-import-run').click();
  await expect(page.getByTestId('rules-import-error')).toContainText('not JSON');
  expect(posts).toHaveLength(0);

  await page.getByTestId('rules-import-file').setInputFiles({ name: 'r.json', mimeType: 'application/json', buffer: Buffer.from('{"version":1,"rules":[]}') });
  await page.getByTestId('rules-import-run').click();
  await expect(page.getByTestId('rules-import-error')).toContainText('bad <i>x</i>');
  await expect(page.getByTestId('rules-import-error').locator('i')).toHaveCount(0);
  expect(posts[0].mode).toBe('replace');
});

test('import: hostile skip reasons are inert text', async ({ page, baseURL }) => {
  const origin = new URL(baseURL!).origin;
  const violations = watch(page, origin);
  const evil = XSS_CORPUS.map((p) => p.value).join(' ');
  await mockRules(page);
  await page.route(/\/api\/v1\/rules\/import$/, (r) =>
    r.fulfill({ status: 200, json: { imported: 0, skipped: [{ index: 0, reason: evil }] } }),
  );
  await page.goto('/');
  await page.getByTestId('nav-match-replace').click();
  await page.getByTestId('rules-import-toggle').click();
  await page.getByTestId('rules-import-file').setInputFiles({ name: 'r.json', mimeType: 'application/json', buffer: Buffer.from('{}') });
  await page.getByTestId('rules-import-run').click();
  await expect(page.getByTestId('rules-import-skip')).toContainText(XSS_CORPUS[0].value);
  await page.mouse.move(5, 5);
  await page.mouse.move(300, 300);
  await page.waitForTimeout(400);
  const live = await liveProbe(page);
  expect(live.pwned).toBe(0);
  expect(live.injected).toBe(0);
  expect(violations).toEqual([]);
});
