<script lang="ts">
  import { hostedLanguageNotice } from './languages-controller';
  import { onDestroy, onMount, tick } from 'svelte';
  import { liveModel, needsHostedModel, providerOptions, ratesCheckedOn, scribeLive, type ProviderId } from '#lib/core/settings.ts';
  import { getDashboardContext, getKeys } from '../context';
  import DashboardCard from '../layout/DashboardCard.svelte';
  import ModelHeading from './ModelHeading.svelte';
  import ModelOption from './ModelOption.svelte';
  import RegularLiveChoice from './RegularLiveChoice.svelte';
  import KeyEditor from './KeyEditor.svelte';
  import { keyStates } from './key-controller';
  import { keyInvalid, keySaved } from './provider-controller';
  import type { AppleController } from './apple-speech-controller';
  import type { LocalModelController } from './local-model-controller';
  import { fallbackView, needsAttention, saveFallback, watchRecentFallbacks, type RecentFallbacks } from './fallback-controller';
  import {
    hostedModel, modelFacts, modelLabel, modelOptions, names, offersLive, operationFor, selectionLocked, saveDestination, scribeRetention,
    type ProviderOperation
  } from './provider-selection';

  let { models, apple }: { models: LocalModelController[]; apple: AppleController } = $props();
  const ctx = getDashboardContext();
  const keys = getKeys();
  const initial = $state<ProviderOperation>({ busy: false });
  const operation = operationFor(ctx, initial);
  const locked = $derived(selectionLocked(ctx, operation));
  // The first choice needs no key, because a key can be checked only for a chosen model.
  const unchosen = $derived(needsHostedModel(ctx.settings()));
  let editor = $state<ProviderId>();
  let error = $state<{ id: ProviderId; message: string }>();
  const fallback = $derived(fallbackView(ctx.settings().hostedFallback, models, apple));
  let fallbackError = $state<string>();
  const recent = $state<RecentFallbacks>({ models: [] });
  $effect(watchRecentFallbacks(ctx, recent));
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
    fallbackError = undefined;
    const message = await saveDestination(ctx, operation, { providerId: id, transcriptionSource: 'hosted' });
    if (!mounted) return;
    if (message) error = { id, message };
    await tick();
    if (mounted && document.activeElement === document.body) {
      const next = trigger.isConnected ? trigger : document.querySelector<HTMLButtonElement>(`#provider-${id} .manage:not(:disabled)`);
      (next ?? document.querySelector<HTMLElement>('.providers-page .section-heading h2'))?.focus();
    }
  }

  async function chooseFallback(field: HTMLSelectElement) {
    const choice = fallback.options.find(({ id }) => id === field.value);
    // The select shows only what is saved, also while a save runs.
    field.value = fallback.selected;
    const focused = document.activeElement === field;
    fallbackError = undefined;
    const message = await saveFallback(ctx, operation, choice);
    if (!mounted) return;
    fallbackError = message;
    if (message) {
      // The message sends the user to Local models, which must not show an old status.
      for (const model of models) void model.refresh();
      void apple.read();
    }
    // The lock disables the select, which can drop its focus.
    await tick();
    if (focused && document.activeElement === document.body) field.focus();
  }
</script>

