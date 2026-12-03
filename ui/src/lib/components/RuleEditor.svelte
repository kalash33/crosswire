<script lang="ts">
  // The editor of one rule of the draft. Every edit goes through the store's
  // `update`, so field errors clear and an unsupported rule stays disabled.
  // Names, comments, patterns, replacements and server error text are
  // attacker-influenced: they reach the DOM only as input values and text
  // nodes, never as markup.
  import { rules, TARGETS, MATCH_TYPES, APPLIES, targetLabel, type DraftRule } from '../stores/rules.svelte';
  import Button from '../ui/Button.svelte';
  import Chip from '../ui/Chip.svelte';
  import Input from '../ui/Input.svelte';
  import Segmented from '../ui/Segmented.svelte';
  import Select from '../ui/Select.svelte';
  import { chordLabel } from '../keymap-hints.svelte';

  let { rule, index, total }: { rule: DraftRule; index: number; total: number } = $props();

  const supported = $derived(rules.supported(rule));
  const dirty = $derived(rules.ruleDirty(rule.id));
  const knownTarget = $derived(TARGETS.some((t) => t.value === rule.target));
  const stats = $derived(rules.statsFor(rule.id));
  const skipped = $derived(
    stats
      ? stats.skipped.too_large +
          stats.skipped.encoded +
          stats.skipped.streaming +
          stats.skipped.expect_continue +
          stats.skipped.budget
      : 0,
  );

  const hint = $derived.by(() => {
    if (rule.target.endsWith('-header')) {
      return 'Matches each header line on its own (^ and $ anchor the line). An empty pattern adds the replacement as a new header; an empty result removes the line.';
    }
    if (rule.target.endsWith('-first-line')) {
      return 'Matches the start line without its line ending. The result may not be empty, and the replacement may not contain a line break.';
    }
    return 'Matches the whole body, de-chunked. Compressed responses are skipped (see the counters).';
  });
</script>

