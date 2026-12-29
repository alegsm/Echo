<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { companyName, providerOptions } from '#lib/core/settings.ts';
  import { getDashboardContext, getKeys } from '../context';
  import {
    accessStates, draftFit, groqChoices, groqItems, keyCompany, keyStates, trapDialogFocus,
    type KeyControl, type KeyQuestion, type KeyUse
  } from './key-controller';
  import { credentialStoreDescription, credentialStoreName, desktopPlatform } from './permissions-controller';
  import { models } from './polish-catalog';
  import { names } from './provider-selection';
  import ProviderCheckLight from './ProviderCheckLight.svelte';

  /** A mounted editor belongs to one model. Its owner mounts another one for another model. */
  let { use, oncancel }: {
    use: KeyUse;
    /** Runs before a key operation is cancelled. */
    oncancel?: () => void;
  } = $props();
  const ctx = getDashboardContext();
  const keys = getKeys();
  const provider = $derived(keyCompany(use));
  const name = $derived(companyName(provider));
  const model = $derived(use.kind === 'correction' ? models[use.id].name
    : names[providerOptions.find(({ id }) => id === use.id)!.model]);
  const platform = $derived(desktopPlatform(ctx.permissions()));
  const store = $derived(credentialStoreName(platform));
  const keyState = $derived(keys.keyState(use));
  const stored = $derived(keys.removable(use));
  const chosen = $derived(keys.chosen(use));
  const item = $derived(provider === 'groq' ? keys.state.snapshot?.groqItem ?? 'speech' : null);
  const locked = $derived(keys.locked());
  const pending = $derived(keys.state.pending?.provider === provider ? keys.state.pending.kind : null);
  const operation = $derived(keys.state.snapshot?.operation);
  const progress = $derived((operation?.provider ?? keys.state.pending?.provider) === provider ? keys.progress() : '');
  const result = $derived(keys.result());
  let fit = $state<ReturnType<typeof draftFit>>('empty');
  let root: HTMLDivElement;
  let field = $state<HTMLInputElement>();
  let checkButton = $state<HTMLButtonElement>();
  let findButton = $state<HTMLButtonElement>();
  let compareButton = $state<HTMLButtonElement>();

  onMount(() => keys.register({
    use,
    draft: () => field?.value ?? '',
    clear() {
      if (field) field.value = '';
      fit = 'empty';
    },
    focus: control => void tick().then(() => focus(control))
  }));

  /** Moves focus only when it was lost with a control of this editor, or is still inside it. */
  function focus(control: KeyControl) {
    const active = document.activeElement;
    if (!root?.isConnected || (active && active !== document.body && !root.contains(active))) return;
    const target = { key: field, check: checkButton, find: findButton, compare: compareButton }[control];
    (target ?? field ?? compareButton)?.focus();
  }

  function show(dialog: HTMLDialogElement) {
    dialog.showModal();
    dialog.querySelector('button')?.focus();
  }
</script>

