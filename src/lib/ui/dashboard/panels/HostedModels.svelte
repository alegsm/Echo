<script lang="ts">
  import { onDestroy, tick } from 'svelte';
  import { providerOptions, type ProviderId } from '#lib/core/settings.ts';
  import { getDashboardContext } from '../context';
  import DashboardCard from '../layout/DashboardCard.svelte';
  import ModelHeading from './ModelHeading.svelte';
  import ProviderPanel from './ProviderPanel.svelte';
  import { keySaved } from './provider-controller';
  import { operationFor, recording, saveDestination, type ProviderOperation } from './provider-selection';

  const names = {
    'whisper-large-v3-turbo': 'Whisper Large v3 Turbo',
    'gpt-transcribe': 'GPT Transcribe',
    'grok-voice-transcribe-2.0': 'Grok Voice 2.0',
    'scribe_v2': 'Scribe v2',
    'nova-3': 'Nova 3',
    'voxtral-mini-transcribe-3-0': 'Voxtral Mini 3'
  } satisfies Record<typeof providerOptions[number]['model'], string>;

  const ctx = getDashboardContext();
  const initial = $state<ProviderOperation>({ busy: false, checking: null });
  const operation = operationFor(ctx, initial);
  const locked = $derived(operation.busy || recording(ctx));
  let editor = $state<ProviderId>();
  let error = $state<{ id: ProviderId; message: string }>();
  let mounted = true;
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
    if (!mounted || locked || !keySaved(ctx, id)) return;
    error = undefined;
    const message = await saveDestination(ctx, operation, { providerId: id, transcriptionSource: 'hosted' });
    if (!mounted) return;
    if (message) error = { id, message };
    await tick();
    if (mounted && document.activeElement === document.body) {
      const next = trigger.isConnected ? trigger : document.querySelector<HTMLButtonElement>(`#provider-${id} .manage`);
      next?.focus();
    }
  }
</script>

<p class="catalog-note">Hosted recordings go to the provider you choose. Each provider requires an API key and may charge for use.</p>
{#each providerOptions as option, index (option.id)}
  {@const id = option.id}
  {@const saved = keySaved(ctx, id)}
  {@const active = ctx.settings().transcriptionSource === 'hosted' && ctx.settings().providerId === id}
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
          {#if saved && !active}
            <button type="button" class="use-model" aria-label="Use model {names[option.model]}" disabled={locked}
              onclick={(event) => activate(id, event.currentTarget)}>Use model</button>
          {/if}
        </div>
      </div>
      {#if saved && ctx.settings().providerKeyStatuses?.[id] === 'invalid'}
        <p class="warning">Key needs attention. Check or replace it before recording.</p>
      {:else if active && !saved}
        <p class="warning">A key is required. Select Add key to paste one or find a saved key.</p>
      {/if}
      {#if error?.id === id && !active}<p role="alert">{error.message}</p>{/if}
      {#if editor === id}<ProviderPanel target={id} />{/if}
    </DashboardCard>
  </article>
{/each}

<style>
  .actions { display: flex; align-items: center; flex-wrap: wrap; gap: 8px; }
  button { display: inline-flex; gap: 6px; align-items: center; border: 0; border-radius: var(--r-bar); background: var(--echo-fill-1); box-shadow: inset 0 0 0 1px var(--echo-fill-3); padding: 7px 13px; min-height: 34px; color: var(--echo-fg); font: 500 13px/1.3 var(--font); cursor: pointer; }
  button:hover, button[aria-expanded=true] { background: var(--echo-fill-3); }
  button:disabled { opacity: .55; cursor: default; }
  .warning, [role=alert] { font: var(--t-meta); color: var(--tone-handsfree); margin: 0; }
  [role=alert] { color: var(--tone-error-text); }
</style>
