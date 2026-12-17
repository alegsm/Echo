<script lang="ts">
  import { onMount, tick, untrack } from 'svelte';
  import { invoke } from '@tauri-apps/api/core';
  import { createReplacementsClient } from '#lib/runtime/desktop/replacements-client.ts';
  import DashboardCard from '../layout/DashboardCard.svelte';
  import { createReplacementsController, type ReplacementsState } from './replacements-controller';

  let { editor }: { editor: ReplacementsState } = $props();
  const fields = ['heardAs', 'write'] as const;
  let root: HTMLDivElement;
  const actions = createReplacementsController(untrack(() => editor), createReplacementsClient({ invoke }), async (target, index) => {
    await tick();
    const control = root?.querySelectorAll<HTMLElement>(`[data-focus="${target}"]`)[index ?? 0];
    control?.focus();
  });
  onMount(() => { if (!editor.error) void actions.load(); });
  let rules = $derived(editor.snapshot?.rules ?? []);
  let locked = $derived(!editor.snapshot || editor.pending || actions.stale());
  let blocked = $derived(actions.blocked());
</script>

<div class="replacements" bind:this={root}>
  <DashboardCard padding="var(--card-pad)">
    {#if editor.snapshot || actions.hasDraft()}
      <form onsubmit={(event) => { event.preventDefault(); void actions.submit(); }}>
        <div class="fields">
          {#each fields as field}
            {@const invalid = editor.error?.field === field}
            <label>
              {field === 'heardAs' ? 'Heard as' : 'Write'}
              <textarea rows="1" name={field} data-focus={field} value={editor.draft[field]}
                placeholder={field === 'heardAs' ? 'For example, echo app' : 'Echo'}
                autocomplete="off" spellcheck={false} readonly={locked}
                aria-invalid={invalid} aria-describedby={invalid ? 'replacement-error' : undefined}
                oninput={(event) => actions.input(field, event.currentTarget.value)}></textarea>
            </label>
          {/each}
        </div>
        <div class="form-actions">
          <p>Up to 128 UTF-8 bytes per field.</p>
          {#if actions.hasDraft()}
            <button type="button" disabled={editor.pending || !editor.snapshot} onclick={() => void actions.cancel()}>Cancel</button>
          {/if}
          <button type="submit" class="primary" disabled={locked}>{editor.edit ? 'Save changes' : 'Add rule'}</button>
        </div>
      </form>
    {/if}
    {#if editor.pending}
      <p role="status">{editor.snapshot ? 'Saving…' : 'Loading replacements…'}</p>
    {/if}
    {#if editor.error}
      <div class="feedback">
        <p id="replacement-error" tabindex="-1" data-focus="alert" role="alert">{editor.error.message}</p>
        {#if !editor.snapshot}
          <button type="button" data-focus="retry" onclick={() => void actions.load()}>Retry</button>
        {/if}
      </div>
    {/if}
  </DashboardCard>

  {#if editor.snapshot}
    <DashboardCard padding="var(--card-pad)">
      <h2>{rules.length} of 256 rules</h2>
      {#if !rules.length}
        <p>No replacements yet. Fill in Heard as and Write, then choose Add rule.</p>
      {:else}
        <ol aria-label="Replacement rules">
          {#each rules as rule, index}
            <li>
              <div class="pair">
                <span><span class="sr-only">Heard as </span>{rule.heardAs}</span>
                <span aria-hidden="true">→</span>
                <span><span class="sr-only">Write </span>{rule.write}</span>
              </div>
              <div class="row-actions">
                <button type="button" class="echo-switch" role="switch" data-focus="toggle" aria-checked={rule.enabled}
                  aria-label={`Enable replacement for ${rule.heardAs}`} disabled={blocked}
                  onclick={() => void actions.toggle(index)}></button>
                <button type="button" data-focus="edit" aria-label={`Edit replacement for ${rule.heardAs}`}
                  disabled={blocked} onclick={() => void actions.edit(index)}>Edit</button>
                <button type="button" data-focus="delete" aria-label={`Delete replacement for ${rule.heardAs}`}
                  disabled={blocked} onclick={() => void actions.remove(index)}>Delete</button>
              </div>
            </li>
          {/each}
        </ol>
      {/if}
    </DashboardCard>
  {/if}
</div>

<style>
  .replacements { display: flex; flex-direction: column; gap: var(--card-gap); min-width: 0; }
  .fields { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(100%, 180px), 1fr)); gap: 12px; }
  label { display: grid; min-width: 0; gap: 7px; font: var(--t-label); color: var(--echo-fg); }
  textarea { box-sizing: border-box; width: 100%; min-width: 0; min-height: 44px; padding: 11px 12px; resize: vertical; border: 0; border-radius: var(--r-control); background: var(--echo-well); box-shadow: inset 0 0 0 1px var(--echo-hairline); color: var(--echo-fg); font: var(--t-body); }
  textarea::placeholder { color: var(--echo-fg-3); }
  .form-actions, .row-actions, .feedback, li { display: flex; align-items: center; flex-wrap: wrap; gap: 8px; }
  .form-actions { margin-top: 12px; justify-content: flex-end; }
  .form-actions p, .feedback p { margin-right: auto; }
  button:not(.echo-switch) { border: 0; padding: 0 12px; min-height: 34px; border-radius: var(--r-bar); font: 500 13px/1 var(--font); color: var(--echo-fg); background: var(--echo-fill-1); cursor: pointer; }
  button:not(.echo-switch):hover:enabled { background: var(--echo-fill-3); }
  button[data-focus='delete']:hover:enabled { color: var(--tone-error-text); }
  button.primary, button.primary:hover:enabled { background: var(--echo-light); color: var(--echo-ink-on-light); }
  button:disabled { opacity: 0.45; cursor: default; }
  p { margin: 0; font: var(--t-meta); color: var(--echo-fg-2); }
  form + .feedback, [role='status'] { margin-top: 10px; }
  [role='alert'] { color: var(--tone-error-text); }
  h2 { margin: 0 0 8px; font: var(--t-caps); color: var(--echo-fg-2); letter-spacing: 0.08em; text-transform: uppercase; }
  ol { list-style: none; margin: 0; padding: 0; }
  li { padding: 10px 0; gap: 12px; }
  li + li { border-top: 1px solid var(--echo-divider); }
  li:last-child { padding-bottom: 0; }
  .pair { display: grid; grid-template-columns: minmax(0, 1fr) auto minmax(0, 1fr); flex: 1 1 240px; min-width: 0; gap: 10px; font: var(--t-label); }
  .sr-only { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); }
  .pair > span { white-space: pre-wrap; overflow-wrap: anywhere; }
  .pair span[aria-hidden] { color: var(--echo-fg-2); }
  .row-actions { margin-left: auto; }
  .echo-switch { margin-right: 6px; }
</style>
