// Pure helpers of the rules import. The server does the real validation; this
// only keeps an obviously wrong or oversized file from being sent.
import type { RulesImportResult } from '../api/types';

/** The server refuses an import body over 1 MiB (413). */
export const IMPORT_MAX_BYTES = 1 << 20;

export type ParsedImport = { ok: true; document: Record<string, unknown> } | { ok: false; error: string };

/** Parse an import file's text: a native rules document or a Burp options file. */
export function parseImportText(text: string, size: number = text.length): ParsedImport {
  if (size > IMPORT_MAX_BYTES) return { ok: false, error: 'The file is over 1 MiB, the most an import accepts.' };
  let doc: unknown;
  try {
    doc = JSON.parse(text);
  } catch {
    return { ok: false, error: 'The file is not JSON.' };
  }
  if (typeof doc !== 'object' || doc === null || Array.isArray(doc)) {
    return { ok: false, error: 'The file must be a JSON object: a Crosswire rules file or a Burp options file.' };
  }
  return { ok: true, document: doc as Record<string, unknown> };
}

/**
 * The one-line result of an import. Imported rules always arrive disabled. A
 * replace that brought nothing still replaced the list, so it says so.
 */
export function importSummary(r: RulesImportResult, mode: 'append' | 'replace' = 'append'): string {
  if (r.imported === 0) {
    return mode === 'replace' ? 'Nothing was imported, and your previous rules were removed.' : 'Nothing was imported.';
  }
  const rules = `${r.imported} ${r.imported === 1 ? 'rule' : 'rules'}`;
  const skipped = r.skipped.length > 0 ? `, skipped ${r.skipped.length}` : '';
  return `Imported ${rules}${skipped}. All of them are disabled: review them, then enable what you want.`;
}
