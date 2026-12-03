import { test, expect, type Page } from '@playwright/test';
import { XSS_CORPUS } from './fixtures/xss-corpus';
import { watch, liveProbe } from './fixtures/xss-detect';
import { mockApp, row } from './fixtures/app-mock';
import { inertText } from '../src/lib/components/edits';

// Match-and-replace half of the XSS gate. Rules can arrive from a hostile
// project or import, and rule hits record captured bytes as diffs, so every
// corpus payload is seeded, one by one, into each rules surface: the rule
// name, pattern, replacement and comment (list and editor), the rule-test
// output bytes, change list and per-rule outcomes, and the history "Edits"
// before/after bytes and rule names. Nothing may execute, navigate, request
// off origin or become an element.

const enc = new TextEncoder();
const b64 = (s: string) => Buffer.from(enc.encode(s)).toString('base64');
// One ULID-shaped id per payload (26 chars, Crockford alphabet).
const idFor = (i: number) => `01JX${String(i).padStart(22, '0')}`;
const MATCH_SHOWN = 90; // Rules.svelte `SHOWN`
const EX = '01HZZZZZZZZZZZZZZZZZZZXSSR';

interface R {
  id: string; name: string; enabled: boolean; target: string;
  match: { type: string; pattern: string; case_insensitive: boolean };
  replace: string; applies_to: string; comment: string;
}

const HOSTILE: R[] = XSS_CORPUS.map((p, i) => ({
  id: idFor(i),
  name: p.value,
  enabled: i % 2 === 0,
  target: i % 2 === 0 ? 'response-body' : 'request-header',
  match: { type: i % 2 === 0 ? 'literal' : 'regex', pattern: p.value, case_insensitive: false },
  replace: p.value,
  applies_to: 'in-scope',
  comment: p.value,
}));

async function mockRules(page: Page) {
  await mockApp(page, { rows: () => [row(EX)] });
  await page.route(/\/api\/v1\/rules$/, (r) =>
    r.fulfill({
      status: 200,
      json: { format: 'crosswire.match-replace', version: 1, enabled: true, rules: HOSTILE, stats: {} },
    }),
  );
}

async function settle(page: Page) {
  await page.mouse.move(5, 5);
  await page.mouse.move(300, 300);
  await page.keyboard.press('Tab');
  await page.waitForTimeout(300);
}

async function assertInert(page: Page, violations: string[], startUrl: string, what: string) {
  const live = await liveProbe(page);
  expect(live.pwned, what).toBe(0);
  expect(live.injected, what).toBe(0);
  expect(page.url(), what).toBe(startUrl);
  expect(violations, what).toEqual([]);
}

test.describe('detector self-test (the harness can fail)', () => {
  // Same proof as xss-corpus.spec.ts: the listeners catch execution on a
  // throwaway page, never through a production render path.
  test('catches a dialog, an off-origin request and a navigation', async ({ page, baseURL }) => {
    const origin = new URL(baseURL!).origin;
    await page.route('http://evil.invalid/**', (r) => r.abort());
    await page.route('http://nav.invalid/**', (r) =>
      r.fulfill({ status: 200, contentType: 'text/html', body: '<!doctype html><title>x</title>' }),
    );
    await page.goto('/e2e/fixture/index.html');
    const violations = watch(page, origin);
    await page.evaluate(() => {
      const img = document.createElement('img');
      img.setAttribute('onerror', 'alert(1)');
      img.src = 'http://evil.invalid/x.png';
      document.body.appendChild(img);
    });
    await expect.poll(() => violations.some((v) => v.startsWith('dialog'))).toBe(true);
    await expect.poll(() => violations.some((v) => v.startsWith('off-origin request:'))).toBe(true);
    await page.evaluate(() => { location.href = 'http://nav.invalid/nav'; });
    await expect.poll(() => violations.some((v) => v.startsWith('navigated away'))).toBe(true);
  });
});

test('every payload as rule name, pattern, replacement and comment is inert text', async ({ page, baseURL }) => {
  test.setTimeout(120_000);
  const origin = new URL(baseURL!).origin;
  await mockRules(page);
  const violations = watch(page, origin);
  await page.goto('/');
  await page.getByTestId('nav-match-replace').click();
  const startUrl = page.url();
  const rows = page.getByTestId('rule-row');
  await expect(rows).toHaveCount(XSS_CORPUS.length);

  for (let i = 0; i < XSS_CORPUS.length; i++) {
    const p = XSS_CORPUS[i];
    const r = rows.nth(i);
    await expect(r.getByTestId('rule-select'), p.name).toHaveText(p.value, { useInnerText: false });
    // The Match column clips long patterns; the clipped prefix is still literal text.
    await expect(r.locator('td.match code'), p.name).toContainText(p.value.slice(0, MATCH_SHOWN), {
      useInnerText: false,
    });
    await r.getByTestId('rule-select').click();
    await expect(page.getByTestId('rule-editor')).toHaveAttribute('data-rule-id', HOSTILE[i].id);
    await expect(page.getByTestId('rule-name'), p.name).toHaveValue(p.value);
    await expect(page.getByTestId('rule-pattern'), p.name).toHaveValue(p.value);
    await expect(page.getByTestId('rule-replace'), p.name).toHaveValue(p.value);
    await expect(page.getByTestId('rule-comment'), p.name).toHaveValue(p.value);
    await assertInert(page, violations, startUrl, p.name);
  }
  await settle(page);
  await assertInert(page, violations, startUrl, 'after interaction');
});

