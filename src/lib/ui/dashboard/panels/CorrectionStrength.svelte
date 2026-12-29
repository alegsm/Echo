<script lang="ts">
  import { tick } from 'svelte';
  import { languageNames, type LanguageId } from '#lib/core/settings.ts';
  import { getDashboardContext } from '../context';
  import { languages, strengths } from './correction-controller';
  import type { PolishController } from './polish-controller';
  import { grantTiming } from './hosted-polish-controller';
  import { models } from './polish-catalog';
  import CorrectionDisclosure from './CorrectionDisclosure.svelte';

  let { polish }: { polish: PolishController } = $props();
  const ctx = getDashboardContext();
  const controller = $derived(polish.strength);
  const view = $derived(controller.view);
  const inspected = $derived(polish.state.inspected);
  const grant = $derived(polish.state.status?.hosted);
  /** The question is about the permission in use, whatever timing is proposed meanwhile. */
  const timing = $derived(view.confirmation && grant?.active ? grantTiming(grant) : polish.hosted.timing());
  const settings = $derived(ctx.settings());
  const language = $derived(settings.languageMode === 'fixed'
    ? languageNames[settings.language as LanguageId] ?? settings.language
    : settings.languageMode === 'dynamic' ? 'Dynamic' : 'Automatic');
  const preview = $derived(view.preview);
  const error = $derived(controller.validation());
  const remaining = $derived(controller.remaining());
  const dirty = $derived(controller.dirty());
  const proof = $derived(controller.proof());
  let expanded = $state(false);
  let heading: HTMLSpanElement;
  let cancel = $state<HTMLButtonElement>();
  let editor = $state<HTMLTextAreaElement>();

  async function save(button: HTMLButtonElement, confirm = false) {
    heading.focus({ preventScroll: true });
    void controller.save(button.dataset.proof, confirm);
    await tick();
    if (view.confirmation && document.activeElement === heading) cancel?.focus();
  }
</script>