{#snippet localFallback()}
  <div class="fallback">
    <div class="fallback-choice">
      <label for="hosted-fallback">Local fallback</label>
      {#if fallback.recommended}<span class="recommended" id="hosted-fallback-recommended">Recommended</span>{/if}
      <select id="hosted-fallback" class="language-picker" value={fallback.selected} disabled={locked}
        aria-describedby="{fallback.recommended ? 'hosted-fallback-recommended' : 'hosted-fallback-status'} hosted-fallback-help{fallbackError ? ' hosted-fallback-error' : ''}"
        onchange={(event) => void chooseFallback(event.currentTarget)}>
        {#each fallback.options as { id, label, disabled } (id)}<option value={id} {disabled}>{label}</option>{/each}
      </select>
    </div>
    {#if fallback.status}
      <p><span id="hosted-fallback-status">{fallback.status}</span>
        {#if fallback.link}<button type="button" onclick={() => ctx.openModels?.('local')}>Local models</button>{/if}</p>
    {/if}
    <p id="hosted-fallback-help">Applies to all Hosted models.</p>
    {#if fallbackError}<p id="hosted-fallback-error" role="alert">{fallbackError}</p>{/if}
  </div>
{/snippet}

<p class="catalog-note" id="hosted-notice">Hosted recordings go to the provider you choose. Each provider requires an API key and may charge for use. Rates are US dollars, checked {ratesCheckedOn}. {hostedLanguageNotice}</p>
{#each providerOptions as option, index (option.id)}
  {@const id = option.id}
  {@const live = liveModel(id)}
  {@const model = hostedModel(ctx, id) ?? option}
  {@const saved = keySaved(ctx, id)}
  {@const active = ctx.settings().transcriptionSource === 'hosted' && ctx.settings().providerId === id}
  {@const setting = modelOptions[id]}
  {@const action = saved ? 'Manage key' : 'Add key'}
  {@const attention = active && needsAttention(recent, id)}
  {@const keyWarning = saved && keyInvalid(ctx, id)
    ? ctx.settings().hostedFallback ? 'Check or replace this key to use Hosted.' : 'Key needs attention. Check or replace it before recording.'
    : active && !saved
      ? ctx.settings().hostedFallback ? 'Add a key to use Hosted.' : 'A key is required. Select Add key to paste one or find a saved key.'
      : undefined}
  <article id="provider-{id}" class="model-card" class:active aria-label={modelLabel(model)} aria-describedby={attention ? 'hosted-attention' : undefined}>
    <DashboardCard padding="14px 15px">
      <div class="model-row">
        <ModelHeading index={index + 1} name={names[model.model]} detail={option.label} />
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
            <button type="button" class="use-model" aria-describedby="hosted-notice{model === live ? ` live-notice-${id}` : ''}" aria-label="Use model {names[model.model]}" aria-disabled={locked}
              onclick={(event) => activate(id, event.currentTarget)}>Use model</button>
          {/if}
        </div>
      </div>
      {#if attention}<p class="warning" id="hosted-attention">Hosted needs attention</p>{/if}
      <ul class="model-facts" aria-label="{names[model.model]} details">
        {#each modelFacts(model) as fact (fact)}<li id={fact === model.rate ? `rate-${id}` : undefined}>{fact}</li>{/each}
      </ul>
      {#if editor !== id}<p class="key-state">Key: {keyStates[keys.keyState({ kind: 'speech', id })]}</p>{/if}
      {#if live && offersLive(ctx)}
        <RegularLiveChoice {live} {operation} rate="rate-{id}" warning={keyWarning && `key-warning-${id}`} />
      {/if}
      {#if setting}<ModelOption option={setting} {operation} />{/if}
      {#if id === scribeLive.id}<p class="retention">{scribeRetention}</p>{/if}
      {#if keyWarning}<p class="warning" id="key-warning-{id}">{keyWarning}</p>{/if}
      {#if active}{@render localFallback()}{/if}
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
  .fallback { display: grid; gap: 4px; font: var(--t-meta); color: var(--echo-fg-2); }
  .fallback p { margin: 0; }
  .fallback-choice { display: flex; align-items: center; flex-wrap: wrap; gap: 6px 10px; }
  .fallback-choice select { flex: 1 1 220px; }
  .fallback button { min-height: 24px; padding: 0; background: transparent; box-shadow: none; color: var(--tone-record); font: inherit; }
  label { font: var(--t-label); color: var(--echo-fg); }
  .recommended { color: var(--tone-record); }
  .key-state, .retention { font: var(--t-meta); color: var(--echo-fg-2); margin: 0; }
  .warning, [role=alert] { font: var(--t-meta); color: var(--tone-handsfree); margin: 0; }
  [role=alert] { color: var(--tone-error-text); }
</style>
