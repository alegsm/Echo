<script lang="ts">
  import { hostedLanguageNotice } from './languages-controller';
  import { onDestroy, onMount, tick } from 'svelte';
  import { needsHostedModel, providerOptions, ratesCheckedOn, type ProviderId } from '#lib/core/settings.ts';
  import { getDashboardContext, getKeys } from '../context';
  import DashboardCard from '../layout/DashboardCard.svelte';
  import ModelHeading from './ModelHeading.svelte';
  import ModelOption from './ModelOption.svelte';
  import KeyEditor from './KeyEditor.svelte';
  import { keyStates } from './key-controller';
  import { keyInvalid, keySaved } from './provider-controller';
  import { modelFacts, modelOptions, names, operationFor, selectionLocked, saveDestination, type ProviderOperation } from './provider-selection';

  const ctx = getDashboardContext();
  const keys = getKeys();
  const initial = $state<ProviderOperation>({ busy: false });
  const operation = operationFor(ctx, initial);
  const locked = $derived(selectionLocked(ctx, operation));
  // The first choice needs no key, because a key can be checked only for a chosen model.
  const unchosen = $derived(needsHostedModel(ctx.settings()));
  let editor = $state<ProviderId>();
  let error = $state<{ id: ProviderId; message: string }>();
  let mounted = true;
  onMount(() => void keys.refresh());
  onDestroy(() => { mounted = false; });

  async function edit(id: ProviderId, trigger: HTMLButtonElement) {
    if (locked) return;
    editor = editor === id ? undefined : id;
    await tick();
    if (mounted && editor === id && (document.activeElement === trigger || document.activeElement === document.body)) {
      document.getElementById('provider-key')?.focus();
    }
  }

  async function activate(id: ProviderId, trigger: HTMLButtonElement) {
    if (!mounted || locked || (!unchosen && !keySaved(ctx, id))) return;
    error = undefined;
    const message = await saveDestination(ctx, operation, { providerId: id, transcriptionSource: 'hosted' });
    if (!mounted) return;
    if (message) error = { id, message };
    await tick();
    if (mounted && document.activeElement === document.body) {
      const next = trigger.isConnected ? trigger : document.querySelector<HTMLButtonElement>(`#provider-${id} .manage:not(:disabled)`);
      (next ?? document.querySelector<HTMLElement>('.providers-page .section-heading h2'))?.focus();
    }
  }
</script>

<p class="catalog-note" id="hosted-notice">Hosted recordings go to the provider you choose. Each provider requires an API key and may charge for use. Rates are US dollars, checked {ratesCheckedOn}. {hostedLanguageNotice}</p>
{#each providerOptions as option, index (option.id)}
  {@const id = option.id}
  {@const saved = keySaved(ctx, id)}
  {@const active = ctx.settings().transcriptionSource === 'hosted' && ctx.settings().providerId === id}
  {@const setting = modelOptions[id]}
  {@const action = saved ? 'Manage key' : 'Add key'}
  <article id="provider-{id}" class="model-card" class:active>
    <DashboardCard padding="14px 15px">
      <div class="model-row">
        <ModelHeading index={index + 1} name={names[option.model]} detail={option.label} />
        <div class="actions">
          {#if active}<span class="active-tag"><span aria-hidden="true">✓</span> Active</span>{/if}
          <button type="button" class="manage" aria-label="{action} for {option.label}" aria-expanded={editor === id}
            disabled={locked} onclick={(event) => edit(id, event.currentTarget)}>
            <svg width="15" height="15" viewBox="0 0 24 24" aria-hidden="true" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" fill="none">
              <circle cx="8" cy="16" r="5" /><path d="M11.5 12.5 21 3m-5 5 3 3m0-6 2 2" />
            </svg>{action}
          </button>
          {#if (saved || unchosen) && !active}
            <!-- Keep the trigger focusable when the dialog closes. activate guards the lock. -->
            <button type="button" class="use-model" aria-describedby="hosted-notice" aria-label="Use model {names[option.model]}" aria-disabled={locked}
              onclick={(event) => activate(id, event.currentTarget)}>Use model</button>
          {/if}
        </div>
      </div>
      <ul class="model-facts" aria-label="{names[option.model]} details">
        {#each modelFacts(option) as fact (fact)}<li>{fact}</li>{/each}
      </ul>
      {#if editor !== id}<p class="key-state">Key: {keyStates[keys.keyState({ kind: 'speech', id })]}</p>{/if}
      {#if setting}<ModelOption option={setting} {operation} />{/if}
      {#if saved && keyInvalid(ctx, id)}
        <p class="warning">Key needs attention. Check or replace it before recording.</p>
      {:else if active && !saved}
        <p class="warning">A key is required. Select Add key to paste one or find a saved key.</p>
      {/if}
      {#if error?.id === id && !active}<p role="alert">{error.message}</p>{/if}
      {#if editor === id}<KeyEditor use={{ kind: 'speech', id }} />{/if}
    </DashboardCard>
  </article>
{/each}

<style>
  .actions { display: flex; align-items: center; flex-wrap: wrap; gap: 8px; }
  button { display: inline-flex; gap: 6px; align-items: center; border: 0; border-radius: var(--r-bar); background: var(--echo-fill-1); box-shadow: inset 0 0 0 1px var(--echo-fill-3); padding: 7px 13px; min-height: 34px; color: var(--echo-fg); font: 500 13px/1.3 var(--font); cursor: pointer; }
  .manage:enabled:hover, button[aria-expanded=true] { background: var(--echo-fill-3); }
  button:disabled, button[aria-disabled=true] { opacity: .55; cursor: default; }
  .key-state { font: var(--t-meta); color: var(--echo-fg-2); margin: 0; }
  .warning, [role=alert] { font: var(--t-meta); color: var(--tone-handsfree); margin: 0; }
  [role=alert] { color: var(--tone-error-text); }
</style>
