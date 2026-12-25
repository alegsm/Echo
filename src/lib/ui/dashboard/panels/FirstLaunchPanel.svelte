<script module lang="ts">
  export type FirstLaunchInitialState = { step?: number };
</script>

<script lang="ts">
  import { hostedLanguageNotice } from './languages-controller';
  import { dashboardGlow } from '../dashboard-motion';
  import { tick, untrack } from 'svelte';
  import { localLabel, selectedProvider } from '#lib/core/settings.ts';
  import EchoMark from '#lib/ui/brand/EchoMark.svelte';
  import { getDashboardContext } from '../context.js';
  import { createSetupController } from './setup-controller';
  import { hostedModel, modelLabel, switchNotice } from './provider-selection';
  import { desktopPlatform } from './permissions-controller';
  import PermissionsPanel from './PermissionsPanel.svelte';
  import DashboardCard from '../layout/DashboardCard.svelte';
  import LocalModelSession from './LocalModelSession.svelte';
  import AppleSpeechCard from './AppleSpeechCard.svelte';
  import LocalSettings from './LocalSettings.svelte';
  import ProviderPanel from './ProviderPanel.svelte';

  let { initialState = {} }: { initialState?: FirstLaunchInitialState } = $props();
  const initial = untrack(() => initialState);
  const ctx = getDashboardContext();
  const local = $derived(ctx.settings().transcriptionSource === 'local');
  const provider = $derived(modelLabel(hostedModel(ctx, ctx.settings().providerId)));
  const selected = $derived(selectedProvider(ctx.settings()));
  let permissionIntro = $derived({
    windows: 'Give Echo access to your microphone.',
    linux: 'Linux shows no permission prompts. On Wayland, Control+Super needs your user in the input group.'
  }[desktopPlatform(ctx.permissions())] ?? 'Give Echo access to your microphone and recording shortcut.');
  const viewState = $state({ step: initial.step ?? 1 });
  const { setStep, finishSetup } = createSetupController(ctx, viewState, {
    tick, focusHeading: () => document.querySelector<HTMLElement>('.first-launch h1')?.focus()
  });
</script>

<div class="first-launch">
  <header>
    <EchoMark />
    <h1 tabindex="-1">{viewState.step === 1 ? 'Welcome to Echo' : 'Transcription'}</h1>
    <p>{viewState.step === 1 ? permissionIntro : 'Choose where Echo transcribes your recordings.'}</p>
  </header>
  <ol aria-label="Setup steps">
    {#each ['Permissions', 'Transcription'] as label, i}
      <li {@attach dashboardGlow} class:echo-lit={viewState.step === i + 1} aria-current={viewState.step === i + 1 ? 'step' : undefined}>{i + 1}<span>{label}</span></li>
    {/each}
  </ol>
  {#if viewState.step === 1}
    <PermissionsPanel />
    {#if desktopPlatform(ctx.permissions()) !== 'linux'}<p class="hint">You can continue now and grant permissions later in Settings.</p>{/if}
    <footer><button type="button" onclick={() => ctx.setActiveTab('history')}>Browse Echo</button><button type="button" class="primary" onclick={() => setStep(2)}>Continue</button></footer>
  {:else}
    <LocalModelSession>
      {#snippet children(models, apple)}
        {@const saving = models.some(model => model.view.savingSource)}
        {@const active = models.find(model => model.selected())}
        <DashboardCard padding="var(--card-pad)">
          <h2>Transcription source</h2>
          <p class="hint" id="setup-language">Hosted transcription may incur charges. {hostedLanguageNotice}</p>
          <div class="sources" role="group" aria-label="Transcription source" aria-busy={saving}>
            <button type="button" id="setup-hosted" aria-describedby="setup-language" data-action="hosted" aria-pressed={!local} aria-disabled={apple.locked()}
              onclick={() => apple.active() ? apple.hosted() : active?.select('hosted')}>Hosted · {provider}</button>
            {#each models as model (model.modelId)}
              {@const disabled = !model.selected() && !model.canSelectLocal()}
              <button type="button" id="{model.modelId}-local" data-action="local" data-model-id={model.modelId}
                aria-pressed={model.selected()} aria-disabled={model.locked() || model.view.pending || disabled}
                {disabled} aria-describedby="local-help-{model.modelId}" onclick={() => model.select('local')}>
                {localLabel(model.modelId)}
              </button>
            {/each}
            {#if apple.visible()}
              <button type="button" aria-controls="apple-speech" onclick={apple.focusLanguage}>Apple Speech languages ↓</button>
            {/if}
          </div>
          <p class="hint" role="status">{saving ? 'Saving source…' : local
            ? `${localLabel(ctx.settings().localModel, ctx.settings().appleSpeechLocale)} selected. New recordings stay on this device.`
            : selected ? `Hosted selected. New recordings go to ${provider}. ${switchNotice(ctx, selected.id)}`.trim()
            : 'Hosted selected. Choose a model before recording.'}</p>
        </DashboardCard>
        <h2>On this device · {models.length + Number(apple.visible())} models</h2>
        {#each models as controller (controller.modelId)}
          <LocalSettings {controller} setup />
        {/each}
        {#if apple.visible()}<AppleSpeechCard {apple} setup />{/if}
      {/snippet}
    </LocalModelSession>
    {#if ctx.settings().transcriptionSource === 'hosted'}
      <details>
        <summary>Set up Hosted with a provider key</summary>
        <ProviderPanel />
      </details>
    {/if}
    <footer><button type="button" onclick={() => setStep(1)}>Back</button><button type="button" class="primary" onclick={finishSetup}>Start using Echo</button></footer>
  {/if}
</div>

<style>
  .first-launch { width: min(100%, 680px); margin: 0 auto; display: flex; flex-direction: column; gap: var(--card-gap); }
  header { display: flex; flex-direction: column; align-items: center; gap: 12px; padding: 8px 0 12px; text-align: center; text-shadow: var(--echo-field-halo); }
  h1 { margin: 0; font: var(--t-title); color: var(--echo-fg); }
  p { margin: 0; font: var(--t-body); color: var(--echo-fg-2); }
  ol { display: flex; flex-wrap: wrap; gap: 12px; list-style: none; margin: 0 0 6px; padding: 0; }
  li { display: flex; align-items: center; gap: 10px; flex: 1; padding: 12px 16px; border-radius: var(--r-control); background: var(--echo-well); color: var(--echo-fg-3); font: var(--t-meta); }
  li[aria-current] { color: var(--echo-fg); }
  summary { cursor: pointer; padding: 10px 4px; font: var(--t-label); color: var(--echo-fg); }
  h2 { margin: 0; font: var(--t-label); font-weight: 600; }
  .sources { display: flex; flex-wrap: wrap; gap: 8px; margin: 10px 0 8px; }
  .sources button { padding: 6px 12px; font: 500 13px/1.3 var(--font); }
  .sources button[aria-pressed="true"] { background: var(--echo-light); color: var(--echo-ink-on-light); }
  .sources button[aria-disabled="true"] { opacity: .55; cursor: not-allowed; }
  .hint { font: var(--t-meta); }
  footer { display: flex; flex-wrap: wrap; justify-content: space-between; gap: 12px; }
  button { min-height: 38px; padding: 0 18px; border: 0; border-radius: var(--r-bar); background: var(--echo-fill-1); color: var(--echo-fg); font: var(--t-label); cursor: pointer; box-shadow: inset 0 0 0 1px var(--echo-hairline); }
  button:hover { background: var(--echo-fill-2); }
  .primary { background: var(--echo-light); color: var(--echo-ink-on-light); }
  .primary:hover { background: var(--tone-record); }
</style>
