<script lang="ts">
  import { tick } from 'svelte';
  import { providerOptions, type TranscriptionSource } from '#lib/core/settings.ts';
  import { getDashboardContext } from '../context';
  import PageHeader from '../layout/PageHeader.svelte';
  import DashboardCard from '../layout/DashboardCard.svelte';
  import { keySaved } from './provider-controller';
  import { localSummary } from './local-model-controller';
  import { recording } from './provider-selection';
  import ProviderEntry from './ProviderEntry.svelte';
  import LocalModelSession from './LocalModelSession.svelte';
  import LocalSettings from './LocalSettings.svelte';
  import HostedModels from './HostedModels.svelte';
  import './providers.css';

  const ctx = getDashboardContext();
  const saved = $derived(providerOptions.filter(({ id }) => keySaved(ctx, id)).length);
  const local = $derived(ctx.settings().transcriptionSource === 'local');
  const needsKey = $derived(!local && !keySaved(ctx, ctx.settings().providerId));
  const destination = $derived(local ? 'Local · Parakeet' : providerOptions.find(({ id }) => id === ctx.settings().providerId)?.label);
  let current = $state<TranscriptionSource>();
  let page: HTMLDivElement;
  let catalog = $state<HTMLDivElement>();

  async function open(section?: TranscriptionSource) {
    current = section;
    await tick();
    if (!page?.isConnected || current !== section) return;
    if (catalog) catalog.scrollTop = 0;
    page.querySelector<HTMLElement>(section ? 'h2' : 'h1')?.focus({ preventScroll: true });
  }
</script>

<div class="providers-page" bind:this={page}>
  <PageHeader title="Providers">
    {#snippet actions()}
      <span class="destination" role="status">Next recording · <strong>{destination}</strong>{#if needsKey} · Key required{/if}</span>
    {/snippet}
  </PageHeader>
  <LocalModelSession>
    {#snippet children(view, controller)}
      <div class="sections" class:compact={!!current}>
        <ProviderEntry section="local" {current} {open} count={1} status={localSummary(view)} />
        <ProviderEntry section="hosted" {current} {open} count={providerOptions.length} status="{saved} {saved === 1 ? 'key' : 'keys'} saved" />
      </div>
      {#if current}
        <div class="section-heading">
          <h2 tabindex="-1">{current === 'local' ? 'Local models' : 'Hosted models'}</h2>
          <button type="button" class="overview" onclick={() => open()}><span aria-hidden="true">‹</span> Overview</button>
        </div>
        <div class="model-catalog" bind:this={catalog}>
          {#if recording(ctx)}<p role="status" class="catalog-note">Finish dictation to change models or manage keys.</p>{/if}
          {#if current === 'local'}
            <p class="catalog-note">
              {#if local}New recordings stay on this device.
              {:else if controller.canSelectLocal()}Parakeet is verified. Choose Use Parakeet to switch from {destination}.
              {:else}Download and verify Parakeet, then choose it for offline dictation.{/if}
            </p>
            <article class="model-card" class:active={local}>
              <DashboardCard padding="14px 15px">
                <LocalSettings {view} {controller} noHostedKeys={saved === 0} />
              </DashboardCard>
            </article>
          {:else}
            <HostedModels />
          {/if}
        </div>
      {:else}
        <p class="hint">
          <svg width="16" height="16" viewBox="0 0 24 24" aria-hidden="true" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" fill="none">
            <circle cx="12" cy="12" r="9" /><path d="M12 11v5m0-9v.1" />
          </svg>
          Browse either section without changing where the next recording goes.
        </p>
      {/if}
    {/snippet}
  </LocalModelSession>
</div>

<style>
  .providers-page { display: flex; flex-direction: column; flex: 1; min-height: 0; }
  .destination, .hint { display: flex; align-items: center; flex-wrap: wrap; gap: 6px; font: var(--t-meta); color: var(--echo-fg-2); text-shadow: var(--echo-field-halo); }
  .destination { padding: 0 0 3px; }
  .destination::before { content: ''; background: var(--tone-record); width: 6px; height: 6px; border-radius: 50%; margin-right: 2px; }
  strong { color: var(--echo-fg); font-weight: 550; }
  .sections { display: grid; flex: none; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: var(--card-gap); margin: 10px 4px 0; }
  .compact { gap: 10px; }
  .hint { flex-wrap: nowrap; gap: 9px; margin: 15px 7px; }
  .hint svg { flex: none; color: var(--tone-record); }
  .section-heading { display: flex; flex: none; align-items: center; justify-content: space-between; gap: 8px; margin: 12px 4px 6px; text-shadow: var(--echo-field-halo); }
  h2 { margin: 0; font: 600 19px/1.3 var(--font); letter-spacing: -.025em; }
  .overview { min-height: 32px; padding: 0 4px; display: flex; align-items: center; gap: 6px; background: transparent; border: 0; cursor: pointer; font: 500 12.5px/1.4 var(--font); color: var(--tone-record); }
  .overview span { font-size: 19px; }
  .model-catalog { min-height: 130px; overflow-y: auto; overscroll-behavior: contain; scrollbar-width: thin; padding: 4px 5px 12px; scroll-padding: 6px; display: grid; grid-template-columns: minmax(0, 1fr); gap: 9px; align-content: start; }
  @media (max-width: 530px) { .sections:not(.compact) { grid-template-columns: 1fr; } }
</style>
