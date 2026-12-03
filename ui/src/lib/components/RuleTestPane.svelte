<script lang="ts">
  // Runs the unsaved draft (or just the selected rule) on one message through
  // POST /rules/test: nothing is sent or recorded. The result is a read-only
  // ByteEditor plus the changes and per-rule outcomes, all as inert text.
  import { onMount } from 'svelte';
  import ByteEditor from '../editor/ByteEditor.svelte';
  import { recentExchanges, testRules, type PickRow } from '../api/rules';
  import type { RuleTestResult } from '../api/types';
  import { ApiError } from '../api/errors';
  import { rules } from '../stores/rules.svelte';
  import { keymap } from '../keymap';
  import { chordLabel } from '../keymap-hints.svelte';
  import { base64ToBytes } from './edits';
  import { buildTestBody, describeChange, describeOutcome, rawToBase64, type TestSource } from './rule-test';
  import Button from '../ui/Button.svelte';
  import Chip from '../ui/Chip.svelte';
  import Select from '../ui/Select.svelte';
  import Segmented from '../ui/Segmented.svelte';

  let { ruleId }: { ruleId: string | null } = $props();

  let mode = $state<'exchange' | 'raw'>('exchange');
  let picks = $state<PickRow[]>([]);
  let pickError = $state<string | null>(null);
  let exchange = $state('');
  let side = $state<'request' | 'response'>('response');
  let rawText = $state('HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<p>hello</p>');
  let rawKind = $state<'request' | 'response'>('response');
  let rawMethod = $state('GET');
  let scope = $state('');
  let onlySelected = $state(true);

  let running = $state(false);
  let result = $state<RuleTestResult | null>(null);
  let output = $state<Uint8Array>(new Uint8Array());
  let epoch = $state(0);
  let failure = $state<string | null>(null);
  let failureList = $state<string[]>([]);

  const names = $derived(Object.fromEntries(rules.draft.map((r) => [r.id, r.name])));
  const CHANGES_SHOWN = 200;

  async function loadPicks() {
    try {
      picks = await recentExchanges();
      pickError = null;
      if (exchange === '' && picks.length > 0) exchange = picks[0].id;
    } catch (e) {
      pickError = e instanceof Error ? e.message : String(e);
    }
  }

  async function run() {
    if (running) return;
    let source: TestSource;
    if (mode === 'exchange') {
      if (exchange === '') {
        failure = 'Pick a recorded exchange first.';
        failureList = [];
        return;
      }
      source = { exchange, side };
    } else {
      source = { raw: rawToBase64(rawText), kind: rawKind };
      if (rawKind === 'response' && rawMethod.trim() !== '') source = { ...source, method: rawMethod.trim() };
    }
    running = true;
    failure = null;
    failureList = [];
    try {
      const r = await testRules(
        buildTestBody({ rules: rules.draft, source, onlyId: onlySelected ? ruleId : null, scope: scope || null }),
      );
      result = r;
      output = base64ToBytes(r.output);
      epoch += 1; // ByteEditor seeds once at mount: remount for the new document
    } catch (e) {
      result = null;
      failure = e instanceof Error ? e.message : String(e);
      failureList = e instanceof ApiError ? e.errors.map((x) => x.message || x.code) : [];
    } finally {
      running = false;
    }
  }

  onMount(() => {
    void loadPicks();
    return keymap.register('rule-test', () => void run());
  });

  const label = (p: PickRow) => `${p.method ?? '?'} ${p.host ?? ''}${p.path ?? ''} ${p.status ?? ''}`.trim();
</script>

