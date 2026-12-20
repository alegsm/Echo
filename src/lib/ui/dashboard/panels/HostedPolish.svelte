<script lang="ts">
  import CorrectionDisclosure from './CorrectionDisclosure.svelte';
  import { tick } from 'svelte';
  import type { HostedModelId } from '#lib/runtime/desktop/polish-client.ts';
  import { getDashboardContext } from '../context';
  import { hostedProviders, models, providers } from './polish-catalog';
  import { validDraft } from './hosted-polish-controller';
  import type { PolishController } from './polish-controller';

  let { polish, id }: { polish: PolishController; id: HostedModelId } = $props();
  const ctx = getDashboardContext();
  const controller = $derived(polish.hosted);
  const view = $derived(controller.state);
  const step = $derived(view.step);
  const token = $derived(controller.proof());
  // An unrelated provider update changes the action token. Keep the masked
  // input until the controller ends this edit or invalidates its inspection.
  const editing = $derived(step === 'create' || step === 'replace');
  const blocked = $derived(controller.blocked());
  const provider = $derived(hostedProviders[id]);
  const name = $derived(providers[provider]);
  const hint = $derived(controller.speechHint(provider));
  const dedicated = $derived(controller.entry('dedicated'));
  const row = $derived(controller.entry());
  const operation = $derived(view.snapshot?.operation);
  const activeLocal = $derived(polish.state.status?.activeModelId);
  const source = $derived(view.source === 'transcription' ? 'Transcription' : 'AI Correction');
  const phases = { checking: 'Checking', committing: 'Updating', verifying: 'Verifying', cancelling: 'Cancelling' };
  let panel: HTMLDivElement;
  let feedback: HTMLParagraphElement;
  let field = $state<HTMLInputElement>();
  let valid = $state(false);
  let typed = $state(false);

  function draft(node: HTMLInputElement) {
    return controller.registerDraft(() => {
      node.value = '';
      valid = typed = false;
    });
  }

  // Keep focus in the details when a control disappears, without stealing it from the list.
  $effect.pre(() => {
    const proof = token;
    const disabled = blocked;
    const next = step;
    const focused = document.activeElement;
    if (!panel?.isConnected || !focused || focused === feedback || !panel.contains(focused)) return;
    const previous = panel.dataset.step;
    const previousSource = panel.dataset.source;
    if (editing && focused === field && previous === next) return;
    if (!disabled && proof === panel.dataset.proof && previous === next) return;
    feedback.focus();
    void tick().then(() => {
      if (!panel?.isConnected || document.activeElement !== feedback || token !== proof || blocked) return;
      const target = next === 'replace' || next === 'delete' || next === 'warn' ? '[data-cancel]'
        : next === 'manage' && (previous === 'delete' || previous === 'replace') ? '[data-edit="' + previous + '"]'
        : next === 'choose' && previousSource === 'transcription' ? '[data-reuse]'
        : next === 'create' ? 'input' : '.primary';
      panel.querySelector<HTMLElement>(target)?.focus();
    });
  });
</script>

