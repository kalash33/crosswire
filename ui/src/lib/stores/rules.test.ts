import { describe, it, expect, vi } from 'vitest';
import { createRules, newRuleId, STRIP_ACCEPT_ENCODING, type RulesApi } from './rules.svelte';
import { ApiError } from '../api/errors';
import type { RulesView, RuleDto } from '../api/rules';
import type { Event } from './events.svelte';

const ID1 = '01JD0000000000000000000001';
const ID2 = '01JD0000000000000000000002';
const ID3 = '01JD0000000000000000000003';

function rule(id: string, over: Partial<RuleDto> = {}): RuleDto {
  return {
    id,
    name: `rule ${id.slice(-1)}`,
    enabled: true,
    target: 'response-body',
    match: { type: 'literal', pattern: 'a', case_insensitive: false },
    replace: 'b',
    applies_to: 'in-scope',
    comment: '',
    ...over,
  };
}

const ZERO = { hits: 0, messages: 0, failed: 0, capped: 0, skipped: { too_large: 0, encoded: 0, streaming: 0, expect_continue: 0, budget: 0 } };

function view(over: Partial<RulesView> = {}): RulesView {
  return {
    format: 'crosswire.match-replace',
    version: 1,
    enabled: true,
    rules: [rule(ID1), rule(ID2, { enabled: false })],
    stats: { [ID1]: { ...ZERO, hits: 5, skipped: { ...ZERO.skipped, encoded: 12 } } },
    ...over,
  };
}

function mockApi(over: Partial<RulesApi> = {}): RulesApi {
  return {
    getRules: vi.fn().mockResolvedValue(view()),
    putRules: vi.fn().mockResolvedValue(undefined),
    putRulesEnabled: vi.fn().mockResolvedValue(undefined),
    ...over,
  };
}

function harness(api: RulesApi) {
  let onEvent: (e: Event) => void = () => {};
  let onLagged: () => void = () => {};
  const store = createRules({
    api,
    subscribe: (a, b) => {
      onEvent = a;
      onLagged = b;
      return () => {};
    },
  });
  return {
    store,
    emit: (e: Event) => onEvent(e),
    lag: () => onLagged(),
  };
}

const invalid = (errors: { rule_id?: string; field: string; code: string; message: string }[]) =>
  new ApiError('rules_invalid', 'the rules were not saved: 1 rule error', 422, errors);

describe('rules store: load', () => {
  it('loads the document, the counters and the master switch', async () => {
    const { store } = harness(mockApi());
    await store.load();
    expect(store.loaded).toBe(true);
    expect(store.enabled).toBe(true);
    expect(store.draft.map((r) => r.id)).toEqual([ID1, ID2]);
    expect(store.statsFor(ID1)?.hits).toBe(5);
    expect(store.statsFor(ID2)).toBeUndefined();
    expect(store.dirty).toBe(false);
    expect(store.selectedId).toBe(ID1);
  });

  it('activeCount counts the saved enabled rules, only while the master switch is on', async () => {
    const { store } = harness(mockApi());
    await store.load();
    expect(store.activeCount).toBe(1);
    await store.setEnabled(false);
    expect(store.activeCount).toBe(0);
  });

  it('keeps the load_error and does not offer the stored rules as a draft', async () => {
    const { store } = harness(
      mockApi({ getRules: vi.fn().mockResolvedValue(view({ rules: [], enabled: false, load_error: 'the stored rules could not be read: x' })) }),
    );
    await store.load();
    expect(store.loadError).toContain('could not be read');
    expect(store.draft).toEqual([]);
  });

  it('records a failed load without inventing rules', async () => {
    const { store } = harness(mockApi({ getRules: vi.fn().mockRejectedValue(new Error('down')) }));
    await store.load();
    expect(store.loaded).toBe(false);
    expect(store.error).toBe('down');
  });
});

