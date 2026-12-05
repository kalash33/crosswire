// Match-and-replace rules store. The server takes the whole document in one
// `PUT /rules` (validated and compiled before anything changes), so this store
// keeps a local DRAFT beside the last document it saw (`base`):
//  - edits, additions, deletions and reordering change only the draft;
//  - `save` sends the draft; a `422 rules_invalid` leaves the draft as it is
//    and is mapped onto per-rule, per-field errors (`error.errors`);
//  - the master switch is not part of the draft: `PUT /rules/enabled` applies
//    at once;
//  - a `rules` event (any change, ours included) refetches. A document equal
//    to `base` is our own echo; a different one replaces a clean draft and
//    raises `conflict` while the draft has unsaved edits.
// Everything here that came from the server (names, patterns, messages) is
// attacker-influenced and only ever rendered as text.
import * as wire from '../api/rules';
import type { RuleDto, RuleStatsDto, RulesDocDto, RulesView } from '../api/rules';
import { ApiError, type ApiFieldError } from '../api/errors';
import { events, type Event } from './events.svelte';

export type RulesApi = Pick<typeof wire, 'getRules' | 'putRules' | 'putRulesEnabled'>;

/** A rule with every optional wire field filled in. */
export interface DraftRule {
  id: string;
  name: string;
  enabled: boolean;
  target: string;
  match: { type: string; pattern: string; case_insensitive: boolean };
  replace: string;
  applies_to: string;
  comment: string;
}

export type RulePatch = Partial<Omit<DraftRule, 'id' | 'match'>> & {
  match?: Partial<DraftRule['match']>;
};

export const TARGETS = [
  { value: 'request-first-line', label: 'Request first line' },
  { value: 'request-header', label: 'Request header' },
  { value: 'request-body', label: 'Request body' },
  { value: 'response-first-line', label: 'Response first line' },
  { value: 'response-header', label: 'Response header' },
  { value: 'response-body', label: 'Response body' },
] as const;
export const MATCH_TYPES = [
  { value: 'regex', label: 'Regex' },
  { value: 'literal', label: 'Literal' },
] as const;
export const APPLIES = [
  { value: 'in-scope', label: 'In scope' },
  { value: 'all', label: 'All traffic' },
] as const;

const TARGET_CODES: readonly string[] = TARGETS.map((t) => t.value);
const MATCH_CODES: readonly string[] = MATCH_TYPES.map((t) => t.value);

/** The label of a target code; an unknown code (a newer server) shows as itself. */
export function targetLabel(code: string): string {
  return TARGETS.find((t) => t.value === code)?.label ?? code;
}

/** The disabled preset of the New-rule menu (spec D3): ask servers for identity bodies. */
export const STRIP_ACCEPT_ENCODING: RulePatch = {
  name: 'Strip Accept-Encoding (in scope)',
  enabled: false,
  target: 'request-header',
  match: { type: 'regex', pattern: '^Accept-Encoding:.*$', case_insensitive: true },
  replace: '',
  applies_to: 'in-scope',
  comment:
    'Body rules skip compressed responses. Removing Accept-Encoding makes servers send identity bodies. Enable it, and the body rules you want, together.',
};

const BASE32 = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';

/** A fresh ULID (48-bit time, 80 random bits), the id the server requires. */
export function newRuleId(now: number = Date.now()): string {
  let time = '';
  let t = Math.floor(now);
  for (let i = 0; i < 10; i++) {
    time = BASE32[t % 32] + time;
    t = Math.floor(t / 32);
  }
  const rnd = new Uint8Array(16);
  crypto.getRandomValues(rnd);
  let tail = '';
  for (const b of rnd) tail += BASE32[b & 31];
  return time + tail;
}

const clone = <T>(v: T): T => JSON.parse(JSON.stringify(v)) as T;
const msg = (e: unknown) => (e instanceof Error ? e.message : String(e));

function norm(r: RuleDto): DraftRule {
  return {
    id: r.id,
    name: r.name ?? '',
    enabled: r.enabled ?? false,
    target: r.target,
    match: {
      type: r.match.type,
      pattern: r.match.pattern ?? '',
      case_insensitive: r.match.case_insensitive ?? false,
    },
    replace: r.replace ?? '',
    applies_to: r.applies_to ?? 'in-scope',
    comment: r.comment ?? '',
  };
}

/** A rule this version can run: known target and match type. */
export function isSupported(r: DraftRule): boolean {
  return TARGET_CODES.includes(r.target) && MATCH_CODES.includes(r.match.type);
}