<div class="setup" bind:this={panel} data-step={step} data-source={view.source} data-proof={token}>
  <p role="status" tabindex="-1" bind:this={feedback}>
    {#if operation}
      {phases[operation.phase]} {providers[operation.provider]} {operation.source === 'dedicated' ? 'AI Correction' : 'Transcription'} key…
    {:else if view.pending}
      {view.pending === 'use' ? 'Activating AI Correction…' : 'Waiting for the OS key store…'}
    {:else if view.reading || polish.state.reading}
      Checking status…
    {:else if view.message}
      {view.message}
    {:else if step === 'choose'}
      {provider === 'anthropic' ? 'Haiku and Sonnet share one Anthropic AI Correction key.' :
        provider === 'groq' ? 'Qwen and GPT-OSS share one Groq AI Correction key.' : 'Choose a Mistral key for AI Correction.'}
    {:else}
      {name} · {source} key{row?.presence === 'saved' ? ' saved' : ''}
    {/if}
  </p>
  {#if view.error}
    <p role="alert">{view.error}</p>
  {:else if !view.pending && !operation && view.uncertain === provider}
    <p role="alert">The {name} key may have changed. Inspect again before using or changing it.</p>
  {/if}
  {#key editing ? view.revision : token}
    {#if operation}
      {#if operation.phase === 'checking'}
        <button type="button" data-operation={operation.operationId} data-token={token} disabled={!!view.cancelling || polish.locked()}
          onclick={e => controller.cancel(e.currentTarget.dataset.operation, e.currentTarget.dataset.token)}>Cancel</button>
      {:else}
        <p>Wait for the key operation to finish.</p>
      {/if}
    {:else if view.unavailable || polish.state.localError === 'unreachable'}
      <p role="alert">AI Correction status unavailable. Retry to check the current model and keys.</p>
      <button type="button" disabled={view.reading || polish.state.reading} onclick={polish.refresh}>Retry connection</button>
    {:else if !view.pending && dedicated}
      {#if step === 'choose'}
        {#if dedicated.presence === 'invalid'}
          <p role="alert">The {name} AI Correction key is invalid. Inspect it to replace or delete it.</p>
        {:else if dedicated.presence === 'unavailable' && !view.error}
          <p role="alert">Check OS key store access, then inspect the {name} key again.</p>
        {/if}
        <p>Echo checks the OS key store offline. This can’t verify API access.</p>
        <button class="primary" type="button" disabled={blocked} data-token={token}
          onclick={e => controller.inspect('dedicated', e.currentTarget.dataset.token)}>
          {dedicated.presence === 'saved' || dedicated.presence === 'invalid' ? 'Manage' : 'Add'} AI Correction key
        </button>
        {#if provider !== 'anthropic'}
          <div class="actions">
            {#if hint === 'saved'}
              <p>{name} key saved in Transcription · Read only</p>
              <button type="button" data-reuse disabled={blocked} data-token={token}
                onclick={e => controller.inspect('transcription', e.currentTarget.dataset.token)}>Reuse Transcription key</button>
            {:else if hint === 'unknown'}
              <p>Checking {name} Transcription key…</p>
            {:else}
              <p>{hint === 'missing' ? 'No ' + name + ' key saved in Transcription.' : name + ' Transcription key needs attention.'}</p>
            {/if}
            <button class="link" type="button" onclick={() => ctx.setActiveTab('providers')}>Open Transcription →</button>
          </div>
        {/if}
      {:else if step === 'warn'}
        <p role="alert">Inspecting this {name} key revokes consent for {polish.state.status?.hosted && models[polish.state.status.hosted.modelId].name}
          {polish.state.status?.hosted?.active ? ' and stops hosted correction' : ''}. Continue?</p>
        <div class="actions">
          {@render cancel()}
          <button type="button" data-token={token} disabled={blocked}
            onclick={e => view.source && controller.inspect(view.source, e.currentTarget.dataset.token)}>Inspect key</button>
        </div>
      {:else if editing}
        {#if step === 'replace'}
          <p role="alert" id="replace-key">Replace the {name} AI Correction key for all its models? Echo can’t restore the old key.</p>
        {/if}
        <label>New {name} AI Correction key
          <input type="password" autocomplete="off" autocapitalize="off" spellcheck="false" bind:this={field}
            {@attach draft} aria-invalid={typed && !valid} aria-describedby="key-limit"
            oninput={e => { typed = true; valid = validDraft(e.currentTarget.value); }} />
        </label>
        <p id="key-limit" class:error={typed && !valid}>Enter a nonempty key up to 4,096 UTF-8 bytes. Your OS may allow less. Echo saves it in your OS key store.</p>
        <div class="actions">
          {@render cancel()}
          <button class="primary" type="button" data-token={token} disabled={!valid || blocked}
            aria-describedby={step === 'replace' ? 'replace-key' : undefined}
            onclick={e => controller.submit(e.currentTarget.dataset.token, field?.value)}>
            {step === 'create' ? 'Save AI Correction key' : 'Confirm replacement'}
          </button>
        </div>
      {:else if step === 'delete'}
        <p role="alert" id="delete-key">Delete the {name} AI Correction key from your OS key store? This affects every {name} AI Correction model. You can’t undo it.</p>
        <div class="actions">
          {@render cancel()}
          <button class="error" type="button" data-token={token} disabled={blocked} aria-describedby="delete-key"
            onclick={e => controller.submit(e.currentTarget.dataset.token)}>Confirm deletion</button>
        </div>
      {:else}
        {#if row?.presence === 'saved'}
          {#if polish.strength.canActivate() && polish.state.editor.saved && polish.state.editor.preview}
            <CorrectionDisclosure id="disclosure" model={id} source={row.source}
              instructions={polish.state.editor.saved} language={polish.state.editor.preview.language} />
          {/if}
          {#if activeLocal}
            <p>Stop {models[activeLocal].name} before using a hosted model.</p>
          {:else if !polish.strength.canActivate()}
            <p>{polish.strength.dirty() ? 'Save or cancel your Strength changes before allowing access.' : 'Review saved instructions before allowing access.'}</p>
          {:else}
            <button class="primary" type="button" data-token={token} disabled={blocked} aria-describedby="disclosure"
              onclick={e => controller.activate(e.currentTarget.dataset.token)}>
              {step === 'use' ? 'Use ' + models[id].name : 'Allow ' + models[id].name + ' with the ' + name + ' ' + source + ' key'}
            </button>
          {/if}
        {:else}
          <p role="alert">Invalid {name} AI Correction key. Replace or delete it to continue.</p>
        {/if}
        <div class="actions">
          {#if step === 'manage'}
            <button type="button" data-edit="replace" data-token={token} disabled={blocked}
              onclick={e => controller.edit('replace', e.currentTarget.dataset.token)}>Replace</button>
            <button type="button" data-edit="delete" data-token={token} disabled={blocked}
              onclick={e => controller.edit('delete', e.currentTarget.dataset.token)}>Delete</button>
          {:else if step === 'consent' && view.source === 'dedicated'}
            <button type="button" data-token={token} disabled={blocked}
              onclick={e => controller.inspect('dedicated', e.currentTarget.dataset.token)}>Manage AI Correction key</button>
          {/if}
          {@render cancel()}
        </div>
      {/if}
    {/if}
  {/key}
  {#if polish.state.status?.operationId}<p>Wait for local setup to finish before changing keys or activating AI Correction.</p>{/if}
</div>

{#snippet cancel()}
  <button type="button" data-cancel data-token={token} disabled={blocked}
    onclick={e => controller.cancelEdit(e.currentTarget.dataset.token)}>Cancel</button>
{/snippet}

<style>
  .setup { display: grid; grid-template-columns: minmax(0, 1fr); gap: 9px; }
  .actions { display: flex; align-items: center; flex-wrap: wrap; gap: 7px; }
  p, label { margin: 0; color: var(--echo-fg-2); font: var(--t-meta); }
  [role=status] { color: var(--echo-fg); }
  [role=alert], .error { color: var(--tone-error-text); }
  [role=status]:focus-visible { outline: 2px solid var(--tone-record); outline-offset: 2px; }
  input { display: block; width: 100%; margin-top: 4px; padding: 8px 10px; border: 0; border-radius: var(--r-control); background: var(--echo-well); box-shadow: inset 0 0 0 1px var(--echo-hairline); font: var(--t-label); color: var(--echo-fg); }
</style>