test('every payload as rule-test output bytes, change and outcome text is inert', async ({ page, baseURL }) => {
  test.setTimeout(120_000);
  const origin = new URL(baseURL!).origin;
  await mockRules(page);
  let current = 0;
  await page.route(/\/api\/v1\/rules\/test$/, (r) => {
    const p = XSS_CORPUS[current].value;
    const id = HOSTILE[current].id;
    return r.fulfill({
      status: 200,
      json: {
        output: b64(`HTTP/1.1 200 OK\r\nX-Rule: ${p}\r\n\r\n${p}`),
        changes: [{ op: 'replace', start: 0, end: 5, reason: { 'match-replace': { rule: id } } }],
        per_rule: [{ id, outcome: 'failed', hits: 0, detail: p }],
        elapsed_us: 10,
        truncated_input: false,
        changes_truncated: false,
      },
    });
  });
  const violations = watch(page, origin);
  await page.goto('/');
  await page.getByTestId('nav-match-replace').click();
  const startUrl = page.url();
  await expect(page.getByTestId('test-exchange')).toHaveValue(EX);

  for (let i = 0; i < XSS_CORPUS.length; i++) {
    const p = XSS_CORPUS[i];
    current = i;
    await page.getByTestId('test-run').click();
    await expect(page.getByTestId('test-change'), p.name).toHaveText(`replace 0–5 · ${p.value}`, { useInnerText: false });
    await expect(page.getByTestId('test-outcome'), p.name).toHaveText(`${p.value}: failed (${p.value})`, {
      useInnerText: false,
    });
    await expect(page.getByTestId('test-output').locator('.cm-content'), p.name).toContainText(p.value);
    await assertInert(page, violations, startUrl, p.name);
  }
  await settle(page);
  await assertInert(page, violations, startUrl, 'after interaction');
});

test('every payload as history diff bytes and rule name is inert', async ({ page, baseURL }) => {
  const origin = new URL(baseURL!).origin;
  const HEAD = 'HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n';
  const REQ = 'GET / HTTP/1.1\r\nHost: a.example\r\n\r\n';
  const diffs = XSS_CORPUS.map((p, i) => ({
    op: 'replace',
    span: { start: 0, end: 1 },
    before: b64(p.value),
    after: b64(`${p.value}\r\n${p.value}`),
    reason: { 'match-replace': { rule: HOSTILE[i].id } },
  }));
  const detail = {
    id: EX,
    request: {
      kind: 'http1-raw', fidelity: 'raw',
      head: { type: 'http1-raw', bytes: b64(REQ), parser_version: 1 },
      diagnostics: [], body: { type: 'none' }, diffs,
    },
    response: {
      kind: 'http1-raw', fidelity: 'raw',
      head: { type: 'http1-raw', bytes: b64(HEAD), parser_version: 1 },
      diagnostics: [], body: { type: 'none' }, diffs,
    },
    scope_state: 'in', state: 'committed', tags: [], notes: '',
  };
  await mockRules(page);
  await page.route(/\/api\/v1\/exchanges\/[^/?]+$/, (r) => r.fulfill({ status: 200, json: detail }));
  const violations = watch(page, origin);
  await page.goto('/');
  const startUrl = page.url();
  await page.getByTestId('history-row').first().click();
  await expect(page.getByTestId('edits-section')).toBeVisible();
  await page.getByTestId('edits-summary').click();

  for (const side of ['req', 'resp'] as const) {
    const list = page.getByTestId(`edits-${side}`);
    await expect(list.getByTestId('edit-row')).toHaveCount(XSS_CORPUS.length);
    for (let i = 0; i < XSS_CORPUS.length; i++) {
      const p = XSS_CORPUS[i];
      const item = list.getByTestId('edit-row').nth(i);
      await expect(item.getByTestId('edit-rule'), p.name).toHaveText(p.value, { useInnerText: false });
      await expect(item.getByTestId('edit-before'), p.name).toHaveText(inertText(enc.encode(p.value)), {
        useInnerText: false,
      });
      await expect(item.getByTestId('edit-after'), p.name).toHaveText(
        inertText(enc.encode(`${p.value}\r\n${p.value}`)),
        { useInnerText: false },
      );
      await item.locator('details.hex summary').click();
      await expect(item.getByTestId('edit-before-hex')).toBeVisible();
    }
  }
  await settle(page);
  await assertInert(page, violations, startUrl, 'history edits');
});
