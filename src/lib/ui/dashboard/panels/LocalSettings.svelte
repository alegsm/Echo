<script lang="ts">
  import { providerOptions } from '#lib/core/settings.ts';
  import { getDashboardContext } from '../context.js';
  import DashboardCard from '../layout/DashboardCard.svelte';
  import ModelHeading from './ModelHeading.svelte';
  import { modelActions, modelError, phaseLabels, type LocalModelController } from './local-model-controller';

  let { setup = false, noHostedKeys = false, controller }: {
    setup?: boolean;
    noHostedKeys?: boolean;
    controller: LocalModelController;
  } = $props();
  const ctx = getDashboardContext();
  const modelId = $derived(controller.modelId);
  const name = $derived('Parakeet ' + controller.variant);
  const view = $derived(controller.view);
  const selected = $derived(controller.selected());
  const offerHosted = $derived(!setup && selected);
  const engine = $derived(controller.engine.status);
  const resident = $derived(engine?.modelId === modelId ? engine : undefined);
  const engineState = $derived(resident?.state ?? (selected && engine?.modelId === null ? engine.state : undefined));
  const engineLabels = { stopped: 'Stopped', loading: 'Loading', running: 'Running', idle: 'Idle', stopping: 'Stopping', failed: 'Failed' };
  const memory = $derived(resident?.footprintBytes == null ? 'Memory unavailable'
    : Math.round(resident.footprintBytes / (1024 * 1024)) + ' MiB');
  const provider = $derived(providerOptions.find(({ id }) => id === ctx.settings().providerId)?.label);
  const locked = $derived(controller.locked());
  const catalog = $derived(view.catalog);
  const status = $derived(view.status);
  const eligible = $derived(controller.canSelectLocal());
  const choices = $derived(modelActions(view).filter(([action]) => action !== 'remove' || !selected));
  const failure = $derived(view.failure ?? modelError(status));
  $effect(() => {
    if (locked || selected) controller.closeDialog();
  });
  const bytes = new Intl.NumberFormat('en-US');
</script>

