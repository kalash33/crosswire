<script lang="ts">
  import { onMount, tick } from 'svelte';
  import RuleEditor from '../lib/components/RuleEditor.svelte';
  import RuleTestPane from '../lib/components/RuleTestPane.svelte';
  import RulesImport from '../lib/components/RulesImport.svelte';
  import { rules, STRIP_ACCEPT_ENCODING, targetLabel, type DraftRule } from '../lib/stores/rules.svelte';
  import { keymap } from '../lib/keymap';
  import { chordLabel } from '../lib/keymap-hints.svelte';
  import Badge from '../lib/ui/Badge.svelte';
  import Button from '../lib/ui/Button.svelte';
  import EmptyState from '../lib/ui/EmptyState.svelte';
  import Menu, { type MenuItem } from '../lib/ui/Menu.svelte';
  import { toasts } from '../lib/ui/toasts.svelte';

  onMount(() => {
    rules.start();
    void rules.load(); // a revisit must not show stale counters
    const offs = [
      keymap.register('rule-new', () => void addRule()),
      keymap.register('rule-toggle', () => {
        const r = rules.selected;
        if (!r) return false;
        rules.toggle(r.id);
      }),
      keymap.register('rule-move-up', () => {
        const r = rules.selected;
        if (!r) return false;
        rules.move(r.id, -1);
      }),
      keymap.register('rule-move-down', () => {
        const r = rules.selected;
        if (!r) return false;
        rules.move(r.id, 1);
      }),
    ];
    return () => offs.forEach((off) => off());
  });

  let importOpen = $state(false);
  let importedCount = $state(0);
  let menuOpen = $state(false);
  let menuAnchor = $state<HTMLElement | null>(null);

  const newItems: MenuItem[] = [
    { label: 'Blank rule', testid: 'new-blank', onselect: () => void addRule() },
    {
      label: 'Strip Accept-Encoding (in scope)',
      testid: 'new-strip-ae',
      onselect: () => void addRule(STRIP_ACCEPT_ENCODING),
    },
  ];

  /** Add a rule, select it and put the cursor in its name field. */
  async function addRule(preset?: Parameters<typeof rules.add>[0]) {
    rules.add(preset);
    await tick();
    document.querySelector<HTMLInputElement>('[data-testid="rule-name"]')?.focus();
  }

  async function save() {
    const ok = await rules.save();
    if (ok) toasts.push({ kind: 'success', text: 'Rules saved' });
    else if (rules.error) toasts.push({ kind: 'error', text: rules.error });
  }

  async function onMaster(e: Event & { currentTarget: HTMLInputElement }) {
    const el = e.currentTarget;
    const ok = await rules.setEnabled(el.checked);
    el.checked = rules.enabled; // a refused change snaps back
    if (!ok && rules.error) toasts.push({ kind: 'error', text: rules.error });
  }

  const SHOWN = 90;
  /** The match column: `/regex/i`, `"literal"`, or the header-add form. */
  function matchText(r: DraftRule): string {
    const p = r.match.pattern;
    const clip = (s: string) => (s.length > SHOWN ? `${s.slice(0, SHOWN)}…` : s);
    if (p === '' && r.target.endsWith('-header')) return `(empty) → ${clip(r.replace)}`;
    if (r.match.type === 'regex') return `/${clip(p)}/${r.match.case_insensitive ? 'i' : ''}`;
    return `"${clip(p)}"`;
  }

  function skipText(id: string): string {
    const s = rules.statsFor(id)?.skipped;
    if (!s) return '';
    const parts: [number, string][] = [
      [s.encoded, 'compressed (encoded) response'],
      [s.too_large, 'body over 4 MiB'],
      [s.streaming, 'streaming response'],
      [s.expect_continue, 'request expecting 100-continue'],
      [s.budget, 'over the time budget'],
    ];
    return parts
      .filter(([n]) => n > 0)
      .map(([n, why]) => `${n} ${why}`)
      .join(', ');
  }
  const skipTotal = (id: string): number => {
    const s = rules.statsFor(id)?.skipped;
    return s ? s.encoded + s.too_large + s.streaming + s.expect_continue + s.budget : 0;
  };
  const selectedIndex = $derived(rules.draft.findIndex((r) => r.id === rules.selectedId));
