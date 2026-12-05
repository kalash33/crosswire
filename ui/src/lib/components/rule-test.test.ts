import { describe, expect, it } from 'vitest';
import { buildTestBody, rawToBase64, describeChange, describeOutcome } from './rule-test';
import type { DraftRule } from '../stores/rules.svelte';

const R: DraftRule = {
  id: '01JD0000000000000000000001', name: 'n', enabled: false, target: 'response-body',
  match: { type: 'literal', pattern: 'a', case_insensitive: false }, replace: 'b', applies_to: 'in-scope', comment: '',
};

describe('rawToBase64', () => {
  it('turns pasted LF text into CRLF and terminates the head', () => {
    const b = atob(rawToBase64('GET / HTTP/1.1\nHost: a'));
    expect(b).toBe('GET / HTTP/1.1\r\nHost: a\r\n\r\n');
  });
  it('keeps an existing head terminator and the body bytes', () => {
    expect(atob(rawToBase64('HTTP/1.1 200 OK\r\nX: 1\r\n\r\nbody'))).toBe('HTTP/1.1 200 OK\r\nX: 1\r\n\r\nbody');
  });
  it('encodes characters above U+00FF as UTF-8 bytes', () => {
    expect(atob(rawToBase64('GET /€ HTTP/1.1\r\n\r\n'))).toContain('\xe2\x82\xac');
  });
});

describe('buildTestBody', () => {
  it('sends the whole draft, enabled, for an exchange side', () => {
    const b = buildTestBody({ rules: [R], source: { exchange: 'E', side: 'response' }, onlyId: null });
    expect(b.rules).toMatchObject({ format: 'crosswire.match-replace', version: 1, enabled: true, rules: [R] });
    expect(b.source).toEqual({ exchange: 'E', side: 'response' });
    expect(b.only).toBeUndefined();
    expect(b.include_disabled).toBeFalsy();
  });
  it('limits to one rule and runs it even when disabled', () => {
    const b = buildTestBody({ rules: [R], source: { raw: 'x', kind: 'request' }, onlyId: R.id });
    expect(b.only).toEqual([R.id]);
    expect(b.include_disabled).toBe(true);
  });
  it('adds the method of a raw response and a scope override', () => {
    const b = buildTestBody({ rules: [], source: { raw: 'x', kind: 'response', method: 'HEAD' }, onlyId: null, scope: 'out' });
    expect(b.source).toEqual({ raw: 'x', kind: 'response', method: 'HEAD' });
    expect(b.scope_state).toBe('out');
  });
});

describe('describe helpers', () => {
  const names = { [R.id]: 'My rule' };
  it('names the rule behind a change, or says it is not in the draft', () => {
    expect(describeChange({ op: 'replace', start: 3, end: 9, reason: { 'match-replace': { rule: R.id } } }, names))
      .toBe('replace 3–9 · My rule');
    expect(describeChange({ op: 'delete', start: 1, end: 2, reason: 'content-length' }, names)).toBe('delete 1–2 · content-length');
    expect(describeChange({ op: 'insert', start: 0, end: 0, reason: { 'match-replace': { rule: 'X' } } }, names))
      .toBe('insert 0–0 · unknown rule X');
  });
  it('summarises outcomes with hits, skip reasons and failures', () => {
    expect(describeOutcome({ id: R.id, outcome: 'applied', hits: 2 }, names)).toBe('My rule: applied (2 hits)');
    expect(describeOutcome({ id: R.id, outcome: 'applied', hits: 1 }, names)).toBe('My rule: applied (1 hit)');
    expect(describeOutcome({ id: R.id, outcome: 'skipped', hits: 0, detail: 'encoded' }, names)).toBe('My rule: skipped (encoded)');
    expect(describeOutcome({ id: 'Z', outcome: 'no-match', hits: 0 }, names)).toBe('Z: no-match');
  });
});