<article class="model-card" class:active={selected} aria-label={name}>
  <DashboardCard padding="14px 15px">
    <div class="local-model" id={modelId} data-model-id={modelId}>
      <div class="model-row">
        <ModelHeading index={0} {name} detail="NVIDIA · TDT 0.6B v3" />
        <div class="actions" {@attach controller.attachActions} tabindex="-1" role="group" aria-label="{name} controls">
          {#if selected}<span class="active-tag" class:in-setup={setup}><span aria-hidden="true">✓</span> {controller.variant} selected</span>{/if}
          {#each choices as [action, label] (action)}
            <button type="button" id="{modelId}-{action}" data-action={action} aria-label="{label} {name}" aria-disabled={view.pending || locked || (action === 'remove' && !controller.canRemove())}
              class:use-model={action === 'download' || action === 'verify'} onclick={() => controller.choose(action)}>{label}</button>
          {/each}
          {#if resident?.state === 'idle' && resident.idleGeneration != null}
            {#key resident.idleGeneration}
              {@const generation = resident.idleGeneration}
              <button type="button" id="{modelId}-stop" data-action="stop" aria-label="Stop engine for {name}" aria-disabled={locked || view.pending} aria-describedby="engine-help-{modelId}"
                onclick={() => controller.stopEngine(generation)}>Stop engine</button>
            {/key}
          {/if}
          {#if offerHosted}
            <button type="button" id="{modelId}-hosted" data-action="hosted" aria-label="Switch to Hosted from {name}" aria-disabled={locked || view.savingSource} aria-describedby="hosted-help-{modelId}"
              onclick={() => controller.select('hosted')}>Switch to Hosted</button>
          {/if}
          {#if !setup && !selected && eligible}
            <button type="button" class="use-model" id="{modelId}-local" data-action="local" aria-disabled={locked || view.pending}
              onclick={() => controller.select('local')}>Use {name}</button>
          {/if}
        </div>
      </div>
      {#if offerHosted}
        <p class="hosted-help" id="hosted-help-{modelId}">Hosted sends recordings to {provider}{noHostedKeys ? ' and needs an API key to transcribe' : ''}.</p>
      {/if}
      <div class="facts">
        {#if catalog}
          <span>{catalog.languages.length} languages</span><span>{(catalog.bytes / 1_000_000).toFixed(1)} MB</span><span>Offline</span>
        {/if}
        <span id="{modelId}-file" class="phase" role="status" aria-label="{name} file" aria-atomic="true">{view.savingSource ? 'Saving source…' : status ? phaseLabels[status.state] : view.pending ? 'Checking model…' : 'Status unavailable'}</span>
      </div>
      {#if resident || (view.engineAvailable && (engineState || status?.state === 'installed'))}
        <div class="facts engine">
          <span id="{modelId}-engine" role="status" aria-label="{name} engine">
            {#if engineState}{resident ? 'Engine' : 'Shared engine'} · {engineLabels[engineState]}
            {:else if engine}Not loaded
            {:else}Engine status unavailable{/if}
          </span>
          {#if resident}<span>{memory}</span>{/if}
        </div>
      {/if}
      {#if resident?.state === 'idle'}
        <p id="engine-help-{modelId}">Stops after 10 idle minutes. Stopping frees memory and keeps the model, selection and pending retries.</p>
      {:else if engineState === 'failed'}
        <p class="error" role="alert">The Parakeet engine stopped after an error. Check the model file before retrying.</p>
      {/if}
      {#if selected && controller.engine.error}<p class="error" role="alert">{controller.engine.error}</p>{/if}
      {#if view.stopError}<p class="error" role="alert">{view.stopError}</p>{/if}
      {#if view.sourceError}<p class="error" role="alert">{view.sourceError}</p>{/if}
      <p id="local-help-{modelId}">Local needs no key. Parakeet detects the language automatically, ignores prompt hints and Phrasebook Terms, and supports Replacements.</p>
      {#if view.engineAvailable === false}
        <p class="error" role="status" aria-label="{name} availability" id="{modelId}-availability">Engine unavailable. {name} requires an Apple silicon Mac and a build with the local engine.</p>
      {:else if selected && status?.state === 'present_unverified'}
        <p>Echo will verify the file offline at the next recording. You can also verify it now.</p>
      {:else if selected && !eligible && !view.pending}
        <p class="error">{name} is unavailable until the model is verified.</p>
      {:else if !selected && !eligible}
        <p>Install and verify {name} to use it.</p>
      {/if}
      {#if selected && (status?.state === 'installed' || status?.state === 'invalid' || status?.state === 'present_unverified')}
        <p>Switch models before removing {name}.</p>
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
          <progress id="{modelId}-progress" aria-label="{name} download" value={status.downloadedBytes} max={status.totalBytes}></progress>
          <span>{(status.downloadedBytes / 1_000_000).toFixed(1)} / {(status.totalBytes / 1_000_000).toFixed(1)} MB · {Math.floor(100 * status.downloadedBytes / status.totalBytes)}%</span>
        </div>
      {:else if status?.state === 'verifying'}
        <progress id="{modelId}-progress" aria-label="Verifying {name}"></progress>
      {/if}
      {#if failure}<p class="error" role="alert">{failure}</p>{/if}
      {#if catalog}
        <details>
          <summary id="{modelId}-details" aria-label="Model details for {name}">Model details</summary>
          <details>
            <summary id="{modelId}-languages" aria-label="Supported languages ({catalog.languages.length}) for {name}">Supported languages ({catalog.languages.length})</summary>
            <p>{catalog.languages.join(', ')}</p>
          </details>
          <details>
            <summary id="{modelId}-source" aria-label="Source and license for {name}">Source and license</summary>
            <p>Downloading shares your IP address with huggingface.co and us.aws.cdn.hf.co. No API key is required.</p>
            <dl>
              <dt>Source</dt><dd>{catalog.source}</dd>
              <dt>Revision</dt><dd>{catalog.revision}</dd>
              <dt>File</dt><dd>{catalog.filename} ({bytes.format(catalog.bytes)} bytes)</dd>
              <dt>SHA-256</dt><dd>{catalog.sha256}</dd>
            </dl>
            <p class="notice">{catalog.notice}</p>
            <details>
              <summary id="{modelId}-license" aria-label="CC BY 4.0 license text for {name}">CC BY 4.0 license text</summary>
              <pre>{catalog.license}</pre>
            </details>
          </details>
        </details>
      {/if}
    </div>
  </DashboardCard>
</article>

<dialog id="{modelId}-removal" {@attach controller.attachDialog} aria-labelledby="remove-model-title-{modelId}" aria-describedby="remove-model-detail-{modelId}"
  onkeydown={controller.dialogKey} oncancel={(event) => { event.preventDefault(); controller.closeDialog(); }}>
  <h3 id="remove-model-title-{modelId}">Remove {name}?</h3>
  <p id="remove-model-detail-{modelId}">This deletes the model from this device. You can download it again. Your recording destination stays unchanged.</p>
  <div class="actions">
    <button type="button" id="{modelId}-cancel-remove" aria-label="Cancel removal of {name}" onclick={() => controller.closeDialog()}>Cancel</button>
    <button type="button" id="{modelId}-confirm-remove" data-action="remove" aria-label="Remove model {name}" onclick={() => controller.closeDialog(true)}>Remove model</button>
  </div>
</dialog>

<style>
  article { min-width: 0; }
  .local-model { min-width: 0; overflow-wrap: anywhere; }
  h3 { margin: 0; font: var(--t-label); font-weight: 600; }
  p, dl, pre, .progress { margin: 4px 0 0; color: var(--echo-fg-2); font: var(--t-meta); }
  .model-row { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 10px; margin: 0 0 10px; }
  .facts { display: flex; gap: 6px 14px; flex-wrap: wrap; margin-bottom: 12px; font: var(--t-meta); color: var(--echo-fg-2); }
  .hosted-help { color: var(--tone-handsfree); margin-bottom: 10px; }
  .active-tag.in-setup { color: var(--tone-success); font: var(--t-meta); }
  .phase { margin-left: auto; }
  .engine { justify-content: space-between; margin-bottom: 4px; font-variant-numeric: tabular-nums; }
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