/** The error fields a patch touches (an edit clears those fields' errors). */
function touched(patch: RulePatch): string[] {
  const out: string[] = [];
  for (const k of Object.keys(patch)) {
    if (k === 'match') {
      const m = patch.match ?? {};
      if ('type' in m) out.push('match.type', 'match.pattern', 'replace');
      if ('pattern' in m) out.push('match.pattern', 'replace');
      if ('case_insensitive' in m) out.push('match.pattern');
    } else if (k === 'target' || k === 'replace' || k === 'name' || k === 'comment') {
      out.push(k);
      if (k === 'target' || k === 'replace') out.push('replace');
    } else if (k === 'enabled') {
      out.push('target', 'match.type');
    }
  }
  return out;
}

export interface RulesOptions {
  api?: RulesApi;
  subscribe?: (onEvent: (e: Event) => void, onLagged: () => void) => () => void;
}

export function createRules(opts: RulesOptions = {}) {
  const api = opts.api ?? wire;
  const subscribe = opts.subscribe ?? ((a, b) => events.subscribe(a, b));

  let base = $state<DraftRule[]>([]);
  let draft = $state<DraftRule[]>([]);
  let masterEnabled = $state(false);
  let stats = $state<Record<string, RuleStatsDto>>({});
  let loadError = $state<string | null>(null);
  let loaded = $state(false);
  let error = $state<string | null>(null);
  let errors = $state<ApiFieldError[]>([]);
  let saving = $state(false);
  let selectedId = $state<string | null>(null);
  let conflict = $state(false);
  let remote: DraftRule[] | null = null;
  let seq = 0;
  let unsub: (() => void) | null = null;

  const dirty = $derived(JSON.stringify(draft) !== JSON.stringify(base));

  function keepSelection() {
    if (selectedId === null || !draft.some((r) => r.id === selectedId)) {
      selectedId = draft[0]?.id ?? null;
    }
  }

  async function load(): Promise<void> {
    const mine = ++seq;
    let v: RulesView;
    try {
      v = await api.getRules();
    } catch (e) {
      if (mine === seq) error = msg(e);
      return;
    }
    if (mine !== seq) return; // a newer fetch is in flight or done
    const next = (v.rules ?? []).map(norm);
    stats = v.stats ?? {};
    loadError = v.load_error ?? null;
    masterEnabled = v.enabled;
    const changed = JSON.stringify(next) !== JSON.stringify(base);
    if (!loaded) {
      base = next;
      draft = clone(next);
      loaded = true;
    } else if (changed) {
      if (dirty) {
        remote = next;
        conflict = true;
      } else {
        base = next;
        draft = clone(next);
        remote = null;
        conflict = false;
      }
    } else if (conflict) {
      // The remote change was reverted: nothing left to reconcile.
      remote = null;
      conflict = false;
    }
    error = null;
    keepSelection();
  }

  function indexOf(id: string): number {
    return draft.findIndex((r) => r.id === id);
  }

  function clearErrors(id: string, fields: string[]) {
    if (fields.length === 0) return;
    errors = errors.filter((e) => !(e.rule_id === id && fields.includes(e.field)));
  }

  function update(id: string, patch: RulePatch): void {
    const i = indexOf(id);
    if (i < 0) return;
    const cur = draft[i];
    const next: DraftRule = {
      ...cur,
      ...patch,
      match: { ...cur.match, ...(patch.match ?? {}) },
    };
    // A rule this version cannot run must stay disabled (the server refuses it).
    if (!isSupported(next) && patch.enabled === true) next.enabled = false;
    draft[i] = next;
    clearErrors(id, touched(patch));
  }

  async function save(force = false): Promise<boolean> {
    // Never PUT before a first successful load: an unloaded (empty) draft
    // would wipe the server's rules.
    if (!loaded || saving || (!dirty && !force)) return false;
    saving = true;
    errors = [];
    error = null;
    const sent = clone(draft);
    const doc: RulesDocDto = {
      format: 'crosswire.match-replace',
      version: 1,
      enabled: masterEnabled,
      rules: sent,
    };
    try {
      await api.putRules(doc);
      base = clone(sent);
      conflict = false;
      remote = null;
      saving = false;
      await load();
      return true;
    } catch (e) {
      saving = false;
      if (e instanceof ApiError && e.status === 422) {
        errors = [...e.errors];
        error = e.message;
      } else {
        error = msg(e);
      }
      return false;
    }
  }

  return {
    get loaded() {
      return loaded;
    },
    get draft(): readonly DraftRule[] {
      return draft;
    },
    /** The master switch as the server has it. */
    get enabled() {
      return masterEnabled;
    },
    get loadError() {
      return loadError;
    },
    get error() {
      return error;
    },
    get saving() {
      return saving;
    },
    get dirty() {
      return dirty;
    },
    get conflict() {
      return conflict;
    },
    get selectedId() {
      return selectedId;
    },
    get selected(): DraftRule | null {
      return draft.find((r) => r.id === selectedId) ?? null;
    },
    /** Saved, enabled rules while the master switch is on (the status-bar chip). */
    get activeCount(): number {
      return masterEnabled && loadError === null ? base.filter((r) => r.enabled && isSupported(r)).length : 0;
    },
    get docErrors(): readonly ApiFieldError[] {
      return errors.filter((e) => e.rule_id === undefined);
    },
    get errorCount() {
      return errors.length;
    },
    errorsFor(id: string, field?: string): ApiFieldError[] {
      return errors.filter((e) => e.rule_id === id && (field === undefined || e.field === field));
    },
    statsFor(id: string): RuleStatsDto | undefined {
      return stats[id];
    },
    ruleDirty(id: string): boolean {
      const a = base.find((r) => r.id === id);
      const b = draft.find((r) => r.id === id);
      return JSON.stringify(a) !== JSON.stringify(b);
    },
    supported: isSupported,
    load,
    /** Idempotent: load once and stay in sync with the event stream. */
    start() {
      if (unsub) return;
      unsub = subscribe(
        (e) => {
          if (e.type === 'rules') void load();
        },
        () => void load(),
      );
      void load();
    },
    stop() {
      unsub?.();
      unsub = null;
    },
    select(id: string | null) {
      selectedId = id;
    },
    /** Append a disabled in-scope rule (optionally from a preset) and select it. */
    add(preset: RulePatch = {}): string {
      const id = newRuleId();
      const rule: DraftRule = {
        id,
        name: '',
        target: 'response-body',
        replace: '',
        applies_to: 'in-scope',
        comment: '',
        ...preset,
        match: { type: 'regex', pattern: '', case_insensitive: false, ...preset.match },
        // A new rule never starts enabled: it runs on live traffic once saved.
        enabled: false,
      };
      draft.push(rule);
      selectedId = id;
      return id;
    },
    update,
    toggle(id: string) {
      const r = draft.find((x) => x.id === id);
      if (r) update(id, { enabled: !r.enabled });
    },
    /** Restore one rule to its saved form (a never-saved rule is removed). */
    revert(id: string) {
      const saved = base.find((r) => r.id === id);
      const i = indexOf(id);
      if (i < 0) return;
      if (saved) draft[i] = clone(saved);
      else draft.splice(i, 1);
      errors = errors.filter((e) => e.rule_id !== id);
      keepSelection();
    },
    revertAll() {
      draft = clone(base);
      errors = [];
      error = null;
      keepSelection();
    },
    remove(id: string) {
      const i = indexOf(id);
      if (i < 0) return;
      draft.splice(i, 1);
      errors = errors.filter((e) => e.rule_id !== id);
      if (selectedId === id) selectedId = draft[Math.min(i, draft.length - 1)]?.id ?? null;
    },
    /** Move one rule earlier (-1) or later (+1) in the application order. */
    move(id: string, by: -1 | 1) {
      const i = indexOf(id);
      const j = i + by;
      if (i < 0 || j < 0 || j >= draft.length) return;
      [draft[i], draft[j]] = [draft[j], draft[i]];
    },
    save,
    /** Replace unreadable stored rules with the draft (even an empty one). */
    resetStored: () => save(true),
    async setEnabled(on: boolean): Promise<boolean> {
      try {
        await api.putRulesEnabled(on);
        masterEnabled = on;
        error = null;
        return true;
      } catch (e) {
        error = msg(e);
        return false;
      }
    },
    /** Conflict: drop the unsaved edits and take the server's set. */
    async reloadFromServer() {
      if (remote) {
        base = remote;
        draft = clone(remote);
        remote = null;
      }
      conflict = false;
      errors = [];
      await load();
      keepSelection();
    },
    /** Conflict: keep editing; the next save replaces the server's set. */
    dismissConflict() {
      if (remote) base = remote;
      remote = null;
      conflict = false;
    },
  };
}

export const rules = createRules();