</script>

<div class="rules" data-testid="rules-view" data-keyscope="rules">
  <header class="top">
    <label class="switch">
      <input
        type="checkbox"
        role="switch"
        data-testid="rules-master"
        checked={rules.enabled}
        disabled={!rules.loaded}
        onchange={onMaster}
      />
      <span class="track" aria-hidden="true"><span class="thumb"></span></span>
      <span class="state" data-testid="rules-state">Match &amp; replace is {rules.enabled ? 'ON' : 'OFF'}</span>
    </label>
    <Badge kind="neutral" value={`${rules.draft.length} rules`} />
    {#if rules.dirty}<span class="unsaved" data-testid="rules-unsaved">unsaved changes ●</span>{/if}
    <span class="spacer"></span>
    <Button data-testid="rules-import-toggle" aria-expanded={importOpen} onclick={() => (importOpen = !importOpen)}>Import…</Button>
    <!-- A plain download link: the browser fetches the file with its session cookie. -->
    {#if !rules.loadError}
      <!-- The saved rules (the server's copy), not unsaved edits. -->
      <a class="export" href="/api/v1/rules/export" download="crosswire-rules.json" title="Download the saved rules" data-testid="rules-export">Export</a>
    {/if}
    <span class="new">
      <Button
        data-testid="rule-new"
        icon="plus"
        kbd={chordLabel('rule-new')}
        disabled={!rules.loaded}
        onclick={(e) => {
          menuAnchor = e.currentTarget;
          menuOpen = !menuOpen;
        }}>New rule</Button
      >
      <Menu items={newItems} open={menuOpen} anchor={menuAnchor} label="New rule" testid="new-rule-menu" onclose={() => (menuOpen = false)} />
    </span>
    <Button data-testid="rules-revert-all" disabled={!rules.dirty} onclick={() => rules.revertAll()}>Revert all</Button>
    <Button variant="primary" data-testid="rules-save" disabled={!rules.dirty || rules.saving} onclick={() => void save()}
      >Save rules</Button
    >
  </header>

  {#if importOpen}
    <section class="card">
      <RulesImport onimported={(n) => (importedCount = n)} />
    </section>
  {/if}

  {#if importedCount > 0}
    <p class="alert warn" role="status" data-testid="rules-imported-note">
      {importedCount} imported {importedCount === 1 ? 'rule is' : 'rules are'} disabled (shown dimmed below). Review {importedCount === 1 ? 'it' : 'them'}, then enable and save.
    </p>
  {/if}

  {#if rules.loadError}
    <div class="alert warn" role="alert" data-testid="rules-load-error">
      <p>
        The stored rules could not be read, so none are running and the master switch is off:
        <span class="detail">{rules.loadError}</span>
      </p>
      <p>
        Saving replaces the unreadable stored value with the rules shown here (none, if you add nothing).
      </p>
      <Button size="sm" variant="danger" data-testid="rules-reset" onclick={() => void rules.resetStored()}
        >Reset stored rules</Button
      >
    </div>
  {/if}

  {#if rules.conflict}
    <div class="alert warn" role="alert" data-testid="rules-conflict">
      <p>The rules were changed somewhere else (another tab or the API) while you had unsaved edits.</p>
      <div class="inline">
        <Button size="sm" data-testid="rules-conflict-reload" onclick={() => void rules.reloadFromServer()}
          >Load the new rules (discard my edits)</Button
        >
        <Button size="sm" data-testid="rules-conflict-keep" onclick={() => rules.dismissConflict()}
          >Keep my edits (saving replaces theirs)</Button
        >
      </div>
    </div>
  {/if}

  {#if rules.error}
    <p class="alert danger" role="alert" data-testid="rules-error">{rules.error}</p>
  {/if}
  {#if rules.docErrors.length > 0}
    <ul class="alert danger" data-testid="rules-doc-errors">
      {#each rules.docErrors as e (e.code + e.message)}<li data-code={e.code}>{e.message || e.code}</li>{/each}
    </ul>
  {/if}

  <section class="card">
    {#if !rules.loaded}
      <p class="placeholder" data-testid="rules-loading">Loading rules…</p>
    {:else if rules.draft.length === 0}
      <EmptyState
        testid="rules-empty"
        icon="rules"
        title="No match-and-replace rules"
        body="Rules rewrite requests and responses as they pass through the proxy. New rules start disabled."
      />
    {:else}
      <table class="list" data-testid="rules-list">
        <thead>
          <tr>
            <th class="n">#</th>
            <th class="on">On</th>
            <th>Name</th>
            <th>Target</th>
            <th>Match</th>
            <th>Applies</th>
            <th class="num">Hits</th>
            <th class="num">Skips</th>
          </tr>
        </thead>
        <tbody>
          {#each rules.draft as r, i (r.id)}
            <tr
              data-testid="rule-row"
              data-rule-id={r.id}
              data-enabled={r.enabled}
              class:selected={r.id === rules.selectedId}
              class:off={!r.enabled}
              class:bad={rules.errorsFor(r.id).length > 0}
              aria-selected={r.id === rules.selectedId}
            >
              <td class="n">{i + 1}</td>
              <td class="on">
                <input
                  type="checkbox"
                  data-testid="rule-row-enabled"
                  aria-label={`Enable rule ${i + 1}`}
                  checked={r.enabled}
                  disabled={!rules.supported(r)}
                  onchange={(e) => rules.update(r.id, { enabled: e.currentTarget.checked })}
                />
              </td>
              <td class="name">
                <button
                  type="button"
                  class="pick"
                  data-testid="rule-select"
                  onclick={() => rules.select(r.id)}
                >{r.name === '' ? '(unnamed)' : r.name}</button>
                {#if rules.ruleDirty(r.id)}<span class="dot" title="unsaved" aria-label="unsaved">●</span>{/if}
                {#if rules.errorsFor(r.id).length > 0}<span class="badge-bad" data-testid="rule-row-error">errors</span>{/if}
              </td>
              <td>{targetLabel(r.target)}</td>
              <td class="match"><code>{matchText(r)}</code></td>
              <td>{r.applies_to === 'all' ? 'all' : 'in-scope'}</td>
              <td class="num" data-testid="rule-hits">{rules.statsFor(r.id)?.hits ?? 0}</td>
              <td class="num" data-testid="rule-skips">
                {skipTotal(r.id)}
                {#if skipTotal(r.id) > 0}<span class="info" title={`skipped: ${skipText(r.id)}`} aria-label={`skipped: ${skipText(r.id)}`}>ⓘ</span>{/if}
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    {/if}
  </section>

  {#if rules.selected}
    <div class="work">
      <section class="card">
        {#key rules.selected.id}
          <RuleEditor rule={rules.selected} index={selectedIndex} total={rules.draft.length} />
        {/key}
      </section>
      <section class="card">
        <RuleTestPane ruleId={rules.selected.id} />
      </section>
    </div>
  {/if}
</div>

<style>
  .rules {
    display: flex;
    flex-direction: column;
    gap: var(--s-3);
    padding: var(--s-4);
    min-width: 0;
  }
  .top {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--s-3);
    padding: var(--s-3) var(--s-4);
    background: var(--bg-elev);
    border: 1px solid var(--border);
    border-radius: var(--r-2);
  }
  .export {
    display: inline-flex;
    align-items: center;
    height: var(--control-h-md);
    padding: 0 var(--s-3);
    color: var(--fg);
    text-decoration: none;
    background: var(--bg);
    border: 1px solid var(--border-strong);
    border-radius: var(--r-1);
  }
  .export:hover {
    background: var(--bg-hover);
  }
  .export:focus-visible {
    outline: 2px solid var(--focus);
    outline-offset: 2px;
  }
  .spacer {
    flex: 1 1 auto;
  }
  .switch {
    display: inline-flex;
    align-items: center;
    gap: var(--s-3);
    cursor: pointer;
    position: relative;
  }
  .switch input {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    margin: 0;
    opacity: 0;
    cursor: pointer;
    z-index: 1;
  }
  .track {
    position: relative;
    width: 40px;
    height: 22px;
    border-radius: 11px;
    background: var(--bg-active);
    border: 1px solid var(--border-strong);
    transition: background 0.12s;
  }
  .thumb {
    position: absolute;
    top: 2px;
    left: 2px;
    width: 16px;
    height: 16px;
    border-radius: 50%;
    background: var(--fg-muted);
    transition: transform 0.12s;
  }
  .switch input:checked + .track {
    background: var(--warn-bg);
    border-color: var(--warn);
  }
  .switch input:checked + .track .thumb {
    transform: translateX(18px);
    background: var(--warn);
  }
  .switch input:focus-visible + .track {
    outline: 2px solid var(--focus);
    outline-offset: 2px;
  }
  .state {
    font-size: var(--fs-lg);
    font-weight: 600;
  }
  .unsaved {
    color: var(--warn-fg);
    font-size: var(--fs-sm);
  }
  .work {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(22rem, 1fr));
    gap: var(--s-3);
    align-items: start;
  }
  .card {
    padding: var(--s-3) var(--s-4);
    background: var(--bg-elev);
    border: 1px solid var(--border);
    border-radius: var(--r-2);
    min-width: 0;
  }
  .alert {
    margin: 0;
    padding: var(--s-2) var(--s-3);
    border-radius: var(--r-1);
    display: flex;
    flex-direction: column;
    gap: var(--s-2);
    align-items: flex-start;
  }
  .alert p {
    margin: 0;
  }
  .alert.warn {
    color: var(--warn-fg);
    background: var(--warn-bg);
  }
  .alert.danger {
    color: var(--danger-fg);
    background: var(--danger-bg);
  }
  ul.alert {
    padding-left: var(--s-5);
    align-items: stretch;
  }
  .detail {
    font-family: var(--font-mono);
    overflow-wrap: anywhere;
  }
  .inline {
    display: flex;
    flex-wrap: wrap;
    gap: var(--s-2);
  }
  .placeholder {
    color: var(--fg-muted);
    margin: 0;
  }
  .list {
    width: 100%;
    border-collapse: collapse;
    font-size: var(--fs-md);
    table-layout: fixed;
  }
  th {
    text-align: left;
    font-weight: 600;
    font-size: var(--fs-sm);
    color: var(--fg-muted);
    padding: var(--s-1) var(--s-2);
    border-bottom: 1px solid var(--border);
  }
  td {
    padding: var(--s-1) var(--s-2);
    border-bottom: 1px solid var(--border);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .n {
    width: 2.5rem;
    color: var(--fg-faint);
  }
  .on {
    width: 3rem;
  }
  .num {
    width: 4.5rem;
    text-align: right;
    font-variant-numeric: tabular-nums;
  }
  tr.selected td {
    background: var(--accent-soft);
  }
  tr.off td {
    color: var(--fg-muted);
  }
  tr.bad td {
    border-bottom-color: var(--danger);
  }
  .pick {
    max-width: 100%;
    overflow: hidden;
    text-overflow: ellipsis;
    font: inherit;
    color: inherit;
    text-align: left;
    background: transparent;
    border: none;
    padding: 0;
    cursor: pointer;
  }
  .pick:focus-visible {
    outline: 2px solid var(--focus);
    outline-offset: 2px;
  }
  .match code {
    font-family: var(--font-mono);
  }
  .dot {
    color: var(--warn);
  }
  .badge-bad {
    margin-left: var(--s-1);
    color: var(--danger-fg);
    font-size: var(--fs-xs);
  }
  .info {
    color: var(--info);
    cursor: help;
  }
</style>
