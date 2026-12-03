// Pure helpers of the rule test pane. Everything returned for display is a
// plain string rendered as text: rule names, reason codes and detail text can
// come from a hostile project or import and never become markup.
import type { ChangeDto, RuleTestBody, RuleTestReport } from '../api/types';
import type { DraftRule } from '../stores/rules.svelte';
import { reasonInfo } from './edits';

/**
 * Pasted text as base64 message bytes: line endings become CRLF and a head
 * without its blank line is closed, so a hand-typed message parses. UTF-8.
 */
export function rawToBase64(text: string): string {
  let t = text.replace(/\r?\n/g, '\r\n');
  if (!t.includes('\r\n\r\n')) t = `${t.replace(/(\r\n)+$/, '')}\r\n\r\n`;
  const bytes = new TextEncoder().encode(t);
  let bin = '';
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin);
}

export type TestSource = RuleTestBody['source'];

export interface TestRequest {
  rules: readonly DraftRule[];
  source: TestSource;
  /** Run only this rule, even if it is disabled; null runs the draft's enabled rules. */
  onlyId: string | null;
  scope?: string | null;
}

/** The `POST /rules/test` body for an unsaved draft. The master switch is the server's to ignore. */
export function buildTestBody(req: TestRequest): RuleTestBody {
  const body: RuleTestBody = {
    rules: {
      format: 'crosswire.match-replace',
      version: 1,
      enabled: true,
      rules: req.rules.map((r) => ({ ...r, match: { ...r.match } })),
    },
    source: req.source,
  };
  if (req.onlyId !== null) {
    body.only = [req.onlyId];
    body.include_disabled = true;
  }
  if (req.scope) body.scope_state = req.scope;
  return body;
}

const nameOf = (id: string, names: Readonly<Record<string, string>>): string | null =>
  Object.hasOwn(names, id) ? names[id] || '(unnamed)' : null;

/** `replace 3–9 · rule name`. */
export function describeChange(c: ChangeDto, names: Readonly<Record<string, string>>): string {
  const r = reasonInfo(c.reason);
  let why = r.label;
  if (r.rule !== null) why = nameOf(r.rule, names) ?? `unknown rule ${r.rule}`;
  return `${c.op} ${c.start}–${c.end} · ${why}`;
}

/** `rule name: applied (2 hits)`, `skipped (encoded)`, `failed (why)`. */
export function describeOutcome(o: RuleTestReport, names: Readonly<Record<string, string>>): string {
  const who = nameOf(o.id, names) ?? o.id;
  if (o.outcome === 'applied') return `${who}: applied (${o.hits} ${o.hits === 1 ? 'hit' : 'hits'})`;
  if (o.detail) return `${who}: ${o.outcome} (${o.detail})`;
  return `${who}: ${o.outcome}`;
}
