<script lang="ts">
  import { providerOptions } from '#lib/core/settings.ts';
  import { getDashboardContext } from '../context';
  import DashboardCard from '../layout/DashboardCard.svelte';
  import ModelHeading from './ModelHeading.svelte';
  import { assetLabels, languageName, operationLabels, outcomeLabels, type AppleController } from './apple-speech-controller';

  let { apple, setup = false, noHostedKeys = false }: {
    apple: AppleController;
    setup?: boolean;
    noHostedKeys?: boolean;
  } = $props();
  const ctx = getDashboardContext();
  const view = $derived(apple.view);
  const status = $derived(view.status);
  const active = $derived(apple.active());
  const saved = $derived(apple.savedLocale());
  const provider = $derived(providerOptions.find(({ id }) => id === ctx.settings().providerId)?.label);
  const locale = $derived(apple.locale());
  const available = $derived(!view.readFailed && status?.availability === 'available');
  const languages = $derived(available && status ? Object.entries(status.locales) : []);
  const asset = $derived(available ? status?.locales[locale] : undefined);
  const running = $derived(status?.operation);
  const locked = $derived(apple.locked() || !!view.reading);
  const outcome = $derived(status?.outcome);
  const canRefresh = $derived(!view.reading && (!apple.locked() || !!running || view.readFailed));
  const stale = $derived(available && !running && (!status?.generation || status.revision !== ctx.settingsRevision?.()));
</script>

<article id="apple-speech" aria-label="Apple Speech" class="model-card local-model" class:active tabindex="-1" {@attach apple.attach}>
  <DashboardCard padding="14px 15px">
    <div class="model-row">
      <ModelHeading index={0} name="Apple Speech" detail="macOS · Offline" />
      {#if active && !setup}
        <button type="button" data-action="hosted" aria-disabled={apple.locked()} aria-describedby="apple-hosted-help"
          onclick={apple.hosted}>Switch to Hosted</button>
      {/if}
    </div>
    {#if active}
      <p class="saved" role="status">Selected · {saved}{#if view.readFailed || (status && (!available || !saved || status.locales[saved] !== 'installed'))} · Unavailable{/if}</p>
      {#if !setup}<p id="apple-hosted-help">Hosted sends recordings to {provider}{noHostedKeys ? ' and needs an API key to transcribe' : ''}.</p>{/if}
    {/if}
    {#if available && languages.length}
      <label for="apple-language">Apple Speech language</label>
      <select id="apple-language" class="language-picker" value={locale} disabled={locked} aria-describedby="apple-help"
        onchange={event => { view.draft = event.currentTarget.value; view.error = undefined; }}>
        <option value="">Choose a language</option>
        {#if locale && !asset}
          <option value={locale}>{languageName(locale)} · Unavailable</option>
        {/if}
        {#each languages as [tag, state] (tag)}
          <option value={tag}>{languageName(tag)} · {assetLabels[state]}</option>
        {/each}
      </select>
    {:else if view.readFailed || status?.availability === 'failed'}
      <p role="alert">Couldn’t check Apple Speech. Refresh to try again.</p>
    {:else if status && !available}
      <p>Apple Speech is unavailable. It needs Apple silicon, macOS 26 or later and a build with Apple Speech.</p>
    {:else if available}
      <p>No supported languages found on this Mac.</p>
    {/if}
    <div class="actions">
      <span role="status" aria-atomic="true">
        {#if running}{operationLabels[running.phase]} · {running.locale}
        {:else if view.reading}Checking languages…
        {:else if locale && available}{locale} · {asset ? assetLabels[asset] : 'Unavailable'}{/if}
      </span>
      {#if running?.phase === 'installing'}
        {#key running.operationId}
          {@const id = running.operationId}
          <button type="button" data-action="cancel-install" aria-disabled={view.cancelling === id}
            onclick={() => apple.cancel(id)}>Cancel installation</button>
        {/key}
      {:else if !running}
        {#if asset === 'supported'}
          <button type="button" data-action="install" aria-disabled={locked || stale} onclick={() => apple.install()}>Install language</button>
        {:else if asset === 'installed' && (!active || locale !== saved)}
          <button type="button" data-action="apple" class="use-model" aria-disabled={locked || stale} onclick={apple.activate}>Use Apple Speech</button>
        {/if}
      {/if}
      <button type="button" data-action="refresh" aria-label="Refresh Apple Speech status" aria-disabled={!canRefresh}
        onclick={() => canRefresh && apple.read()}>Refresh</button>
    </div>
    {#if view.error}<p role="alert">{view.error}</p>
    {:else if stale}<p role="status">Settings changed. Refresh before installing or switching.</p>
    {:else if outcome && !view.readFailed && view.outcomeLocale === locale}
      <p role={outcome === 'installed' || outcome === 'cancelled' ? 'status' : 'alert'}>{outcomeLabels[outcome]}</p>
    {/if}
    <p id="apple-help">Choosing a language or installing it keeps your current destination. macOS manages language files and memory. Echo can’t remove them.</p>
  </DashboardCard>
</article>

<style>
  article { min-width: 0; overflow-wrap: anywhere; }
  article :global(.dashboard-card__inner) { gap: 10px; }
  .model-row, .actions { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }
  .model-row { justify-content: space-between; }
  p, .actions, label { margin: 0; color: var(--echo-fg-2); font: var(--t-meta); }
  label { display: block; color: var(--echo-fg); }
  select { width: 100%; scroll-margin-block: 48px; }
  .actions span { margin-right: auto; }
  .saved { color: var(--echo-fg); font-weight: 600; }
  [role=alert] { color: var(--tone-error-text); }
  #apple-hosted-help { color: var(--tone-handsfree); }
  button { min-height: 34px; padding: 6px 14px; border: 0; border-radius: var(--r-bar); background: var(--echo-fill-1); box-shadow: inset 0 0 0 1px var(--echo-hairline); color: var(--echo-fg); font: 500 13px/1.3 var(--font); cursor: pointer; }
  button:enabled:hover { background: var(--echo-fill-2); }
  button[aria-disabled=true] { opacity: .55; cursor: default; }
  .use-model { background: var(--echo-light); color: var(--echo-ink-on-light); }
  .use-model:enabled:hover { background: var(--tone-record); }
</style>
