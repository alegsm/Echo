<script lang="ts">
  import { localLabel, parakeet, providerOptions } from '#lib/core/settings.ts';
  import { getDashboardContext } from '../context.js';
  import type { AppleController } from './apple-speech-controller';
  import ModelHeading from './ModelHeading.svelte';
  import { modelActions, modelError, phaseLabels, type LocalModelView, type LocalModelController } from './local-model-controller';

  let { setup = false, noHostedKeys = false, view, controller, speech }: {
    setup?: boolean;
    speech?: AppleController;
    noHostedKeys?: boolean;
    view: LocalModelView;
    controller: LocalModelController;
  } = $props();
  const ctx = getDashboardContext();
  const localSelected = $derived(ctx.settings().transcriptionSource === 'local');
  const apple = $derived(localSelected && ctx.settings().localModel === 'apple-speech');
  const parakeetSelected = $derived(localSelected && !apple);
  const offerHosted = $derived(!setup && parakeetSelected);
  // Keep the global sequence in the controller even when another model owns the worker.
  const engine = $derived(view.engine?.modelId === parakeet || view.engine?.state === 'stopped'
    || view.engine?.state === 'failed' ? view.engine : undefined);
  const engineLabels = { stopped: 'Stopped', loading: 'Loading', running: 'Running', idle: 'Idle', stopping: 'Stopping', failed: 'Failed' };
  const memory = $derived(engine?.footprintBytes == null ? 'Memory unavailable'
    : Math.round(engine.footprintBytes / (1024 * 1024)) + ' MiB');
  const provider = $derived(providerOptions.find(({ id }) => id === ctx.settings().providerId)?.label);
  const locked = $derived(controller.locked());
  const catalog = $derived(view.catalog);
  const status = $derived(view.status);
  const eligible = $derived(controller.canSelectLocal());
  const choices = $derived(modelActions(view).filter(([action]) => action !== 'remove' || !parakeetSelected));
  const failure = $derived(view.failure ?? modelError(status));
  $effect(() => {
    if (locked || parakeetSelected) controller.closeDialog();
  });
  const bytes = new Intl.NumberFormat('en-US');
</script>

