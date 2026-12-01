<script lang="ts">
  import type { RulesDto } from '../api/intercept';
  import { intercept } from '../stores/intercept.svelte';
  import Button from '../ui/Button.svelte';
  import Input from '../ui/Input.svelte';
  import Select from '../ui/Select.svelte';
  import { toasts } from '../ui/toasts.svelte';

  // Local draft of the rules; Save PUTs it. Rule strings are attacker-influenced
  // text: bound to <input> values only, never injected as markup.
  const copyRules = (r: RulesDto): RulesDto => ({
    ...r,
    skip_extensions: [...r.skip_extensions],
    skip_mime_types: [...r.skip_mime_types],
  });
  let draft = $state<RulesDto>(copyRules(intercept.rules));
  let extText = $state(intercept.rules.skip_extensions.join(', '));
  let mimeText = $state(intercept.rules.skip_mime_types.join(', '));
  let saved = $state(false);

  // Re-seed when the server's rules change underneath us (e.g. after refresh).
  let lastSeen = JSON.stringify(intercept.rules);
  $effect(() => {
    const now = JSON.stringify(intercept.rules);
    if (now !== lastSeen) {
      lastSeen = now;
      draft = copyRules(intercept.rules);
      extText = draft.skip_extensions.join(', ');
      mimeText = draft.skip_mime_types.join(', ');
    }
  });

  async function save() {
    const skip_extensions = extText
      .split(/[,\s]+/)
      .map((s) => s.trim().replace(/^\./, ''))
      .filter((s) => s !== '');
    // Media type prefixes (`image/`, `text/css`); commas or whitespace separate.
    const skip_mime_types = mimeText
      .split(/[,\s]+/)
      .map((s) => s.trim())
      .filter((s) => s !== '');
    await intercept.putRules({ ...draft, skip_extensions, skip_mime_types });
    saved = intercept.error === null;
    if (saved) toasts.push({ kind: 'success', text: 'Intercept rules saved' });
    else toasts.push({ kind: 'error', text: intercept.error ?? 'Could not save rules' });
  }
</script>

<form
  class="rules"
  data-testid="rules-editor"
  onsubmit={(e) => {
    e.preventDefault();
    void save();
  }}
>
  <label>
    Skip extensions
    <Input data-testid="rules-skip-ext" bind:value={extText} placeholder="png, jpg, css" />
  </label>
  <label>
    Never hold response types
    <Input data-testid="rules-skip-mime" bind:value={mimeText} placeholder="image/, font/, text/css" />
  </label>
  <label class="inline">
    <input type="checkbox" data-testid="rules-hold-responses" bind:checked={draft.hold_responses} />
    Hold responses
  </label>
  <label class="inline">
    <input type="checkbox" data-testid="rules-skip-oos" bind:checked={draft.skip_out_of_scope} />
    Skip out-of-scope
  </label>
  <label>
    On overflow
    <Select data-testid="rules-overflow" bind:value={draft.overflow}>
      <option value="forward-newest">forward newest</option>
      <option value="forward-oldest">forward oldest</option>
    </Select>
  </label>
  <label>
    On timeout
    <Select data-testid="rules-timeout" bind:value={draft.on_timeout}>
      <option value="forward">forward</option>
      <option value="respond-504">respond 504</option>
    </Select>
  </label>
  <label>
    On response timeout
    <Select data-testid="rules-response-timeout" bind:value={draft.response_on_timeout}>
      <option value="forward">forward</option>
      <option value="drop">drop</option>
    </Select>
  </label>
  <div class="foot">
    <Button type="submit" variant="primary" data-testid="rules-save">Save rules</Button>
    {#if saved}<span class="saved" data-testid="rules-saved">saved</span>{/if}
  </div>
</form>

<style>
  .rules {
    display: flex;
    flex-direction: column;
    gap: var(--s-3);
    font-size: var(--fs-md);
  }
  label {
    display: flex;
    flex-direction: column;
    gap: var(--s-1);
    color: var(--fg-muted);
  }
  label.inline {
    flex-direction: row;
    align-items: center;
    gap: var(--s-2);
    color: var(--fg);
  }
  .foot {
    display: flex;
    align-items: center;
    gap: var(--s-3);
  }
  .saved {
    color: var(--ok-fg);
    font-size: var(--fs-sm);
  }
</style>
