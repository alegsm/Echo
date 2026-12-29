<script lang="ts">
  import CorrectionDisclosure from './CorrectionDisclosure.svelte';
  import { tick } from 'svelte';
  import { companyName } from '#lib/core/settings.ts';
  import type { HostedModelId, HostedTiming } from '#lib/runtime/desktop/polish-client.ts';
  import { getDashboardContext, getKeys } from '../context';
  import { keyStates, type KeyUse } from './key-controller';
  import KeyEditor from './KeyEditor.svelte';
  import { grantTiming, timings } from './hosted-polish-controller';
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
  const name = $derived(companyName(hostedProviders[id]));
  const use = $derived<KeyUse>({ kind: 'correction', id });
  const keyState = $derived(keys.keyState(use));
  const locked = $derived(keys.locked() || polish.locked());
  const operation = $derived(keys.state.snapshot?.operation);
  const activeLocal = $derived(polish.state.status?.activeModelId);
  const active = $derived(controller.active());
  const timing = $derived(controller.timing());
  const reviewed = $derived(polish.strength.canActivate());
  const useLabel = $derived(`Use ${models[id].name}${timing === 'live' ? ' · Live' : ''}`);
  // For Live the charge is part of what describes the buttons, right above them.
  const describedBy = $derived(timing === 'live' ? 'disclosure timing-live-help' : 'disclosure');
  const action = $derived(keys.removable(use) ? 'Manage key' : 'Add key');
  let editing = $state(false);
  let panel: HTMLDivElement;
  let feedback: HTMLParagraphElement;
  let waiting = false;

  // A control of the permission step can disappear or lose its action while it has the focus.
  // Focus waits on the status line and returns to the step once the user can act again.
  $effect.pre(() => {
    void [token, allowed, usable, blocked, active, view.changing, operation?.phase];
    const focused = document.activeElement;
    if (!panel?.isConnected || !(focused instanceof window.HTMLElement) || !panel.contains(focused)
      || focused.closest('.key-editor') || (focused === feedback && !waiting)) return;
    void tick().then(() => {
      const now = document.activeElement;
      if (!panel?.isConnected || (now && now !== document.body && now !== focused)) return;
      const lost = !focused.isConnected || focused.matches(':disabled');
      if (!lost && focused !== feedback) return;
      waiting = blocked;
      (blocked ? feedback : panel.querySelector<HTMLElement>('.primary, #change-timing') ?? feedback).focus();
    });
  });

  /** A choice that came too late is refused, and then its radio must not stay selected. */
  function choose(option: HostedTiming) {
    controller.choose(id, option);
    for (const radio of panel.querySelectorAll<HTMLInputElement>('input[name=correction-timing]')) {
      radio.checked = radio.value === timing;
    }
  }

  async function changeTiming() {
    controller.change();
    await tick();
    if (panel?.isConnected && view.changing) {
      panel.querySelector<HTMLInputElement>('input[name=correction-timing]:checked')?.focus();
    }
  }

  async function edit(trigger: HTMLButtonElement) {
    if (locked) return;
    controller.retract();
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
    {:else if allowed && usable}Ready. Select {useLabel} to start AI Correction.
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
    {#if active && !view.changing}
      <!-- The model already has its permission, shown above with Turn off and Revoke. -->
      {#if usable}
        <div class="actions"><button type="button" id="change-timing" disabled={blocked} onclick={changeTiming}>Change timing</button></div>
      {/if}
    {:else if usable}
      {#if reviewed && polish.state.editor.saved && polish.state.editor.preview}
        <CorrectionDisclosure id="disclosure" model={id} {timing}
          instructions={polish.state.editor.saved} language={polish.state.editor.preview.language} />
      {/if}
      {#if activeLocal}
        <p>Stop {models[activeLocal].name} before using a hosted model.</p>
      {:else if !reviewed}
        <p>{polish.strength.dirty() ? 'Save or cancel your Strength changes before allowing access.' : 'Review saved instructions before allowing access.'}</p>
      {:else}
        <fieldset aria-describedby={active ? 'timing-now' : undefined}>
          <legend>Correction timing</legend>
          {#each (['final', 'live'] as const) as option}
            <label>
              <input type="radio" name="correction-timing" id="timing-{option}" value={option} disabled={blocked}
                checked={timing === option} aria-describedby="timing-{option}-help" onchange={() => choose(option)} />
              {timings[option].name}
            </label>
            <p id="timing-{option}-help">{timings[option].help}</p>
          {/each}
        </fieldset>
        {#if active}
          <p id="timing-now">{models[id].name} stays on {timings[grantTiming(active)].name} until you allow and use another timing.</p>
        {/if}
      {/if}
      <div class="actions">
        {#if controller.cancellable()}
          <button type="button" disabled={blocked} onclick={controller.reset}>Cancel</button>
        {/if}
        {#if !activeLocal && reviewed && controller.proposes()}
          {#if allowed}
            <button class="primary" type="button" data-token={token} disabled={blocked} aria-describedby={describedBy}
              onclick={e => controller.activate(e.currentTarget.dataset.token)}>{useLabel}</button>
          {:else}
            <button class="primary" type="button" data-token={token} disabled={blocked} aria-describedby={describedBy}
              onclick={e => controller.allow(e.currentTarget.dataset.token)}>{timing === 'live' ? 'Allow drafts and final text' : `Allow ${models[id].name}`}</button>
          {/if}
        {/if}
      </div>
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
          onclick={e => {
            controller.cancelInspection();
            void keys.cancel(e.currentTarget.dataset.operation);
          }}>Cancel</button>
      {/if}
      {#if keys.shared(use)}
        <button class="link" type="button" onclick={() => ctx.setActiveTab('providers')}>Open Transcription →</button>
      {/if}
    </div>
    {#if editing}<div oninput={controller.retract}><KeyEditor {use} oncancel={controller.cancelInspection} /></div>{/if}
  {/if}
  {#if polish.state.status?.operationId}<p>Wait for local setup to finish before changing keys or activating AI Correction.</p>{/if}
</div>

<style>
  .setup { display: grid; grid-template-columns: minmax(0, 1fr); gap: 9px; }
  .actions { display: flex; align-items: center; flex-wrap: wrap; gap: 7px; }
  .actions:empty { display: none; }
  /* Room for the focus outline when scrolling stops at a button. */
  .actions button { scroll-margin: 6px; }
  fieldset { display: grid; grid-template-columns: minmax(0, 1fr); gap: 2px; min-width: 0; margin: 0; padding: 0; border: 0; }
  legend { padding: 0; color: var(--echo-fg); font: var(--t-label); }
  label { display: flex; align-items: center; gap: 7px; min-height: 32px; color: var(--echo-fg); font: var(--t-label); cursor: pointer; }
  label:has(:disabled) { opacity: .55; cursor: not-allowed; }
  input { flex: none; margin: 0; accent-color: var(--tone-record); }
  input:focus-visible { outline: 2px solid var(--tone-record); outline-offset: 2px; }
  p { margin: 0; color: var(--echo-fg-2); font: var(--t-meta); overflow-wrap: anywhere; }
  [role=status] { color: var(--echo-fg); }
  [role=alert] { color: var(--tone-error-text); }
  [role=status]:focus-visible { outline: 2px solid var(--tone-record); outline-offset: 2px; }
</style>
