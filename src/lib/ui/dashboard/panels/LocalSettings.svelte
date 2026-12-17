<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { invoke } from '@tauri-apps/api/core';
  import { listen } from '@tauri-apps/api/event';
  import { createLocalModelClient } from '#lib/runtime/desktop/local-model-client.ts';
  import { createLocalModelController, modelActions, modelError, phaseLabels, type LocalModelView } from './local-model-controller';

  let dialog: HTMLDialogElement;
  let actions: HTMLDivElement;
  const view = $state<LocalModelView>({ pending: false });
  const { mount, choose, closeDialog, dialogKey } = createLocalModelController(
    createLocalModelClient({ invoke, listen }), view, { tick, dialog: () => dialog, actions: () => actions }
  );
  onMount(mount);
  const catalog = $derived(view.catalog);
  const status = $derived(view.status);
  const choices = $derived(modelActions(view));
  const failure = $derived(view.failure ?? modelError(status));
  const bytes = new Intl.NumberFormat('en-US');
</script>

<div class="local-model">
  <h3>On this device</h3>
  <p>Install the model now for a future release. Dictation still uses your hosted provider. Parakeet ignores prompt hints.</p>
  <div class="model-row">
    <div>
      <p class="name">Parakeet TDT 0.6B v3 · Q4_K_M</p>
      {#if catalog}<p>{(catalog.bytes / 1_000_000).toFixed(1)} MB · NVIDIA · CC BY 4.0</p>{/if}
      <p role="status" aria-live="polite" aria-atomic="true">{status ? phaseLabels[status.state] : view.pending ? 'Checking model…' : 'Status unavailable'}</p>
    </div>
    <div class="actions" bind:this={actions} tabindex="-1" role="group" aria-label="Model controls">
      {#each choices as [action, label] (action)}
        <button type="button" data-action={action} aria-disabled={view.pending} onclick={() => choose(action)}>{label}</button>
      {/each}
    </div>
  </div>
  {#if status && (status.state === 'downloading' || status.state === 'partial')}
    <div class="progress">
      <progress aria-label="Parakeet download" value={status.downloadedBytes} max={status.totalBytes}></progress>
      <span>{bytes.format(status.downloadedBytes)} of {bytes.format(status.totalBytes)} bytes</span>
    </div>
  {:else if status?.state === 'verifying'}
    <progress aria-label="Verifying Parakeet"></progress>
  {/if}
  {#if failure}<p class="error" role="alert">{failure}</p>{/if}
  {#if catalog}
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
  {/if}
</div>

<dialog bind:this={dialog} aria-labelledby="remove-model-title" aria-describedby="remove-model-detail"
  onkeydown={dialogKey} oncancel={(event) => { event.preventDefault(); closeDialog(); }}>
  <h3 id="remove-model-title">Remove Parakeet?</h3>
  <p id="remove-model-detail">This deletes the model from this device. You can download it again. Hosted dictation stays unchanged.</p>
  <div class="actions">
    <button type="button" onclick={() => closeDialog()}>Cancel</button>
    <button type="button" data-action="remove" onclick={() => closeDialog(true)}>Remove model</button>
  </div>
</dialog>

<style>
  .local-model { min-width: 0; margin-top: 18px; padding-top: 16px; border-top: 1px solid var(--echo-divider); overflow-wrap: anywhere; }
  h3 { margin: 0; font: var(--t-label); font-weight: 600; }
  p, dl, pre, .progress { margin: 4px 0 0; color: var(--echo-fg-2); font: var(--t-meta); }
  .model-row { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 10px; margin: 14px 0 10px; }
  .name { margin: 0; color: var(--echo-fg); font: var(--t-label); }
  .actions { display: flex; flex-wrap: wrap; gap: 8px; }
  button { min-height: 34px; padding: 6px 16px; border: 0; border-radius: var(--r-bar); background: var(--echo-fill-1); box-shadow: inset 0 0 0 1px var(--echo-hairline); color: var(--echo-fg); font: 500 13px/1.3 var(--font); cursor: pointer; }
  button:hover { background: var(--echo-fill-2); }
  button[aria-disabled="true"] { cursor: wait; }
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