describe('rules store: draft and dirty', () => {
  it('add appends a disabled in-scope rule with a ULID, selects it and marks the set dirty', async () => {
    const { store } = harness(mockApi());
    await store.load();
    const id = store.add();
    expect(id).toMatch(/^[0-7][0-9A-HJKMNP-TV-Z]{25}$/);
    expect(store.draft.at(-1)?.id).toBe(id);
    expect(store.draft.at(-1)?.enabled).toBe(false);
    expect(store.draft.at(-1)?.applies_to).toBe('in-scope');
    expect(store.selectedId).toBe(id);
    expect(store.dirty).toBe(true);
    expect(store.ruleDirty(id)).toBe(true);
    expect(store.ruleDirty(ID1)).toBe(false);
  });

  it('newRuleId makes distinct, sortable ULIDs', () => {
    const a = newRuleId(1_700_000_000_000);
    const b = newRuleId(1_700_000_000_001);
    expect(a).not.toBe(b);
    expect(a < b).toBe(true);
    expect(a).toHaveLength(26);
  });

  it('the strip Accept-Encoding preset is a disabled in-scope request-header rule', async () => {
    const { store } = harness(mockApi());
    await store.load();
    const id = store.add(STRIP_ACCEPT_ENCODING);
    const r = store.draft.find((x) => x.id === id)!;
    expect(r.name).toBe('Strip Accept-Encoding (in scope)');
    expect(r.enabled).toBe(false);
    expect(r.applies_to).toBe('in-scope');
    expect(r.target).toBe('request-header');
    expect(r.replace).toBe('');
    expect(r.match.type).toBe('regex');
  });

  it('update edits one rule, flags it dirty, and revert restores it', async () => {
    const { store } = harness(mockApi());
    await store.load();
    store.update(ID1, { name: 'renamed', match: { pattern: 'zzz' } });
    expect(store.draft[0].name).toBe('renamed');
    expect(store.draft[0].match).toEqual({ type: 'literal', pattern: 'zzz', case_insensitive: false });
    expect(store.ruleDirty(ID1)).toBe(true);
    expect(store.dirty).toBe(true);
    store.revert(ID1);
    expect(store.draft[0].name).toBe('rule 1');
    expect(store.dirty).toBe(false);
  });

  it('revert of a never-saved rule removes it', async () => {
    const { store } = harness(mockApi());
    await store.load();
    const id = store.add();
    store.revert(id);
    expect(store.draft.map((r) => r.id)).toEqual([ID1, ID2]);
    expect(store.dirty).toBe(false);
  });

  it('remove deletes the rule from the draft and moves the selection', async () => {
    const { store } = harness(mockApi());
    await store.load();
    store.select(ID1);
    store.remove(ID1);
    expect(store.draft.map((r) => r.id)).toEqual([ID2]);
    expect(store.selectedId).toBe(ID2);
    expect(store.dirty).toBe(true);
  });

  it('toggle flips the rule in the draft only', async () => {
    const api = mockApi();
    const { store } = harness(api);
    await store.load();
    store.toggle(ID2);
    expect(store.draft[1].enabled).toBe(true);
    expect(api.putRules).not.toHaveBeenCalled();
  });

  it('refuses to enable a rule with an unsupported target or match type', async () => {
    const api = mockApi({
      getRules: vi.fn().mockResolvedValue(view({ rules: [rule(ID1, { enabled: false, target: 'ws-frame' })] })),
    });
    const { store } = harness(api);
    await store.load();
    expect(store.supported(store.draft[0])).toBe(false);
    store.toggle(ID1);
    expect(store.draft[0].enabled).toBe(false);
  });
});

describe('rules store: reorder', () => {
  it('moves a rule up and down and flags the set dirty', async () => {
    const api = mockApi({ getRules: vi.fn().mockResolvedValue(view({ rules: [rule(ID1), rule(ID2), rule(ID3)] })) });
    const { store } = harness(api);
    await store.load();
    store.move(ID3, -1);
    expect(store.draft.map((r) => r.id)).toEqual([ID1, ID3, ID2]);
    expect(store.dirty).toBe(true);
    store.move(ID1, 1);
    expect(store.draft.map((r) => r.id)).toEqual([ID3, ID1, ID2]);
    store.move(ID2, 1); // already last
    store.move(ID3, -1); // already first
    expect(store.draft.map((r) => r.id)).toEqual([ID3, ID1, ID2]);
  });

  it('moving back to the saved order is clean again', async () => {
    const { store } = harness(mockApi());
    await store.load();
    store.move(ID2, -1);
    store.move(ID2, 1);
    expect(store.dirty).toBe(false);
  });
});

