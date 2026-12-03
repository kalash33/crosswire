import { describe, expect, it } from 'vitest';
import { parseImportText, IMPORT_MAX_BYTES, importSummary } from './rules-import';

describe('parseImportText', () => {
  it('accepts a JSON object (native document or Burp options)', () => {
    const r = parseImportText('{"proxy":{"match_replace_rules":[]}}');
    expect(r).toEqual({ ok: true, document: { proxy: { match_replace_rules: [] } } });
  });
  it('refuses text that is not JSON, and JSON that is not an object', () => {
    expect(parseImportText('nope')).toMatchObject({ ok: false });
    expect(parseImportText('[1]')).toMatchObject({ ok: false });
    expect(parseImportText('null')).toMatchObject({ ok: false });
  });
  it('refuses a file over the 1 MiB request limit before parsing', () => {
    const r = parseImportText('{}', IMPORT_MAX_BYTES + 1);
    expect(r).toMatchObject({ ok: false });
  });
});

describe('importSummary', () => {
  it('says the rules arrive disabled', () => {
    expect(importSummary({ imported: 3, skipped: [] })).toBe('Imported 3 rules. All of them are disabled: review them, then enable what you want.');
    expect(importSummary({ imported: 1, skipped: [{ index: 2, reason: 'x' }] })).toBe(
      'Imported 1 rule, skipped 1. All of them are disabled: review them, then enable what you want.',
    );
    expect(importSummary({ imported: 0, skipped: [] })).toBe('Nothing was imported.');
    expect(importSummary({ imported: 0, skipped: [] }, 'append')).toBe('Nothing was imported.');
    expect(importSummary({ imported: 0, skipped: [{ index: 0, reason: 'x' }] }, 'replace')).toBe(
      'Nothing was imported, and your previous rules were removed.',
    );
  });
});