<div class="local-model" class:in-setup={setup}>
  {#if setup}
    <h2>Transcription source</h2>
    <div class="actions sources" role="group" aria-label="Transcription source" aria-busy={view.savingSource}>
      <button type="button" data-action="hosted" aria-pressed={!localSelected} aria-disabled={locked}
        onclick={() => controller.select('hosted')}>Hosted · {provider}</button>
      <button type="button" data-action="local" aria-pressed={parakeetSelected} aria-disabled={locked || view.pending || (!parakeetSelected && !eligible)}
        disabled={!parakeetSelected && !eligible} aria-describedby="local-help" onclick={() => controller.select('local')}>Local · Parakeet</button>
      {#if speech?.visible()}
        <button type="button" aria-controls="apple-speech" onclick={speech.focusLanguage}>Apple Speech languages ↓</button>
      {/if}
    </div>
    <p role="status">{view.savingSource ? 'Saving source…' : apple ? localLabel('apple-speech', ctx.settings().appleSpeechLocale) : parakeetSelected
      ? 'Local selected. New recordings stay on this device.'
      : `Hosted selected. New recordings go to ${provider}.`}</p>
    <h3 class="device">On this device</h3>
  {/if}
  <div class="model-row">
    <ModelHeading index={0} name="Parakeet" detail="NVIDIA · TDT 0.6B v3 · Q4_K_M" />
    <div class="actions" {@attach controller.attachActions} tabindex="-1" role="group" aria-label="Model controls">
      {#if !setup && parakeetSelected}<span class="active-tag"><span aria-hidden="true">✓</span> Active</span>{/if}
      {#each choices as [action, label] (action)}
        <button type="button" data-action={action} aria-disabled={view.pending || locked || (action === 'remove' && !controller.canRemove())}
          class:use-model={action === 'download' || action === 'verify'} onclick={() => controller.choose(action)}>{label}</button>
      {/each}
      {#if engine?.state === 'idle' && engine.idleGeneration != null}
        {#key engine.idleGeneration}
          {@const generation = engine.idleGeneration}
          <button type="button" data-action="stop" aria-disabled={locked || view.pending} aria-describedby="engine-help"
            onclick={() => controller.stopEngine(generation)}>Stop engine</button>
        {/key}
      {/if}
      {#if offerHosted}
        <button type="button" data-action="hosted" aria-disabled={locked || view.savingSource} aria-describedby="hosted-help"
          onclick={() => controller.select('hosted')}>Switch to Hosted</button>
      {/if}
      {#if !setup && !parakeetSelected && eligible}
        <button type="button" class="use-model" data-action="local" aria-disabled={locked || view.pending}
          onclick={() => controller.select('local')}>Use Parakeet</button>
      {/if}
    </div>
  </div>
  {#if offerHosted}
    <p id="hosted-help">Hosted sends recordings to {provider}{noHostedKeys ? ' and needs an API key to transcribe' : ''}.</p>
  {/if}
  <div class="facts">
    {#if catalog}
      <span>{catalog.languages.length} languages</span><span>{(catalog.bytes / 1_000_000).toFixed(1)} MB</span><span>Offline</span>
    {/if}
    <span class="phase" role="status" aria-atomic="true">{view.savingSource ? 'Saving source…' : status ? phaseLabels[status.state] : view.pending ? 'Checking model…' : 'Status unavailable'}</span>
  </div>
  <div class="facts engine">
    <span role="status">Parakeet engine · {engine ? engineLabels[engine.state] : 'Unavailable'}</span>
    <span>{memory}</span>
  </div>
  {#if engine?.state === 'idle'}
    <p id="engine-help">Stops after 10 idle minutes. Stopping frees memory and keeps the model, selection and pending retries.</p>
  {:else if engine?.state === 'failed'}
    <p class="error" role="alert">Parakeet stopped after an error. Check the model file before retrying.</p>
  {/if}
  {#if view.engineError}<p class="error" role="alert">{view.engineError}</p>{/if}
  {#if view.sourceError}<p class="error" role="alert">{view.sourceError}</p>{/if}
  <p id="local-help">Local needs no key. Parakeet detects the language, ignores prompt hints and Phrasebook Terms, and supports Replacements.</p>
  {#if view.engineAvailable === false}
    <p class="error">Parakeet is unavailable. It requires an Apple silicon Mac and a build with the local engine.</p>
  {:else if parakeetSelected && status?.state === 'present_unverified'}
    <p>Echo will verify the file offline at the next recording. You can also verify it now.</p>
  {:else if parakeetSelected && !eligible && !view.pending}
    <p class="error">Parakeet is unavailable until the model is verified.</p>
  {:else if !parakeetSelected && !eligible}
    <p>Install and verify Parakeet to use it.</p>
  {/if}
  {#if parakeetSelected && (status?.state === 'installed' || status?.state === 'invalid' || status?.state === 'present_unverified')}
    <p>Switch models before removing Parakeet.</p>
  {/if}
  {#if status?.state === 'partial' || status?.state === 'discard_required'}
    <p>Discard deletes the downloaded portion. A new download starts from the beginning.</p>
  {:else if status?.state === 'downloading' || (status?.state === 'verifying' && status.operationId)}
    <p>Cancel download stops the operation and deletes the partial file.</p>
  {/if}
  {#if choices.some(([action]) => action === 'download')}
    <p>Downloading shares your IP address with huggingface.co and us.aws.cdn.hf.co.</p>
  {/if}
  {#if status && (status.state === 'downloading' || status.state === 'partial')}
    <div class="progress">
      <progress aria-label="Parakeet download" value={status.downloadedBytes} max={status.totalBytes}></progress>
      <span>{(status.downloadedBytes / 1_000_000).toFixed(1)} / {(status.totalBytes / 1_000_000).toFixed(1)} MB · {Math.floor(100 * status.downloadedBytes / status.totalBytes)}%</span>
    </div>
  {:else if status?.state === 'verifying'}
    <progress aria-label="Verifying Parakeet"></progress>
  {/if}
  {#if failure}<p class="error" role="alert">{failure}</p>{/if}
  {#if catalog}
    <details>
      <summary>Model details</summary>
      <details>
        <summary>Supported languages ({catalog.languages.length})</summary>
        <p>{catalog.languages.join(', ')}</p>
      </details>
      <details>
        <summary>Source and license</summary>
        <p>Downloading shares your IP address with huggingface.co and us.aws.cdn.hf.co. No API key is required.</p>
        <dl>
          <dt>Source</dt><dd>{catalog.source}</dd>
          <dt>Revision</dt><dd>{catalog.revision}</dd>
          <dt>File</dt><dd>{catalog.filename} ({bytes.format(catalog.bytes)} bytes)</dd>
          <dt>SHA-256</dt><dd>{catalog.sha256}</dd>
        </dl>
        <p class="notice">{catalog.notice}</p>
        <details>
          <summary>CC BY 4.0 license text</summary>
          <pre>{catalog.license}</pre>
        </details>
      </details>
    </details>
  {/if}
</div>

<dialog {@attach controller.attachDialog} aria-labelledby="remove-model-title" aria-describedby="remove-model-detail"
  onkeydown={controller.dialogKey} oncancel={(event) => { event.preventDefault(); controller.closeDialog(); }}>
  <h3 id="remove-model-title">Remove Parakeet?</h3>
  <p id="remove-model-detail">This deletes the model from this device. You can download it again. Your recording destination stays unchanged.</p>
  <div class="actions">
    <button type="button" onclick={() => controller.closeDialog()}>Cancel</button>
    <button type="button" data-action="remove" onclick={() => controller.closeDialog(true)}>Remove model</button>
  </div>
</dialog>

<style>
  .local-model { min-width: 0; overflow-wrap: anywhere; }
  h2, h3 { margin: 0; font: var(--t-label); font-weight: 600; }
  p, dl, pre, .progress { margin: 4px 0 0; color: var(--echo-fg-2); font: var(--t-meta); }
  .model-row { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 10px; margin: 14px 0 10px; }
  .sources { margin: 10px 0 8px; }
  .sources button[aria-pressed="true"] { background: var(--echo-light); color: var(--echo-ink-on-light); }
  .sources button:disabled { color: var(--echo-fg-3); cursor: not-allowed; }
  .device { margin-top: 18px; }
  .facts { display: flex; gap: 6px 14px; flex-wrap: wrap; margin-bottom: 12px; font: var(--t-meta); color: var(--echo-fg-2); }
  #hosted-help { color: var(--tone-handsfree); margin-bottom: 10px; }
  .phase { margin-left: auto; }
  .engine { justify-content: space-between; margin-bottom: 4px; font-variant-numeric: tabular-nums; }
  .local-model:not(.in-setup) .model-row { margin-top: 0; }
  details details { padding-left: 12px; }
  .actions { display: flex; align-items: center; flex-wrap: wrap; gap: 8px; }
  button { min-height: 34px; padding: 6px 16px; border: 0; border-radius: var(--r-bar); background: var(--echo-fill-1); box-shadow: inset 0 0 0 1px var(--echo-hairline); color: var(--echo-fg); font: 500 13px/1.3 var(--font); cursor: pointer; }
  button:hover { background: var(--echo-fill-2); }
  button[aria-disabled="true"] { opacity: .55; cursor: not-allowed; }
  .error, button[data-action="remove"] { color: var(--tone-error-text); }
  .progress { font-variant-numeric: tabular-nums; }
  progress { display: block; width: 100%; height: 8px; margin: 6px 0; accent-color: var(--tone-record); }
  details { margin-top: 4px; }
  summary { padding: 6px 0; color: var(--echo-fg); font: var(--t-meta); cursor: pointer; }
  dl { display: grid; grid-template-columns: auto minmax(0, 1fr); gap: 5px 12px; margin: 10px 0; }
  dd { margin: 0; user-select: text; }
  pre, .notice { white-space: pre-wrap; user-select: text; }
  dialog { max-width: min(380px, calc(100vw - 32px)); padding: var(--card-pad); border: 1px solid var(--echo-hairline); border-radius: var(--r-card); background: var(--echo-canvas); color: var(--echo-fg); }
  dialog::backdrop { background: rgba(0, 0, 0, 0.6); }
  dialog p { margin: 8px 0 16px; font: var(--t-body); }
</style>