<div id="correction-strength">
  <div class="bar">
    <span id="strength-label" tabindex="-1" bind:this={heading}>Strength</span>
    {#if view.strength}
      <div class="options" role="radiogroup" aria-labelledby="strength-label" aria-describedby="strength-help">
        {#each (['low', 'medium', 'custom'] as const) as option}
          <label>
            <input type="radio" name="strength" id="strength-{option}" value={option}
              disabled={view.saving} checked={view.strength === option} onchange={() => controller.edit(option)} />
            {strengths[option]}
          </label>
        {/each}
      </div>
    {/if}
    <button type="button" id="correction-languages" class="link" onclick={() => ctx.setActiveTab('languages')}>
      Languages{view.settings === 'ready' ? ' · ' + language : ''} →
    </button>
  </div>
  {#if view.failed}
    <div class="read-error">
      <p role="alert">Saved instructions are unavailable. You can still dictate. Echo skips correction if it can’t read them. Damaged settings can’t be overwritten here.</p>
      <button type="button" id="retry-strength" disabled={polish.state.reading} onclick={polish.retryStrength}>Retry reading</button>
    </div>
  {:else if view.reading || polish.state.reading}
    <p role="status">Checking saved instructions…</p>
  {:else if polish.state.localError === 'unreachable'}
    <p role="alert">Model status unavailable. Retry the connection to review saved instructions.</p>
    <button type="button" onclick={polish.retryStrength}>Retry connection</button>
  {/if}
  {#if view.strength}
    <p id="strength-help">
      {#if view.strength === 'low'}Keep wording, join false breaks and remove clear hesitations and false starts.
      {:else if view.strength === 'medium'}Also fix grammar, remove accidental repeats and follow explicit self-corrections.
      {:else}Write your own instructions. Echo keeps the language and output rules.{/if}
      {#if inspected === 'onivo'}ONIVO may ignore strength and Custom instructions.
      {:else if inspected === 's1'}S1-mini accepts only English, uses a more formal style on Medium and may ignore Custom instructions.
      {:else}Models may ignore presets or Custom instructions.{/if}
    </p>
    {#if view.strength === 'custom'}
      <div class="bar">
        <label for="correction-custom">Custom instructions</label>
        {#each (['low', 'medium'] as const) as preset}
          <button type="button" id="seed-{preset}" disabled={view.saving || !view.presets}
            onclick={() => {
              if (view.presets) controller.edit('custom', view.presets[preset]);
              editor?.focus();
            }}>Start from {strengths[preset]}</button>
        {/each}
      </div>
      <textarea id="correction-custom" bind:this={editor} rows="4" spellcheck="false" autocomplete="off"
        disabled={view.saving} value={view.custom} aria-invalid={!!error} aria-describedby="custom-help custom-limit custom-error"
        oninput={e => controller.edit('custom', e.currentTarget.value)}></textarea>
      <p id="custom-help">Saved on this device. A hosted model receives these instructions with your final text, and with each draft if you allow Live. Leave out secrets.</p>
      <div>
        <p id="custom-limit" class:error={remaining !== null && remaining < 0}>
          {#if remaining !== null}
            Limit of {view.presets?.customCapacity} bytes. {Math.abs(remaining)} {Math.abs(remaining) === 1 ? 'byte' : 'bytes'} {remaining < 0 ? 'over the limit' : 'left'}.
            Some characters, including quotes and line breaks, count as multiple bytes.
          {/if}
        </p>
        <p id="custom-error" role="alert">{error ?? ''}</p>
      </div>
    {/if}
    {#if inspected === 'off'}
      <p>Off runs no instructions. Select a model to inspect its prompt.</p>
    {/if}
    {#if view.settings === 'failed'}
      <p role="alert">Language settings are unavailable.</p>
      <button type="button" onclick={() => ctx.refreshSettings?.()}>Retry language settings</button>
    {:else if view.settings === 'pending'}
      <p role="status">Checking language settings…</p>
    {:else if view.previewFailed}
      <p role="alert">Instructions preview unavailable.</p>
      <button type="button" id="retry-preview" onclick={controller.preview}>Retry preview</button>
    {:else if view.previewPending}
      <p role="status">Checking instructions…</p>
    {:else if preview && inspected !== 'off' && controller.ready() && (!view.confirmation || grant?.modelId === inspected)}
      <details bind:open={expanded}>
        <summary>{preview.eligible ? 'Exact instructions' : view.strength === 'custom' ? 'Custom (not sent)' : 'Preset (not sent)'} · {models[inspected].name} · {languages[preview.language]}{dirty ? ' · Draft' : ''}</summary>
        {#if preview.eligible}
          <p>System</p><pre>{preview.system}</pre>
          <p>{inspected === 's1' || inspected === 'onivo' ? 'Current group only'
            : timing === 'live' ? 'Full draft or final text' : 'Final text only'}</p><pre>{preview.userTemplate}</pre>
        {:else}
          <p>No instructions are sent with this language setting.</p>
          {#if view.strength !== 'custom'}<pre>{preview[view.strength]}</pre>{/if}
        {/if}
      </details>
      {#if !preview.eligible}<p>Echo skips {models[inspected].name} with these language settings.</p>{/if}
    {/if}
    {#if view.message}<p role="alert">{view.message}</p>{/if}
    {#if dirty || view.saving}
      <p role="status">
        {#if view.saving}Saving…
        {:else if view.saved && controller.ready()}Saved · {strengths[view.saved.strength]}. Save changes for future recordings across all models.
        {:else}Unsaved draft{/if}
      </p>
      {#if polish.state.status?.operationId}<p>Wait for setup or download to finish before saving.</p>{/if}
      {#if view.confirmation && grant?.active && preview}
        <CorrectionDisclosure id="confirm-transfer" model={grant.modelId} timing={grantTiming(grant)}
          instructions={{ strength: 'custom', custom: view.custom }} language={preview.language} />
        <div class="bar">
          <button type="button" bind:this={cancel} onclick={() => { heading.focus(); view.confirmation = null; }}>Keep editing</button>
          <button type="button" class="primary" id="confirm-strength" aria-describedby="confirm-transfer"
            disabled={!controller.canSave()} data-proof={proof} onclick={e => save(e.currentTarget, true)}>Allow and save Custom</button>
        </div>
      {:else}
        <div class="bar">
          <button id="save-strength" type="button" class="primary" disabled={!controller.canSave()}
            data-proof={proof} onclick={e => save(e.currentTarget)}>Save</button>
          <button id="cancel-strength" type="button" disabled={view.saving}
            onclick={() => { heading.focus(); controller.cancel(); }}>Cancel</button>
        </div>
      {/if}
    {/if}
  {/if}
</div>

<style>
  #correction-strength { display: grid; grid-template-columns: minmax(0, 1fr); gap: 6px; margin: 10px 4px 0; color: var(--echo-fg-2); font: var(--t-meta); text-shadow: var(--echo-field-halo); }
  .read-error { display: flex; gap: 10px; align-items: center; flex-wrap: wrap; }
  .read-error p { flex: 1 1 280px; }
  .bar button { scroll-margin: 6px; }
  .bar, .options, label { display: flex; align-items: center; flex-wrap: wrap; gap: 6px 10px; }
  #strength-label, label { color: var(--echo-fg); font: var(--t-label); }
  #correction-languages { margin-left: auto; }
  label { gap: 5px; min-height: 32px; cursor: pointer; }
  input { accent-color: var(--tone-record); margin: 0; }
  input:focus-visible, textarea:focus-visible, #strength-label:focus-visible { outline: 2px solid var(--tone-record); outline-offset: 2px; }
  textarea, pre { margin: 0; padding: 9px 12px; border-radius: var(--r-control); background: var(--correction-surface); color: var(--echo-fg); font: 13px/1.45 var(--font); text-shadow: none; }
  textarea { width: 100%; resize: vertical; border: 1px solid var(--echo-hairline); }
  pre { white-space: pre-wrap; overflow-wrap: anywhere; font-family: var(--mono); }
  details p { margin: 6px 0; }
  summary { cursor: pointer; color: var(--tone-record); padding: 5px 0; }
  p { margin: 0; }
  button { justify-self: start; }
  [role=alert], .error { color: var(--tone-error-text); }
</style>