describe('rules store: save', () => {
  it('PUTs the whole document with the current master switch and reloads', async () => {
    const api = mockApi();
    const { store } = harness(api);
    await store.load();
    store.update(ID1, { name: 'x' });
    expect(await store.save()).toBe(true);
    expect(api.putRules).toHaveBeenCalledTimes(1);
    const doc = vi.mocked(api.putRules).mock.calls[0][0];
    expect(doc.format).toBe('crosswire.match-replace');
    expect(doc.version).toBe(1);
    expect(doc.enabled).toBe(true);
    expect(doc.rules?.map((r) => r.id)).toEqual([ID1, ID2]);
    expect(doc.rules?.[0].name).toBe('x');
    expect(doc.rules?.[0].match).toEqual({ type: 'literal', pattern: 'a', case_insensitive: false });
    expect(store.dirty).toBe(false);
    expect(store.errorsFor(ID1)).toEqual([]);
  });

  it('does nothing when there is nothing to save or nothing loaded', async () => {
    const api = mockApi();
    const { store } = harness(api);
    expect(await store.save()).toBe(false); // not loaded
    await store.load();
    expect(await store.save()).toBe(false); // clean
    expect(api.putRules).not.toHaveBeenCalled();
  });

  it('never saves over a stored value that did not load until the user changes it', async () => {
    const api = mockApi({
      getRules: vi.fn().mockResolvedValue(view({ rules: [], load_error: 'broken' })),
    });
    const { store } = harness(api);
    await store.load();
    expect(await store.save()).toBe(false);
    store.add();
    expect(await store.save()).toBe(true); // an explicit replacement clears the error
  });

  it('maps a 422 onto per-rule, per-field errors and keeps the draft', async () => {
    const api = mockApi({
      putRules: vi.fn().mockRejectedValue(
        invalid([
          { rule_id: ID1, field: 'match.pattern', code: 'regex_invalid', message: 'bad (' },
          { rule_id: ID1, field: 'replace', code: 'bad_group_ref', message: '$3 is not available' },
          { rule_id: ID2, field: 'name', code: 'name_too_long', message: 'name is 200 bytes' },
          { field: 'rules', code: 'too_many_rules', message: '300 rules' },
        ]),
      ),
    });
    const { store } = harness(api);
    await store.load();
    store.update(ID1, { match: { type: 'regex', pattern: '(' } });
    expect(await store.save()).toBe(false);
    expect(store.draft[0].match.pattern).toBe('(');
    expect(store.dirty).toBe(true);
    expect(store.errorsFor(ID1, 'match.pattern')).toEqual([
      { rule_id: ID1, field: 'match.pattern', code: 'regex_invalid', message: 'bad (' },
    ]);
    expect(store.errorsFor(ID1, 'replace')[0].code).toBe('bad_group_ref');
    expect(store.errorsFor(ID1)).toHaveLength(2);
    expect(store.errorsFor(ID2, 'name')[0].code).toBe('name_too_long');
    expect(store.docErrors.map((e) => e.code)).toEqual(['too_many_rules']);
    expect(store.errorCount).toBe(4);
    expect(store.error).toContain('not saved');
  });

  it('editing a field clears just that field error', async () => {
    const api = mockApi({
      putRules: vi.fn().mockRejectedValue(
        invalid([
          { rule_id: ID1, field: 'match.pattern', code: 'regex_invalid', message: 'bad' },
          { rule_id: ID1, field: 'name', code: 'name_too_long', message: 'g' },
        ]),
      ),
    });
    const { store } = harness(api);
    await store.load();
    store.update(ID1, { comment: 'touch' });
    await store.save();
    store.update(ID1, { name: 'short' });
    expect(store.errorsFor(ID1, 'name')).toEqual([]);
    expect(store.errorsFor(ID1, 'match.pattern')).toHaveLength(1);
  });

  it('a non-422 failure is a plain error and leaves the draft dirty', async () => {
    const api = mockApi({ putRules: vi.fn().mockRejectedValue(new ApiError('forbidden', 'needs admin', 403)) });
    const { store } = harness(api);
    await store.load();
    store.update(ID1, { name: 'x' });
    expect(await store.save()).toBe(false);
    expect(store.error).toBe('needs admin');
    expect(store.dirty).toBe(true);
    expect(store.docErrors).toEqual([]);
  });
});

describe('rules store: master switch', () => {
  it('PUTs /rules/enabled and flips the switch without touching the draft', async () => {
    const api = mockApi();
    const { store } = harness(api);
    await store.load();
    store.update(ID1, { name: 'unsaved' });
    await store.setEnabled(false);
    expect(api.putRulesEnabled).toHaveBeenCalledWith(false);
    expect(store.enabled).toBe(false);
    expect(store.draft[0].name).toBe('unsaved');
  });

  it('keeps the old state and explains a 409 rules_load_error', async () => {
    const api = mockApi({
      putRulesEnabled: vi.fn().mockRejectedValue(new ApiError('rules_load_error', 'the stored rules did not load', 409)),
    });
    const { store } = harness(api);
    await store.load();
    await store.setEnabled(false);
    expect(store.enabled).toBe(true);
    expect(store.error).toBe('the stored rules did not load');
  });
});

