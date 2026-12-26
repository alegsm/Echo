<script lang="ts">
  import { onDestroy, tick } from 'svelte';
  import type { HostedMode, LiveModel } from '#lib/core/settings.ts';
  import { getDashboardContext } from '../context';
  import { saveModeChoice, selectionLocked, type ProviderOperation } from './provider-selection';

  /** `live` is the catalog entry of the model. `rate` and `warning` are the IDs of the lines that price the mode and say what its key needs. */
  let { live, operation, rate, warning }: { live: LiveModel; operation: ProviderOperation; rate: string; warning?: string } = $props();
  const ctx = getDashboardContext();
  const modes = { regular: 'Regular', live: 'Live' } as const satisfies Record<HostedMode, string>;
  const stored = $derived(ctx.settings()[live.setting]);
  // Both cards are on one page, so the names and IDs carry the provider.
  const noticeId = $derived(`live-notice-${live.id}`);
  const locked = $derived(selectionLocked(ctx, operation));
  let error = $state<string>();
  let group: HTMLFieldSetElement;
  let mounted = true;
  onDestroy(() => { mounted = false; });

  const checked = () => group.querySelector<HTMLInputElement>(`input[value="${stored}"]`)!;

  async function choose(mode: HostedMode) {
    // The group shows only what is saved, also while a save runs.
    checked().checked = true;
    // A mouse need not focus the choice, so only a group that has the focus gets it back.
    const focused = group.contains(document.activeElement);
    error = undefined;
    const message = await saveModeChoice(ctx, operation, live.setting, mode);
    if (!mounted) return;
    error = message;
    // The lock disables the choices, which can drop their focus. After a refusal it can also still be on the wrong one.
    await tick();
    const active = document.activeElement;
    if (mounted && focused && (active === document.body || group.contains(active))) checked().focus();
  }
</script>

<div class="mode-choice">
  <fieldset bind:this={group} aria-describedby={[rate, stored === 'live' && noticeId, warning].filter(Boolean).join(' ')}>
    <legend>{live.legend}</legend>
    {#each Object.entries(modes) as [mode, label] (mode)}
      <label>
        <input type="radio" name="live-mode-{live.id}" value={mode} disabled={locked} checked={stored === mode}
          onchange={() => void choose(mode as HostedMode)} />
        {label}
      </label>
    {/each}
  </fieldset>
  <!-- This stays mounted, so screen readers announce the notice when Live is saved. -->
  <p id={noticeId} role="status">{stored === 'live' ? live.notice : ''}</p>
  {#if error}<p class="error" role="alert">{error}</p>{/if}
</div>

<style>
  .mode-choice { display: grid; gap: 4px; }
  fieldset { display: flex; align-items: center; flex-wrap: wrap; gap: 0 16px; min-width: 0; margin: 0; padding: 0; border: 0; }
  legend { padding: 0; font: var(--t-label); color: var(--echo-fg); }
  label { position: relative; display: flex; align-items: center; gap: 6px; min-height: 32px; font: var(--t-body); color: var(--echo-fg); cursor: pointer; }
  label:has(:disabled) { opacity: .45; cursor: default; }
  input { margin: 0; border-radius: 50%; accent-color: var(--tone-record); }
  /* WebKit draws no shadow on a native radio, and can drop :focus-visible when a save gives the focus back.
     So the label shows the focus, inside its own height, and the radio leaves out the shared shadow. */
  label:focus-within::before { content: ''; position: absolute; inset: 2px -6px; border-radius: var(--r-control); outline: 2px solid var(--tone-record); pointer-events: none; }
  .mode-choice label input:focus { box-shadow: none; }
  p { margin: 0; font: var(--t-meta); color: var(--echo-fg-2); }
  p:empty { display: contents; }
  .error { color: var(--tone-error-text); overflow-wrap: anywhere; }
</style>