{#snippet err(field: string)}
  {#each rules.errorsFor(rule.id, field) as e (e.code + e.message)}
    <p class="field-error" role="alert" data-testid="rule-error" data-field={field} data-code={e.code}>
      {e.message || e.code}
    </p>
  {/each}
{/snippet}

<section class="editor" data-testid="rule-editor" data-rule-id={rule.id}>
  <header class="head">
    <h2>Rule {index + 1} of {total}</h2>
    {#if dirty}<span class="unsaved" data-testid="rule-unsaved">unsaved ●</span>{/if}
    {#if !rule.enabled}<Chip tone="neutral">disabled</Chip>{/if}
    {#if rules.errorsFor(rule.id).length > 0}<Chip tone="warn">not saved: fix the errors below</Chip>{/if}
  </header>

  <label class="check">
    <input
      type="checkbox"
      data-testid="rule-enabled"
      checked={rule.enabled}
      disabled={!supported}
      onchange={(e) => rules.update(rule.id, { enabled: e.currentTarget.checked })}
    />
    Enabled{#if chordLabel('rule-toggle')}<span class="hintkey">({chordLabel('rule-toggle')})</span>{/if}
  </label>
  {#if !supported}
    <p class="note" data-testid="rule-unsupported">
      This rule uses a target or match type this version does not know, so it must stay disabled. It is kept as it is.
    </p>
  {/if}
  {@render err('target')}
  {@render err('match.type')}

  <div class="row">
    <label class="grow">
      <span class="lbl">Name</span>
      <Input
        data-testid="rule-name"
        value={rule.name}
        oninput={(e) => rules.update(rule.id, { name: e.currentTarget.value })}
        placeholder="What this rule does"
      />
    </label>
  </div>
  {@render err('name')}

  <div class="row">
    <label>
      <span class="lbl">Target</span>
      <Select
        data-testid="rule-target"
        value={rule.target}
        onchange={(e) => rules.update(rule.id, { target: e.currentTarget.value })}
      >
        {#if !knownTarget}<option value={rule.target}>{rule.target} (unknown)</option>{/if}
        {#each TARGETS as t (t.value)}<option value={t.value}>{t.label}</option>{/each}
      </Select>
    </label>
    <label>
      <span class="lbl">Applies to</span>
      <Select
        data-testid="rule-applies"
        value={rule.applies_to}
        onchange={(e) => rules.update(rule.id, { applies_to: e.currentTarget.value })}
      >
        {#each APPLIES as a (a.value)}<option value={a.value}>{a.label}</option>{/each}
      </Select>
    </label>
  </div>

  <div class="row">
    <div class="seg">
      <span class="lbl">Match</span>
      <Segmented
        label="Match type"
        options={MATCH_TYPES.map((m) => ({ value: m.value, label: m.label, testid: `rule-type-${m.value}` }))}
        value={rule.match.type as 'regex' | 'literal'}
        onchange={(v) => rules.update(rule.id, { match: { type: v } })}
      />
    </div>
    <label class="check">
      <input
        type="checkbox"
        data-testid="rule-ignore-case"
        checked={rule.match.case_insensitive}
        onchange={(e) => rules.update(rule.id, { match: { case_insensitive: e.currentTarget.checked } })}
      />
      Ignore case
    </label>
  </div>

  <label>
    <span class="lbl">Pattern</span>
    <Input
      mono
      data-testid="rule-pattern"
      value={rule.match.pattern}
      oninput={(e) => rules.update(rule.id, { match: { pattern: e.currentTarget.value } })}
      placeholder={rule.match.type === 'regex' ? '^Content-Security-Policy:.*$' : 'text to find'}
      spellcheck="false"
      autocomplete="off"
    />
  </label>
  {@render err('match.pattern')}

  <label>
    <span class="lbl">Replace</span>
    <Input
      mono
      data-testid="rule-replace"
      value={rule.replace}
      oninput={(e) => rules.update(rule.id, { replace: e.currentTarget.value })}
      placeholder="Replacement"
      spellcheck="false"
      autocomplete="off"
    />
  </label>
  {@render err('replace')}
  <p class="hint" data-testid="rule-hint">{hint}</p>
  <p class="hint">
    Template: <code>$1</code> or <code>${'{1}'}</code> inserts a capture group, <code>$$</code> is a literal
    <code>$</code>; <code>${'{name}'}</code> arrives in 0.3.
  </p>

  <label>
    <span class="lbl">Comment</span>
    <textarea
      class="comment"
      data-testid="rule-comment"
      rows="2"
      value={rule.comment}
      oninput={(e) => rules.update(rule.id, { comment: e.currentTarget.value })}
    ></textarea>
  </label>
  {@render err('comment')}
  {@render err('id')}

  <p class="stats" data-testid="rule-stats">
    {#if stats}
      {stats.hits} hits on {stats.messages} messages{#if stats.failed > 0}, {stats.failed} failed{/if}{#if stats.capped > 0}, {stats.capped} capped{/if}{#if skipped > 0}, {skipped} skipped{/if}
    {:else}
      No counters yet: they start when the rule is saved enabled.
    {/if}
    <span class="faint">(target: {targetLabel(rule.target)})</span>
  </p>

  <div class="actions">
    <Button variant="primary" data-testid="rule-save" disabled={!rules.dirty || rules.saving} onclick={() => void rules.save()}
      >Save rules</Button
    >
    <Button data-testid="rule-revert" disabled={!dirty} onclick={() => rules.revert(rule.id)}>Revert</Button>
    <Button variant="danger" data-testid="rule-delete" onclick={() => rules.remove(rule.id)}>Delete</Button>
    <span class="spacer"></span>
    <Button
      size="sm"
      data-testid="rule-up"
      icon="chevron-up"
      kbd={chordLabel('rule-move-up')}
      disabled={index === 0}
      onclick={() => rules.move(rule.id, -1)}>Move up</Button
    >
    <Button
      size="sm"
      data-testid="rule-down"
      icon="chevron-down"
      kbd={chordLabel('rule-move-down')}
      disabled={index === total - 1}
      onclick={() => rules.move(rule.id, 1)}>Move down</Button
    >
  </div>
</section>

<style>
  .editor {
    display: flex;
    flex-direction: column;
    gap: var(--s-2);
    min-width: 0;
  }
  .head {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--s-2);
  }
  h2 {
    margin: 0;
    font-size: var(--fs-md);
    font-weight: 600;
  }
  .unsaved {
    color: var(--warn-fg);
    font-size: var(--fs-sm);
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
  .row {
    display: flex;
    flex-wrap: wrap;
    align-items: flex-end;
    gap: var(--s-3);
  }
  .grow {
    flex: 1 1 14rem;
  }
  .seg {
    display: flex;
    flex-direction: column;
    gap: var(--s-1);
  }
  .comment {
    font: inherit;
    font-size: var(--fs-md);
    color: var(--fg);
    background: var(--bg-sunken);
    border: 1px solid var(--border);
    border-radius: var(--r-1);
    padding: var(--s-1) var(--s-2);
    resize: vertical;
  }
  .field-error {
    margin: 0;
    padding: var(--s-1) var(--s-2);
    color: var(--danger-fg);
    background: var(--danger-bg);
    border-radius: var(--r-1);
    font-size: var(--fs-sm);
    overflow-wrap: anywhere;
  }
  .hint,
  .note {
    margin: 0;
    font-size: var(--fs-sm);
    color: var(--fg-muted);
  }
  .note {
    color: var(--warn-fg);
  }
  .hintkey {
    color: var(--fg-faint);
    font-size: var(--fs-sm);
  }
  .stats {
    margin: 0;
    font-size: var(--fs-sm);
    color: var(--fg-muted);
  }
  .faint {
    color: var(--fg-faint);
  }
  .actions {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--s-2);
    margin-top: var(--s-1);
  }
  .spacer {
    flex: 1 1 auto;
  }
</style>
