<script lang="ts">
  // Import rules from a file: a Crosswire rules file or a Burp Suite
  // user-options JSON (its proxy.match_replace_rules). Imported rules always
  // arrive disabled and the master switch is left as it is. The file text is
  // parsed here only to refuse an obvious mistake early; the server validates.
  // Skip reasons and error text come from the file's content: inert text only.
  import { importRules } from '../api/rules';
  import type { RulesImportResult } from '../api/types';
  import { ApiError } from '../api/errors';
  import { rules } from '../stores/rules.svelte';
  import { importSummary, parseImportText } from './rules-import';
  import Button from '../ui/Button.svelte';
  import Segmented from '../ui/Segmented.svelte';

  let { onimported }: { onimported?: (count: number) => void } = $props();

  let mode = $state<'append' | 'replace'>('append');
  /** The mode the shown result was imported with (the toggle may move since). */
  let resultMode = $state<'append' | 'replace'>('append');
  let file = $state<File | null>(null);
  let busy = $state(false);
  let result = $state<RulesImportResult | null>(null);
  let failure = $state<string | null>(null);
  let failureList = $state<string[]>([]);

  function pick(e: Event & { currentTarget: HTMLInputElement }) {
    file = e.currentTarget.files?.[0] ?? null;
    result = null;
    failure = null;
    failureList = [];
  }

  async function run() {
    if (!file || busy) return;
    busy = true;
    result = null;
    failure = null;
    failureList = [];
    try {
      const parsed = parseImportText(await file.text(), file.size);
      if (!parsed.ok) {
        failure = parsed.error;
        return;
      }
      const sent = mode;
      result = await importRules({ document: parsed.document, mode: sent });
      resultMode = sent;
      await rules.load();
      onimported?.(result.imported);
    } catch (e) {
      failure = e instanceof Error ? e.message : String(e);
      failureList = e instanceof ApiError ? e.errors.map((x) => x.message || x.code) : [];
    } finally {
      busy = false;
    }
  }
</script>

<section class="import" data-testid="rules-import">
  <h2>Import rules</h2>
  <p class="hint">
    Choose a Crosswire rules file, or a Burp Suite user-options JSON. Every imported rule arrives
    <strong>disabled</strong>, and the master switch stays as it is.
  </p>
  <div class="row">
    <input type="file" accept=".json,application/json" data-testid="rules-import-file" aria-label="Rules file" onchange={pick} />
    <Segmented
      label="Import mode"
      size="sm"
      options={[
        { value: 'append', label: 'Add to my rules', testid: 'import-mode-append' },
        { value: 'replace', label: 'Replace my rules', testid: 'import-mode-replace' },
      ]}
      value={mode}
      onchange={(v) => (mode = v)}
    />
    <Button variant="primary" data-testid="rules-import-run" disabled={!file || busy} onclick={() => void run()}>Import</Button>
  </div>
  {#if mode === 'replace'}
    <p class="warn" data-testid="import-replace-warning">Replace removes every current rule when the import succeeds.</p>
  {/if}

  {#if failure}
    <div class="err" role="alert" data-testid="rules-import-error">
      <p>{failure}</p>
      {#if failureList.length > 0}
        <ul>{#each failureList as m, i (i)}<li>{m}</li>{/each}</ul>
      {/if}
    </div>
  {/if}

  {#if result}
    <div class="done" data-testid="rules-import-result">
      <p data-testid="rules-import-summary">{importSummary(result, resultMode)}</p>
      {#if result.skipped.length > 0}
        <p class="lbl">Skipped entries</p>
        <ul data-testid="rules-import-skipped">
          {#each result.skipped as s (s.index)}
            <!-- 1-based, as the imported rules are named (`Burp rule N`). -->
            <li data-testid="rules-import-skip">Entry {s.index + 1}: {s.reason}</li>
          {/each}
        </ul>
      {/if}
    </div>
  {/if}
</section>

<style>
  .import {
    display: flex;
    flex-direction: column;
    gap: var(--s-2);
  }
  h2 {
    margin: 0;
    font-size: var(--fs-md);
    font-weight: 600;
  }
  .row {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--s-3);
  }
  .hint,
  .lbl {
    margin: 0;
    font-size: var(--fs-sm);
    color: var(--fg-muted);
  }
  .warn {
    margin: 0;
    font-size: var(--fs-sm);
    color: var(--warn-fg);
  }
  .err,
  .done {
    padding: var(--s-2) var(--s-3);
    border-radius: var(--r-1);
    overflow-wrap: anywhere;
  }
  .err {
    color: var(--danger-fg);
    background: var(--danger-bg);
  }
  .done {
    background: var(--bg-sunken);
    border: 1px solid var(--border);
  }
  .err p,
  .done p {
    margin: 0;
  }
  ul {
    margin: 0;
    padding-left: var(--s-5);
    font-size: var(--fs-sm);
  }
</style>