{#snippet which()}{#if item}{' '}This is the Groq key from {groqItems[item]}.{/if}{/snippet}

{#snippet answer(label: string, choice?: 'speech' | 'legacy')}
  <button type="button" onclick={() => void keys.confirm(choice)}>{label}</button>
{/snippet}

{#snippet question(asked: KeyQuestion)}
  {@const warned = asked.kind === 'choose' && asked.outcome !== 'none'}
  <dialog {@attach show} aria-labelledby="key-dialog-title" aria-describedby={`key-dialog-text${warned ? ' key-dialog-permission' : ''}`} onkeydown={trapDialogFocus}
    oncancel={event => { event.preventDefault(); void keys.dismiss(); }} onclose={() => void keys.dismiss()}>
    <h3 id="key-dialog-title">{#if asked.kind === 'compare' || asked.kind === 'choose'}Compare Groq keys{:else}{{ save: 'Save', replace: 'Replace', remove: 'Remove' }[asked.kind]} {name} key{/if}</h3>
    <p id="key-dialog-text">
      {#if asked.kind === 'save'}
        Echo will save your key in {credentialStoreDescription(platform)} on this device.
        {#if platform === 'macos'}macOS may ask you to allow Echo access.{/if}
      {:else if asked.kind === 'replace'}
        Replace the saved {name} key in {store}? Echo can’t restore the old key. This ends any AI Correction permission that uses it.{@render which()}
      {:else if asked.kind === 'remove'}
        Remove the saved {name} key from {store}? You can’t undo this. This ends any AI Correction permission that uses it.{@render which()}
      {:else if asked.kind === 'compare'}
        Compare the Groq keys saved for Transcription and AI Correction? Echo reads both keys on this device. It won’t copy or delete either key.
      {:else if asked.kind === 'choose'}
        {#if asked.outcome === 'different'}
          The keys differ. Choose one for both Transcription and AI Correction.
        {:else if asked.outcome === 'equal'}
          The keys match. Use the Transcription key for both features?
        {:else if asked.outcome === 'none'}
          No Groq key was found. Add a key to continue.
        {:else}
          Only the {groqItems[asked.outcome]} key was found. Use it for both features?
        {/if}
      {/if}
    </p>
    {#if warned}<p id="key-dialog-permission">This ends any AI Correction permission that uses a Groq key.</p>{/if}
    <div class="dialog-actions">
      <button type="button" onclick={() => void keys.dismiss()}>Cancel</button>
      {#if asked.kind === 'choose'}
        {#each groqChoices[asked.outcome] as choice (choice)}{@render answer(`Use ${groqItems[choice]} key`, choice)}{:else}{@render answer('Add key')}{/each}
      {:else}
        {@render answer({ save: `Save to ${store}`, replace: 'Replace saved key', remove: 'Remove saved key', compare: 'Compare Groq keys' }[asked.kind])}
      {/if}
    </div>
  </dialog>
{/snippet}

<div class="key-editor" bind:this={root}>
  <h4>{name} API key</h4>
  <p class="key-state">Key: {keyStates[keyState]}</p>
  {#if chosen}
    {#if use.kind === 'correction' && keys.shared(use)}
      <p class="key-access">{model} access: {accessStates[keys.access(use)]}</p>
    {/if}
    <p class="disclosure">
      {#if use.kind === 'speech'}Check key sends 800 milliseconds of silent audio to {name} for {model}. Provider charges may apply.
      {:else}Check key sends one fixed test sentence to {name} for {model}. Provider charges may apply. This won’t turn on AI Correction.{/if}
    </p>
    <div class="credential-row">
      <div class="field-wrap">
        <label class="sr-only" for="provider-key">{name} API key</label>
        <input id="provider-key" type="password" autocomplete="off" autocapitalize="off" spellcheck="false" bind:this={field} disabled={locked}
          placeholder="Paste your {name} key" aria-invalid={fit === 'long'} aria-describedby={fit === 'long' ? 'key-limit' : undefined}
          oninput={event => { fit = draftFit(event.currentTarget.value); }} />
      </div>
      {#if keyState === 'invalid'}<span class="warning" role="img" aria-label="Credential needs attention">⚠</span>{/if}
      <button type="button" class="key-action save-key" disabled={locked || fit !== 'valid'} onclick={keys.requestSave}>{stored ? 'Replace key' : 'Save key'}</button>
      <button bind:this={checkButton} type="button" class="key-action check-key" class:running={pending === 'check'} aria-busy={pending === 'check'} disabled={locked} onclick={() => void keys.check()}>{#if pending === 'check'}<ProviderCheckLight />{/if}<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" aria-hidden="true"><circle cx="8" cy="16" r="4" /><path d="m11 13 9-9m-3 3 3 3" /></svg>Check key</button>
    </div>
    {#if fit === 'long'}<p id="key-limit" class="error">This key is too long. Paste a key of up to 4,096 bytes.</p>{/if}
  {:else}
    <p class="disclosure">Compare your Groq keys before AI Correction can use one.</p>
  {/if}
  <div class="key-actions">
    {#if chosen && stored}
      <button type="button" class="key-action remove-key" disabled={locked} onclick={keys.requestRemove}><svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" focusable="false"><path d="M4 7h16M9 7V5a1 1 0 0 1 1-1h4a1 1 0 0 1 1 1v2M6.5 7l.8 12.1a2 2 0 0 0 2 1.9h5.4a2 2 0 0 0 2-1.9L17.5 7M10 11v6M14 11v6" /></svg>Remove key</button>
    {:else if chosen}
      <div class="find-saved">
        <button bind:this={findButton} type="button" class="key-action find-key" class:running={pending === 'find'} aria-busy={pending === 'find'} disabled={locked} onclick={() => void keys.find()}>{#if pending === 'find'}<ProviderCheckLight />{/if}<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" aria-hidden="true" focusable="false"><circle cx="10.5" cy="10.5" r="6" /><path d="m15 15 5 5" /></svg>Find saved key</button>
        {#if platform === 'macos'}<span>macOS may ask you to allow Echo access.</span>{/if}
      </div>
    {/if}
    {#if provider === 'groq'}
      <button bind:this={compareButton} type="button" class="key-action" disabled={locked} onclick={keys.requestCompare}>Compare Groq keys</button>
    {/if}
    {#if operation?.provider === provider && operation.phase === 'checking'}
      <button type="button" class="key-action" data-operation={operation.operationId} disabled={!!keys.state.cancelling}
        onclick={event => {
          oncancel?.();
          void keys.cancel(event.currentTarget.dataset.operation);
        }}>Cancel</button>
    {/if}
  </div>
  <p class="check-result" role="status">{#if progress || result?.message}{#if progress || result?.tone}<span class="result-dot" class:loading={!!progress} class:success={!progress && result?.tone === 'success'} class:error={!progress && result?.tone === 'error'} aria-hidden="true"></span>{/if}{progress || result?.message}{/if}</p>
  {#key keys.state.dialog}{#if keys.state.dialog}{@render question(keys.state.dialog)}{/if}{/key}
</div>

<style>
  .key-editor { padding-top: 12px; border-top: 1px solid var(--echo-divider); min-width: 0; }
  h4 { margin: 0; font: var(--t-label); }
  .key-state, .key-access { margin: 4px 0 0; font: var(--t-meta); color: var(--echo-fg-2); }
  .disclosure { margin: 4px 0 10px; font: var(--t-meta); color: var(--echo-fg-2); }
  .error { margin: 8px 0 0; font: var(--t-meta); color: var(--tone-error-text); }
  button { border: 0; color: var(--echo-fg); cursor: pointer; font: 500 13px/1 var(--font); }
  button:disabled, input:disabled { opacity: 0.45; cursor: default; }
  .credential-row { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }
  .field-wrap { min-width: 0; flex: 1 1 12em; }
  input { box-sizing: border-box; width: 100%; min-width: 0; height: 38px; padding: 0 14px; border: 0; border-radius: var(--r-control); background: var(--echo-well); box-shadow: inset 0 0 0 1px var(--echo-hairline); color: var(--echo-fg); font: var(--t-body); }
  input::placeholder { color: var(--echo-fg-3); }
  .warning { color: var(--tone-handsfree); flex: none; }
  .key-action, dialog button { min-height: 34px; padding: 0 16px; border-radius: var(--r-bar); background: var(--echo-fill-1); box-shadow: inset 0 0 0 1px var(--echo-hairline); }
  .key-action { position: relative; display: inline-flex; align-items: center; justify-content: center; gap: 7px; white-space: nowrap; }
  .key-action.running { opacity: 1; color: var(--echo-fg-2); box-shadow: none; cursor: progress; }
  button:hover:not(:disabled) { background: var(--echo-fill-2); }
  .key-actions { display: flex; flex-wrap: wrap; align-items: center; gap: 8px 12px; margin-top: 8px; }
  /* A quiet destructive cue: the icon carries the error tint, and the label joins it on hover. */
  .remove-key svg { color: var(--tone-error-text); }
  .remove-key:hover:not(:disabled) { color: var(--tone-error-text); }
  .find-saved { display: flex; flex-wrap: wrap; align-items: center; gap: 8px 12px; min-width: 0; }
  .find-saved span { flex: 1 1 12em; min-width: 0; font: var(--t-meta); color: var(--echo-fg-3); }
  .dialog-actions { display: flex; flex-wrap: wrap; gap: 8px; }
  .result-dot { width: 6px; height: 6px; flex: none; border-radius: 50%; }
  .result-dot.loading { background: var(--tone-loading); box-shadow: 0 0 6px color-mix(in srgb, var(--tone-loading) 60%, transparent); }
  .result-dot.success { background: var(--tone-success); }
  .result-dot.error { background: var(--tone-error); }
  .check-result { display: flex; align-items: center; gap: 7px; margin: 10px 0 0; font: var(--t-meta); color: var(--echo-fg-2); }
  .check-result:empty { margin: 0; }
  .sr-only { position: absolute; width: 1px; height: 1px; padding: 0; overflow: hidden; clip-path: inset(50%); white-space: nowrap; }
  dialog { box-sizing: border-box; max-width: min(380px, calc(100vw - 32px)); padding: var(--card-pad); border: 1px solid var(--echo-hairline); border-radius: var(--r-card); background: var(--echo-canvas); color: var(--echo-fg); }
  dialog::backdrop { background: rgba(0, 0, 0, 0.6); }
  dialog h3 { margin: 0 0 12px; font: var(--t-body); font-weight: 600; }
  dialog p { margin: 0 0 16px; font: var(--t-body); }
</style>
