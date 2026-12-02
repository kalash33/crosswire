import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount, type ComponentProps } from 'svelte';
import EditsList from './EditsList.svelte';
import { ruleNames, type DiffDto } from '../api/exchanges';

vi.mock('../api/client', () => ({
  apiGet: vi.fn(async () => ({
    version: 1,
    enabled: true,
    rules: [
      { id: '01JAAAAAAAAAAAAAAAAAAAAAAA', name: 'Strip CSP' },
      { id: '01JBBBBBBBBBBBBBBBBBBBBBBB', name: '<img src=x onerror=alert(1)>' },
    ],
    stats: {},
  })),
}));

const b64 = (s: string) => btoa(s);
const XSS = '<script>alert(1)</script>';

function diff(over: Partial<DiffDto> = {}): DiffDto {
  return {
    op: 'replace',
    span: { start: 4, end: 9 },
    before: b64('Hello'),
    after: b64('World'),
    reason: { 'match-replace': { rule: '01JAAAAAAAAAAAAAAAAAAAAAAA' } },
    ...over,
  };
}

describe('EditsList', () => {
  let cleanup: (() => void) | undefined;
  afterEach(() => {
    cleanup?.();
    cleanup = undefined;
    document.body.replaceChildren();
  });

  function render(props: ComponentProps<typeof EditsList>) {
    const target = document.createElement('div');
    document.body.append(target);
    const c = mount(EditsList, { target, props });
    flushSync();
    cleanup = () => unmount(c);
    return target;
  }

  it('shows reason, resolved rule name, op, span and before to after', () => {
    const t = render({ side: 'resp', diffs: [diff()], names: { '01JAAAAAAAAAAAAAAAAAAAAAAA': 'Strip CSP' } });
    const row = t.querySelector('[data-testid="edit-row"]')!;
    expect(row.textContent).toContain('match-replace');
    expect(row.textContent).toContain('Strip CSP');
    expect(row.textContent).toContain('replace');
    expect(row.textContent).toContain('4–9');
    expect(row.querySelector('[data-testid="edit-before"]')?.textContent).toBe('Hello');
    expect(row.querySelector('[data-testid="edit-after"]')?.textContent).toBe('World');
  });

  it('names an unknown rule id as a deleted rule', () => {
    const t = render({ side: 'req', diffs: [diff()], names: {} });
    expect(t.querySelector('[data-testid="edit-rule"]')?.textContent).toBe('deleted rule 01JAAAAAAAAAAAAAAAAAAAAAAA');
  });

  it('labels the other reasons', () => {
    const t = render({
      side: 'req',
      diffs: [
        diff({ reason: 'intercept-edit' }),
        diff({ reason: { custom: 'absolute-form' } }),
        diff({ reason: { 'intruder-position': 3 } }),
      ],
      names: {},
    });
    const reasons = Array.from(t.querySelectorAll('[data-testid="edit-reason"]')).map((e) => e.textContent);
    expect(reasons).toEqual(['intercept-edit', 'custom: absolute-form', 'intruder-position 3']);
  });

  it('shows the truncation notice for a diffs-truncated change', () => {
    const t = render({
      side: 'resp',
      diffs: [diff(), diff({ op: 'unknown', before: '', after: '', reason: { custom: 'diffs-truncated' } })],
      names: {},
    });
    expect(t.querySelector('[data-testid="edits-truncated"]')).not.toBeNull();
    expect(t.querySelectorAll('[data-testid="edit-row"]').length).toBe(1);
  });

  it('renders hostile bytes, rule names and reasons as inert text', () => {
    const t = render({
      side: 'resp',
      diffs: [
        diff({
          before: b64(XSS),
          after: b64(`${XSS}\r\n\x00\x85\\`),
          reason: { 'match-replace': { rule: '01JBBBBBBBBBBBBBBBBBBBBBBB' } },
        }),
        diff({ reason: { custom: XSS } }),
      ],
      names: { '01JBBBBBBBBBBBBBBBBBBBBBBB': '<img src=x onerror=alert(1)>' },
    });
    expect(t.querySelector('script')).toBeNull();
    expect(t.querySelector('img')).toBeNull();
    expect(t.querySelector('[data-testid="edit-before"]')?.textContent).toBe(XSS);
    expect(t.querySelector('[data-testid="edit-after"]')?.textContent).toBe(`${XSS}\\r\\n\\x00\\x85\\\\`);
    expect(t.textContent).toContain('<img src=x onerror=alert(1)>');
  });

  it('ruleNames maps rule ids to names', async () => {
    const names = await ruleNames();
    expect(names['01JAAAAAAAAAAAAAAAAAAAAAAA']).toBe('Strip CSP');
  });
});
