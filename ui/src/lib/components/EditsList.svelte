<script lang="ts">
  // The recorded edits of one message: why, which rule, what op, where, and
  // `before → after`. All values are captured-path data rendered as text
  // (escaped bytes), never markup; the raw bytes are one click away in a
  // paged hex view.
  import HexWindow from './HexWindow.svelte';
  import type { DiffDto } from '../api/exchanges';
  import { base64ToBytes, inertText, reasonInfo, ruleLabel } from './edits';

  let {
    side,
    diffs,
    names,
  }: { side: 'req' | 'resp'; diffs: readonly DiffDto[]; names: Readonly<Record<string, string>> } = $props();

  const items = $derived(
    diffs
      .filter((d) => !reasonInfo(d.reason).truncated)
      .map((d) => {
        const before = base64ToBytes(d.before);
        const after = base64ToBytes(d.after);
        const r = reasonInfo(d.reason);
        return { d, r, before, after };
      }),
  );
  const truncated = $derived(diffs.some((d) => reasonInfo(d.reason).truncated));
</script>

<div class="edits" data-testid={`edits-${side}`}>
  {#each items as it, i (i)}
    <div class="edit" data-testid="edit-row">
      <div class="line">
        <span class="reason" data-testid="edit-reason">{it.r.label}</span>
        {#if it.r.rule !== null}
          <span class="rule" data-testid="edit-rule">{ruleLabel(it.r.rule, names)}</span>
        {/if}
        <span class="op">{it.d.op}</span>
        <span class="span">{it.d.span.start}–{it.d.span.end}</span>
      </div>
      <div class="change">
        <code class="before" data-testid="edit-before">{inertText(it.before)}</code>
        <span class="arrow" aria-label="becomes">→</span>
        <code class="after" data-testid="edit-after">{inertText(it.after)}</code>
      </div>
      <details class="hex">
        <summary>Hex</summary>
        <p class="cap">Before</p>
        <HexWindow bytes={it.before} testid="edit-before-hex" />
        <p class="cap">After</p>
        <HexWindow bytes={it.after} testid="edit-after-hex" />
      </details>
    </div>
  {/each}
  {#if truncated}
    <p class="note" data-testid="edits-truncated">
      Edits were truncated at the recording cap (1 MiB); later edits to this message are not listed.
    </p>
  {/if}
</div>

<style>
  .edits {
    display: flex;
    flex-direction: column;
    gap: var(--s-2);
    min-width: 0;
  }
  .edit {
    display: flex;
    flex-direction: column;
    gap: var(--s-1);
    padding: var(--s-1) var(--s-2);
    border-radius: var(--r-1);
    background: var(--bg-sunken);
    min-width: 0;
  }
  .line {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: var(--s-1) var(--s-2);
    font-size: var(--fs-sm);
  }
  .reason {
    font-family: var(--font-mono);
    color: var(--fg);
    overflow-wrap: anywhere;
  }
  .rule {
    color: var(--accent);
    overflow-wrap: anywhere;
  }
  .op,
  .span {
    font-family: var(--font-mono);
    font-size: var(--fs-xs);
    color: var(--fg-faint);
  }
  .change {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: var(--s-1) var(--s-2);
    font-size: var(--fs-sm);
    min-width: 0;
  }
  .before,
  .after {
    font-family: var(--font-mono);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    min-width: 0;
  }
  .before {
    color: var(--danger);
  }
  .arrow {
    color: var(--fg-faint);
  }
  .hex summary {
    cursor: pointer;
    font-size: var(--fs-xs);
    color: var(--fg-muted);
  }
  .cap,
  .note {
    margin: 0;
    font-size: var(--fs-xs);
    color: var(--fg-faint);
  }
  .note {
    font-size: var(--fs-sm);
    color: var(--warn);
  }
</style>
