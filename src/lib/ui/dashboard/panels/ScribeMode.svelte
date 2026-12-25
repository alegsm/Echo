<script lang="ts">
  import { onDestroy, tick } from 'svelte';
  import type { HostedMode } from '#lib/core/settings.ts';
  import { getDashboardContext } from '../context';
  import { liveNotice, saveScribeMode, selectionLocked, type ProviderOperation } from './provider-selection';

  /** `rate` and `warning` are the IDs of the lines that price the mode and say what its key needs. */
  let { operation, rate, warning }: { operation: ProviderOperation; rate: string; warning?: string } = $props();
  const ctx = getDashboardContext();
  const modes = { regular: 'Regular', live: 'Live' } as const satisfies Record<HostedMode, string>;
  const stored = $derived(ctx.settings().scribeMode);
  const locked = $derived(selectionLocked(ctx, operation));
  let error = $state<string>();
  let group: HTMLFieldSetElement;
  let mounted = true;
  onDestroy(() => { mounted = false; });

  const checked = () => group.querySelector<HTMLInputElement>(`input[value="${stored}"]`)!;

  async function choose(mode: HostedMode) {
    // The group shows only what is saved, also while a save runs.
    checked().checked = true;
    error = undefined;
    const message = await saveScribeMode(ctx, operation, mode);
    if (!mounted) return;
    error = message;
    // The lock disables the choices, which can drop their focus.
    await tick();
    if (mounted && document.activeElement === document.body) checked().focus();
  }
</script>

<div class="scribe-mode">
  <fieldset bind:this={group} aria-describedby={[rate, stored === 'live' && 'scribe-live-notice', warning].filter(Boolean).join(' ')}>
    <legend>Scribe mode</legend>
    {#each Object.entries(modes) as [mode, label] (mode)}
      <label>
        <input type="radio" name="scribe-mode" value={mode} disabled={locked} checked={stored === mode}
          onchange={() => void choose(mode as HostedMode)} />
        {label}
      </label>
    {/each}
  </fieldset>
  <!-- This stays mounted, so screen readers announce the notice when Live is saved. -->
  <p id="scribe-live-notice" role="status">{stored === 'live' ? liveNotice : ''}</p>
  {#if error}<p class="error" role="alert">{error}</p>{/if}
</div>

<style>
  .scribe-mode { display: grid; gap: 4px; }
  fieldset { display: flex; align-items: center; flex-wrap: wrap; gap: 0 16px; min-width: 0; margin: 0; padding: 0; border: 0; }
  legend { padding: 0; font: var(--t-label); color: var(--echo-fg); }
  label { display: flex; align-items: center; gap: 6px; min-height: 32px; font: var(--t-body); color: var(--echo-fg); cursor: pointer; }
  label:has(:disabled) { opacity: .45; cursor: default; }
  input { margin: 0; border-radius: 50%; accent-color: var(--tone-record); }
  p { margin: 0; font: var(--t-meta); color: var(--echo-fg-2); }
  p:empty { display: contents; }
  .error { color: var(--tone-error-text); overflow-wrap: anywhere; }
</style>
