<script lang="ts">
  import CorrectionDisclosure from './CorrectionDisclosure.svelte';
  import { tick } from 'svelte';
  import { companyName } from '#lib/core/settings.ts';
  import type { HostedModelId } from '#lib/runtime/desktop/polish-client.ts';
  import { getDashboardContext, getKeys } from '../context';
  import { keyStates, type KeyUse } from './key-controller';
  import KeyEditor from './KeyEditor.svelte';
  import { hostedProviders, models } from './polish-catalog';
  import type { PolishController } from './polish-controller';

  let { polish, id }: { polish: PolishController; id: HostedModelId } = $props();
  const ctx = getDashboardContext();
  const keys = getKeys();
  const controller = $derived(polish.hosted);
  const view = $derived(controller.state);
  const token = $derived(controller.proof());
  const blocked = $derived(controller.blocked());
  const allowed = $derived(controller.allowed());
  const usable = $derived(controller.usable(id));
  const provider = $derived(hostedProviders[id]);
  const name = $derived(companyName(provider));
  const use = $derived<KeyUse>({ kind: 'correction', id });
  const keyState = $derived(keys.keyState(use));
  const locked = $derived(keys.locked() || polish.locked());
  const operation = $derived(keys.state.snapshot?.operation);
  const grant = $derived(polish.state.status?.hosted);
  const activeLocal = $derived(polish.state.status?.activeModelId);
  const active = $derived(!!grant?.active && grant.modelId === id);
  const action = $derived(keys.removable(use) ? 'Manage key' : 'Add key');
  let editing = $state(false);
  let panel: HTMLDivElement;
  let feedback: HTMLParagraphElement;
  let waiting = false;

  // A control of the permission step can disappear or lose its action while it has the focus.
  // Focus waits on the status line and returns to the step once the user can act again.
  $effect.pre(() => {
    void [token, allowed, usable, blocked, active, operation?.phase];
    const focused = document.activeElement;
    if (!panel?.isConnected || !(focused instanceof window.HTMLElement) || !panel.contains(focused)
      || focused.closest('.key-editor') || (focused === feedback && !waiting)) return;
    void tick().then(() => {
      const now = document.activeElement;
      if (!panel?.isConnected || (now && now !== document.body && now !== focused)) return;
      const lost = !focused.isConnected || focused.matches(':disabled');
      if (!lost && focused !== feedback) return;
      waiting = blocked;
      (blocked ? feedback : panel.querySelector<HTMLElement>('.primary') ?? feedback).focus();
    });
  });

  async function edit(trigger: HTMLButtonElement) {
    if (locked) return;
    editing = !editing;
    await tick();
    if (editing && panel?.isConnected && [trigger, document.body].includes(document.activeElement as HTMLElement)) {
      panel.querySelector<HTMLElement>('#provider-key:enabled')?.focus();
    }
  }
</script>

<div class="setup" bind:this={panel}>
  <p role="status" tabindex="-1" bind:this={feedback}>
    {#if view.pending}Activating AI Correction…
    {:else if allowed && usable}Ready. Select Use {models[id].name} to start AI Correction.
    {:else if editing}{name} key for AI Correction
    {:else if keys.progress()}{keys.progress()}
    {:else if keys.state.reading || polish.state.reading}Checking status…
    {:else}Key: {keyStates[keyState]}{/if}
  </p>
  {#if view.error}<p role="alert">{view.error}</p>{/if}
  {#if keys.state.unavailable || polish.state.localError === 'unreachable'}
    <p role="alert">AI Correction status unavailable. Retry to check the current model and keys.</p>
    <button type="button" disabled={keys.state.reading || polish.state.reading} onclick={polish.refresh}>Retry connection</button>
  {:else}
    {#if active}
      <!-- The model already has its permission, shown above with Turn off and Revoke. -->
    {:else if usable}
      {#if polish.strength.canActivate() && polish.state.editor.saved && polish.state.editor.preview}
        <CorrectionDisclosure id="disclosure" model={id}
          instructions={polish.state.editor.saved} language={polish.state.editor.preview.language} />
      {/if}
      {#if activeLocal}
        <p>Stop {models[activeLocal].name} before using a hosted model.</p>
      {:else if !polish.strength.canActivate()}
        <p>{polish.strength.dirty() ? 'Save or cancel your Strength changes before allowing access.' : 'Review saved instructions before allowing access.'}</p>
      {:else if allowed}
        <div class="actions">
          <button class="primary" type="button" data-token={token} disabled={blocked} aria-describedby="disclosure"
            onclick={e => controller.activate(e.currentTarget.dataset.token)}>Use {models[id].name}</button>
          <button type="button" disabled={blocked} onclick={controller.reset}>Cancel</button>
        </div>
      {:else}
        <button class="primary" type="button" data-token={token} disabled={blocked} aria-describedby="disclosure"
          onclick={e => controller.allow(e.currentTarget.dataset.token)}>Allow {models[id].name}</button>
      {/if}
    {:else if !keys.chosen(use)}
      <p>Select {action}, then compare your Groq keys to choose one for AI Correction.</p>
    {:else if keyState === 'invalid' && keys.refusedForSpeech(use)}
      <p>{name} refused this key for Transcription. Select Check key in Transcription or replace the key before you allow access.</p>
    {:else if keyState === 'invalid' || keys.access(use) === 'denied'}
      <p>Check or replace the {name} key before you allow access.</p>
    {/if}
    <div class="actions">
      <button type="button" aria-label="{action} for {name}" aria-expanded={editing} disabled={locked}
        onclick={e => edit(e.currentTarget)}>{action}</button>
      {#if !editing && operation?.phase === 'checking'}
        <button type="button" data-operation={operation.operationId} disabled={!!keys.state.cancelling || polish.locked()}
          onclick={e => keys.cancel(e.currentTarget.dataset.operation)}>Cancel</button>
      {/if}
      {#if provider === 'groq'}
        <button class="link" type="button" onclick={() => ctx.setActiveTab('providers')}>Open Transcription →</button>
      {/if}
    </div>
    {#if editing}<KeyEditor {use} />{/if}
  {/if}
  {#if polish.state.status?.operationId}<p>Wait for local setup to finish before changing keys or activating AI Correction.</p>{/if}
</div>

<style>
  .setup { display: grid; grid-template-columns: minmax(0, 1fr); gap: 9px; }
  .actions { display: flex; align-items: center; flex-wrap: wrap; gap: 7px; }
  p { margin: 0; color: var(--echo-fg-2); font: var(--t-meta); }
  [role=status] { color: var(--echo-fg); }
  [role=alert] { color: var(--tone-error-text); }
  [role=status]:focus-visible { outline: 2px solid var(--tone-record); outline-offset: 2px; }
</style>
