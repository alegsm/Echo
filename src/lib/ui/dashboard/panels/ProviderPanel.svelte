<script lang="ts">
  import { hostedLanguageNotice } from './languages-controller';
  import { dashboardGlow } from '../dashboard-motion';
  import { onDestroy, onMount } from 'svelte';
  import { providerOptions, ratesCheckedOn, selectedProvider } from '#lib/core/settings.ts';
  import { getDashboardContext, getKeys } from '../context';
  import DashboardCard from '../layout/DashboardCard.svelte';
  import KeyEditor from './KeyEditor.svelte';
  import { createProviderController } from './provider-controller';
  import { hostedModel, modelFacts, modelLabel, names, switchNotice, type ProviderOperation } from './provider-selection';

  type Provider = typeof providerOptions[number];
  const ctx = getDashboardContext();
  const keys = getKeys();
  const provider = $derived(selectedProvider(ctx.settings()));
  const initial = $state<ProviderOperation>({ busy: false });
  const { providerLocked, configured, warning, selectProvider, dispose } = createProviderController(ctx, initial);
  onMount(() => void keys.refresh());
  onDestroy(dispose);
</script>

{#snippet modelTile(option: Provider)}
  {@const selected = provider?.id === option.id}
  {@const model = hostedModel(ctx, option.id) ?? option}
  {@const notice = switchNotice(ctx, option.id)}
  <!-- A pending save uses aria-disabled so the chosen tile keeps keyboard focus. selectProvider guards the lock. -->
  <button {@attach dashboardGlow} id="provider-{option.id}" type="button" class="provider" aria-label={modelLabel(model)} aria-describedby="provider-facts-{option.id}{warning(option.id) ? ` provider-warning-${option.id}` : ''}" class:echo-lit={selected} aria-pressed={selected} aria-disabled={providerLocked() && !selected} onclick={() => void selectProvider(option.id)}>
    <span><b>{option.label}</b><small>{names[model.model]}</small><span id="provider-facts-{option.id}">{#each modelFacts(model) as fact (fact)}<small>{fact}</small>{/each}{#if notice}<small>{notice}</small>{/if}{#if configured(option.id)}<small>Configured</small>{/if}</span></span>
    {#if warning(option.id)}<span id="provider-warning-{option.id}" class="warning" role="img" aria-label="Credential needs attention">⚠</span>
    {:else if selected}<svg class="selected-mark" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" aria-hidden="true"><path d="m5 12 4 4L19 6" /></svg>{/if}
  </button>
{/snippet}

<section aria-labelledby="settings-provider">
  <DashboardCard padding="var(--card-pad)">
    <div class="card-head"><h2 id="settings-provider">Provider</h2><span>US dollar rates, checked {ratesCheckedOn}</span></div>
    <p class="disclosure">{hostedLanguageNotice}</p>
    <div class="providers" role="group" aria-label="Provider">
      {#each providerOptions as option (option.id)}
        {@render modelTile(option)}
      {/each}
    </div>
    {#key provider?.id}{#if provider}<KeyEditor use={{ kind: 'speech', id: provider.id }} />{/if}{/key}
  </DashboardCard>
</section>

<style>
  section { grid-column: 1 / -1; min-width: 0; }
  .disclosure { margin: 4px 0 10px; font: var(--t-meta); color: var(--echo-fg-2); }
  .card-head { display: flex; align-items: center; justify-content: space-between; gap: 12px; margin-bottom: 12px; }
  h2 { margin: 0; font: var(--t-caps); letter-spacing: 0.08em; text-transform: uppercase; color: var(--echo-fg-3); }
  .card-head > span { font: var(--t-meta); color: var(--echo-fg-3); }
  button { border: 0; color: var(--echo-fg); cursor: pointer; font: 500 13px/1 var(--font); }
  button[aria-disabled='true'] { opacity: 0.45; cursor: default; }
  .providers { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 8px; padding: 12px 0; }
  .provider { display: flex; align-items: center; justify-content: space-between; gap: 8px; padding: 11px 14px; border-radius: 14px; background: var(--echo-well); box-shadow: inset 0 0 0 1px var(--echo-hairline); text-align: left; min-width: 0; }
  .provider[aria-pressed='true'] { background: var(--echo-fill-2); box-shadow: none; }
  .provider b { display: block; font: 500 13.5px/1.2 var(--font); }
  .provider small { display: block; margin-top: 3px; font: 400 11px/1.35 var(--font); color: var(--echo-fg-2); overflow-wrap: anywhere; }
  .selected-mark { color: var(--tone-record); flex: none; }
  .warning { color: var(--tone-handsfree); flex: none; }
  button:hover { background: var(--echo-fill-2); }
  @media (max-width: 479px) { .providers { grid-template-columns: minmax(0, 1fr); } }
</style>
