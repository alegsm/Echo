<script lang="ts">
  import { hostedLanguageNotice } from './languages-controller';
  import { onDestroy, tick } from 'svelte';
  import { providerOptions, ratesCheckedOn, type ProviderId } from '#lib/core/settings.ts';
  import { getDashboardContext } from '../context';
  import DashboardCard from '../layout/DashboardCard.svelte';
  import ModelHeading from './ModelHeading.svelte';
  import ModelOption from './ModelOption.svelte';
  import ProviderPanel from './ProviderPanel.svelte';
  import { keepCardFocus, keyInvalid, keySaved, sharesKey, visibleProviders } from './provider-controller';
  import { modelFacts, modelLabel, modelOptions, names, operationFor, selectionLocked, saveDestination, type ProviderOperation } from './provider-selection';

  const ctx = getDashboardContext();
  const initial = $state<ProviderOperation>({ busy: false, checking: null });
  const operation = operationFor(ctx, initial);
  const locked = $derived(selectionLocked(ctx, operation));
  const visible = $derived(visibleProviders(ctx));
  const older = $derived(visible.filter((option) => option.older));
  let editor = $state<ProviderId>();
  let error = $state<{ id: ProviderId; message: string }>();
  let mounted = true;
  onDestroy(() => { mounted = false; });

  // Removing a key or leaving an older model can hide its card. Its editor closes with it.
  $effect.pre(() => {
    // Read `visible` even with no editor open, so a focused card that leaves still reruns this.
    const shown = visible.some(({ id }) => id === editor);
    const hidden = shown ? undefined : editor;
    const focused = document.activeElement;
    // Disabling a dialog button during the removal can already have dropped focus to the body.
    const card = hidden && focused === document.body
      ? document.getElementById(`provider-${hidden}`) : focused?.closest('.model-card');
    void keepCardFocus(card, tick, () => document.querySelector<HTMLElement>('.providers-page .section-heading h2'));
    if (hidden) editor = undefined;
  });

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

<p class="catalog-note" id="hosted-notice">Hosted recordings go to the provider you choose. Each provider requires an API key and may charge for use. Rates are US dollars, checked {ratesCheckedOn}. {hostedLanguageNotice}</p>
{#snippet modelCard(option: typeof visible[number])}
  {@const id = option.id}
  {@const saved = keySaved(ctx, id)}
  {@const active = ctx.settings().transcriptionSource === 'hosted' && ctx.settings().providerId === id}
  {@const setting = modelOptions[id]}
  {@const action = saved ? 'Manage key' : 'Add key'}
  <article id="provider-{id}" class="model-card" class:active>
    <DashboardCard padding="14px 15px">
      <div class="model-row">
        <ModelHeading index={providerOptions.indexOf(option) + 1} name={names[option.model]} detail={option.label} />
        <div class="actions">
          {#if active}<span class="active-tag"><span aria-hidden="true">✓</span> Active</span>{/if}
          <button type="button" class="manage" aria-label="{action} for {sharesKey(id) ? modelLabel(id) : option.label}" aria-expanded={editor === id}
            disabled={locked} onclick={(event) => edit(id, event.currentTarget)}>
            <svg width="15" height="15" viewBox="0 0 24 24" aria-hidden="true" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" fill="none">
              <circle cx="8" cy="16" r="5" /><path d="M11.5 12.5 21 3m-5 5 3 3m0-6 2 2" />
            </svg>{action}
          </button>
          {#if saved && !active}
            <!-- Keep the trigger focusable when the dialog closes. activate guards the lock. -->
            <button type="button" class="use-model" aria-describedby="hosted-notice" aria-label="Use model {names[option.model]}" aria-disabled={locked}
              onclick={(event) => activate(id, event.currentTarget)}>Use model</button>
          {/if}
        </div>
      </div>
      <ul class="model-facts" aria-label="{names[option.model]} details">
        {#each modelFacts(option) as fact (fact)}<li>{fact}</li>{/each}
      </ul>
      {#if setting}<ModelOption option={setting} {operation} />{/if}
      {#if saved && keyInvalid(ctx, id)}
        <p class="warning">Key needs attention. Check or replace it before recording.</p>
      {:else if active && !saved}
        <p class="warning">A key is required. Select Add key to paste one or find a saved key.</p>
      {/if}
      {#if error?.id === id && !active}<p role="alert">{error.message}</p>{/if}
      {#if editor === id}<ProviderPanel target={id} />{/if}
    </DashboardCard>
  </article>
{/snippet}

{#each visible.filter(({ older }) => !older) as option (option.id)}
  {@render modelCard(option)}
{/each}
{#if older.length}
  <div class="older" role="group" aria-labelledby="older-models">
    <h3 id="older-models">Older models</h3>
    <p class="catalog-note">These models keep working. Switch to a current model when you’re ready.</p>
    {#each older as option (option.id)}
      {@render modelCard(option)}
    {/each}
  </div>
{/if}

<style>
  .actions { display: flex; align-items: center; flex-wrap: wrap; gap: 8px; }
  button { display: inline-flex; gap: 6px; align-items: center; border: 0; border-radius: var(--r-bar); background: var(--echo-fill-1); box-shadow: inset 0 0 0 1px var(--echo-fill-3); padding: 7px 13px; min-height: 34px; color: var(--echo-fg); font: 500 13px/1.3 var(--font); cursor: pointer; }
  .manage:enabled:hover, button[aria-expanded=true] { background: var(--echo-fill-3); }
  button:disabled, button[aria-disabled=true] { opacity: .55; cursor: default; }
  .older { display: grid; grid-template-columns: minmax(0, 1fr); gap: 9px; margin-top: 8px; }
  h3 { margin: 0; font: var(--t-label); font-weight: 600; text-shadow: var(--echo-field-halo); }
  .warning, [role=alert] { font: var(--t-meta); color: var(--tone-handsfree); margin: 0; }
  [role=alert] { color: var(--tone-error-text); }
</style>