describe('rules store: events and conflicts', () => {
  it('start loads once and a rules event refreshes a clean draft in place', async () => {
    const getRules = vi.fn().mockResolvedValue(view());
    const { store, emit } = harness(mockApi({ getRules }));
    store.start();
    store.start();
    await vi.waitFor(() => expect(store.loaded).toBe(true));
    expect(getRules).toHaveBeenCalledTimes(1);
    getRules.mockResolvedValue(view({ rules: [rule(ID1, { name: 'from elsewhere' })] }));
    emit({ type: 'rules', version: 2 });
    await vi.waitFor(() => expect(store.draft[0].name).toBe('from elsewhere'));
    expect(store.conflict).toBe(false);
  });

  it('a rules event for a changed set while editing raises a conflict and keeps the edits', async () => {
    const getRules = vi.fn().mockResolvedValue(view());
    const { store, emit } = harness(mockApi({ getRules }));
    store.start();
    await vi.waitFor(() => expect(store.loaded).toBe(true));
    store.update(ID1, { name: 'mine' });
    getRules.mockResolvedValue(view({ rules: [rule(ID1, { name: 'theirs' })] }));
    emit({ type: 'rules', version: 3 });
    await vi.waitFor(() => expect(store.conflict).toBe(true));
    expect(store.draft[0].name).toBe('mine');
    await store.reloadFromServer();
    expect(store.draft[0].name).toBe('theirs');
    expect(store.conflict).toBe(false);
    expect(store.dirty).toBe(false);
  });

  it('the echo of our own save is not a conflict', async () => {
    const getRules = vi.fn().mockResolvedValue(view());
    const putRules = vi.fn().mockResolvedValue(undefined);
    const { store, emit } = harness(mockApi({ getRules, putRules }));
    store.start();
    await vi.waitFor(() => expect(store.loaded).toBe(true));
    store.update(ID1, { name: 'saved' });
    getRules.mockResolvedValue(view({ rules: [rule(ID1, { name: 'saved' }), rule(ID2, { enabled: false })] }));
    await store.save();
    store.update(ID2, { name: 'next edit' }); // keeps editing while the event is in flight
    emit({ type: 'rules', version: 4 });
    await new Promise((r) => setTimeout(r, 0));
    expect(store.conflict).toBe(false);
    expect(store.draft[1].name).toBe('next edit');
  });

  it('keeping the edits dismisses the conflict until the next remote change', async () => {
    const getRules = vi.fn().mockResolvedValue(view());
    const { store, emit } = harness(mockApi({ getRules }));
    store.start();
    await vi.waitFor(() => expect(store.loaded).toBe(true));
    store.update(ID1, { name: 'mine' });
    getRules.mockResolvedValue(view({ rules: [rule(ID1, { name: 'theirs' })] }));
    emit({ type: 'rules', version: 3 });
    await vi.waitFor(() => expect(store.conflict).toBe(true));
    store.dismissConflict();
    expect(store.conflict).toBe(false);
    expect(store.draft[0].name).toBe('mine');
  });

  it('a lagged stream reloads', async () => {
    const getRules = vi.fn().mockResolvedValue(view());
    const { store, lag } = harness(mockApi({ getRules }));
    store.start();
    await vi.waitFor(() => expect(store.loaded).toBe(true));
    lag();
    await vi.waitFor(() => expect(getRules).toHaveBeenCalledTimes(2));
  });

  it('a refresh updates the counters even while editing', async () => {
    const getRules = vi.fn().mockResolvedValue(view());
    const { store, emit } = harness(mockApi({ getRules }));
    store.start();
    await vi.waitFor(() => expect(store.loaded).toBe(true));
    store.update(ID1, { name: 'mine' });
    getRules.mockResolvedValue(view({ stats: { [ID1]: { ...ZERO, hits: 9 } } }));
    emit({ type: 'rules', version: 5 });
    await vi.waitFor(() => expect(store.statsFor(ID1)?.hits).toBe(9));
    expect(store.conflict).toBe(false);
  });
});