<section class="pane" data-testid="rule-test-pane">
  <header class="head">
    <h2>Test</h2>
    <Segmented
      label="Source"
      size="sm"
      options={[
        { value: 'exchange', label: 'Exchange', testid: 'test-src-exchange' },
        { value: 'raw', label: 'Paste raw', testid: 'test-src-raw' },
      ]}
      value={mode}
      onchange={(v) => (mode = v)}
    />
  </header>

  {#if mode === 'exchange'}
    <div class="row">
      <label>
        <span class="lbl">Exchange</span>
        <Select data-testid="test-exchange" value={exchange} onchange={(e) => (exchange = e.currentTarget.value)}>
          {#if picks.length === 0}<option value="">(no recorded exchanges)</option>{/if}
          {#each picks as p (p.id)}<option value={p.id}>{label(p)}</option>{/each}
        </Select>
      </label>
      <Segmented
        label="Side"
        size="sm"
        options={[
          { value: 'request', label: 'Request', testid: 'test-side-request' },
          { value: 'response', label: 'Response', testid: 'test-side-response' },
        ]}
        value={side}
        onchange={(v) => (side = v)}
      />
    </div>
    {#if pickError}<p class="err" role="alert" data-testid="test-pick-error">{pickError}</p>{/if}
  {:else}
    <div class="row">
      <label>
        <span class="lbl">Message</span>
        <Select data-testid="test-raw-kind" value={rawKind} onchange={(e) => (rawKind = e.currentTarget.value as 'request' | 'response')}>
          <option value="request">Request</option>
          <option value="response">Response</option>
        </Select>
      </label>
      {#if rawKind === 'response'}
        <label>
          <span class="lbl">Answers a</span>
          <input class="method" data-testid="test-raw-method" bind:value={rawMethod} aria-label="Method of the request it answers" />
        </label>
      {/if}
    </div>
    <textarea class="raw" data-testid="test-raw" rows="6" spellcheck="false" aria-label="Raw HTTP message" bind:value={rawText}></textarea>
  {/if}

  <div class="row">
    <label>
      <span class="lbl">Scope seen by the rules</span>
      <Select data-testid="test-scope" value={scope} onchange={(e) => (scope = e.currentTarget.value)}>
        <option value="">Default</option>
        <option value="in">in scope</option>
        <option value="out">out of scope</option>
        <option value="empty">empty scope</option>
        <option value="host-mismatch">host mismatch</option>
      </Select>
    </label>
    <label class="check">
      <input type="checkbox" data-testid="test-only" bind:checked={onlySelected} disabled={ruleId === null} />
      Only the selected rule
    </label>
  </div>

  <div class="row">
    <Button variant="primary" data-testid="test-run" kbd={chordLabel('rule-test')} disabled={running} onclick={() => void run()}
      >Run</Button
    >
    {#if result}
      <span class="summary" data-testid="test-summary">
        {result.changes.length}{result.changes_truncated ? '+' : ''} {result.changes.length === 1 ? 'change' : 'changes'} · {(result.elapsed_us / 1000).toFixed(2)} ms
      </span>
    {/if}
  </div>

  {#if failure}
    <div class="err" role="alert" data-testid="test-error">
      <p>{failure}</p>
      {#if failureList.length > 0}
        <ul>{#each failureList as m, i (i)}<li>{m}</li>{/each}</ul>
      {/if}
    </div>
  {/if}

  {#if result}
    <div class="notices">
      {#if result.truncated_input}
        <Chip tone="warn">
          <span data-testid="test-truncated-input">Input cut at 4 MiB: body rules were skipped and the body passed through.</span>
        </Chip>
      {/if}
      {#if result.changes_truncated}
        <Chip tone="warn">
          <span data-testid="test-changes-truncated">Only the first 10,000 changes are listed; the output is complete.</span>
        </Chip>
      {/if}
    </div>
    <div class="out" data-testid="test-output">
      {#key epoch}
        <ByteEditor bind:bytes={output} readonly showCopyRaw={false} />
      {/key}
    </div>
    <h3>Changes</h3>
    {#if result.changes.length === 0}
      <p class="none" data-testid="test-no-changes">No changes.</p>
    {:else}
      <ol class="list" data-testid="test-changes">
        {#each result.changes.slice(0, CHANGES_SHOWN) as c, i (i)}
          <li data-testid="test-change">{describeChange(c, names)}</li>
        {/each}
      </ol>
      {#if result.changes.length > CHANGES_SHOWN}
        <p class="none">…and {result.changes.length - CHANGES_SHOWN} more.</p>
      {/if}
    {/if}
    <h3>Per rule</h3>
    <ul class="list" data-testid="test-per-rule">
      {#each result.per_rule as o, i (i)}
        <li data-testid="test-outcome" data-outcome={o.outcome}>{describeOutcome(o, names)}</li>
      {/each}
    </ul>
  {/if}
</section>

<style>
  .pane {
    display: flex;
    flex-direction: column;
    gap: var(--s-2);
    min-width: 0;
  }
  .head {
    display: flex;
    align-items: center;
    gap: var(--s-3);
  }
  h2,
  h3 {
    margin: 0;
    font-size: var(--fs-md);
    font-weight: 600;
  }
  h3 {
    font-size: var(--fs-sm);
    color: var(--fg-muted);
  }
  .row {
    display: flex;
    flex-wrap: wrap;
    align-items: flex-end;
    gap: var(--s-3);
  }
  label {
    display: flex;
    flex-direction: column;
    gap: var(--s-1);
    min-width: 0;
  }
  label.check {
    flex-direction: row;
    align-items: center;
    gap: var(--s-2);
  }
  .lbl {
    font-size: var(--fs-sm);
    color: var(--fg-muted);
  }
  .method {
    width: 6rem;
    height: var(--control-h-md);
    font: inherit;
    color: var(--fg);
    background: var(--bg-sunken);
    border: 1px solid var(--border);
    border-radius: var(--r-1);
    padding: 0 var(--s-2);
  }
  .raw {
    font-family: var(--font-mono);
    font-size: var(--fs-sm);
    color: var(--fg);
    background: var(--bg-sunken);
    border: 1px solid var(--border);
    border-radius: var(--r-1);
    padding: var(--s-2);
    width: 100%;
    box-sizing: border-box;
  }
  .summary,
  .none {
    margin: 0;
    font-size: var(--fs-sm);
    color: var(--fg-muted);
  }
  .err {
    margin: 0;
    padding: var(--s-2) var(--s-3);
    color: var(--danger-fg);
    background: var(--danger-bg);
    border-radius: var(--r-1);
    overflow-wrap: anywhere;
  }
  .err p {
    margin: 0;
  }
  .notices {
    display: flex;
    flex-wrap: wrap;
    gap: var(--s-2);
  }
  .out {
    min-height: 6rem;
    max-height: 18rem;
    overflow: auto;
    border: 1px solid var(--border);
    border-radius: var(--r-1);
  }
  .list {
    margin: 0;
    padding-left: var(--s-5);
    font-size: var(--fs-sm);
    font-family: var(--font-mono);
    overflow-wrap: anywhere;
  }
</style>
