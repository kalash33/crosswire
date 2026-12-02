// Pure helpers for the history "Edits" list. Everything here returns plain
// strings that the template renders as text: recorded bytes, rule ids and
// reason codes are captured-path data and never become markup.

import type { DiffDto } from '../api/exchanges';

/** The `custom` code the proxy appends when a message's diffs passed the cap. */
export const TRUNCATED_CODE = 'diffs-truncated';

/** Longest `before`/`after` text shown inline; the hex view has the rest. */
const TEXT_CAP = 256;

export function base64ToBytes(b64: string): Uint8Array {
  try {
    const bin = atob(b64);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out;
  } catch {
    return new Uint8Array();
  }
}

/**
 * Bytes as inert text: printable ASCII and (Latin-1) printable high bytes
 * as-is; CR, LF, TAB, backslash and control or DEL bytes as escapes. Capped
 * at 256 bytes with a trailing ellipsis.
 */
export function inertText(bytes: Uint8Array): string {
  let out = '';
  const n = Math.min(bytes.length, TEXT_CAP);
  for (let i = 0; i < n; i++) {
    const b = bytes[i];
    if (b === 0x0d) out += '\\r';
    else if (b === 0x0a) out += '\\n';
    else if (b === 0x09) out += '\\t';
    else if (b === 0x5c) out += '\\\\';
    else if (b < 0x20 || (b >= 0x7f && b < 0xa0)) out += `\\x${b.toString(16).padStart(2, '0')}`;
    else out += String.fromCharCode(b);
  }
  return bytes.length > TEXT_CAP ? `${out}…` : out;
}

export interface ReasonInfo {
  /** The reason code, e.g. `match-replace`, `custom: absolute-form`. */
  label: string;
  /** Set for `match-replace`: the rule's ULID. */
  rule: string | null;
  /** True for the `custom` `diffs-truncated` marker. */
  truncated: boolean;
}

export function reasonInfo(reason: DiffDto['reason']): ReasonInfo {
  if (typeof reason === 'string') return { label: reason, rule: null, truncated: false };
  const [key] = Object.keys(reason);
  const value = key === undefined ? undefined : reason[key];
  if (key === 'match-replace') {
    const rule = (value as { rule?: unknown } | null)?.rule;
    return { label: 'match-replace', rule: typeof rule === 'string' ? rule : '', truncated: false };
  }
  if (key === 'custom') {
    const why = String(value);
    return { label: `custom: ${why}`, rule: null, truncated: why === TRUNCATED_CODE };
  }
  if (key === 'intruder-position') return { label: `intruder-position ${String(value)}`, rule: null, truncated: false };
  return { label: key ?? 'unknown', rule: null, truncated: false };
}

/** A rule's name, or `deleted rule <id>` when the id is not in the current set. */
export function ruleLabel(id: string, names: Readonly<Record<string, string>>): string {
  return Object.hasOwn(names, id) ? names[id] : `deleted rule ${id}`;
}
