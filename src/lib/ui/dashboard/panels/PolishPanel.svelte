<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { getDashboardContext } from '../context';
  import DashboardCard from '../layout/DashboardCard.svelte';
  import PageHeader from '../layout/PageHeader.svelte';
  import { choice, estimate, groups, sampleFields } from './polish-catalog';
  import { megabytes, type LocalAction, type PolishController } from './polish-controller';

  let { polish }: { polish: PolishController } = $props();
  onMount(() => { void polish.refresh(); });
  const ctx = getDashboardContext();
  const view = $derived(polish.state);
  const model = $derived(choice(view.inspected));
  const locked = $derived(polish.locked());
  const busy = $derived(locked || !!view.pending);
  const summary = $derived(polish.summary());
  const selected = $derived(polish.selection());
  const status = $derived(view.status);
  const localId = $derived(polish.inspectedLocal());
  const row = $derived(localId ? status?.models[localId] : null);
  const storage = $derived(polish.storage());
  const error = $derived(polish.error());
  const damaged = $derived(error === 'invalid_files' || error === 'installation_changed');
  const canCancel = $derived(polish.eligible('cancel'));
  const activeName = $derived(status?.activeModelId ? choice(status.activeModelId).name : null);
  const key = $derived(polish.keyStatus());
  const keyLabels = {
    unknown: 'Checking Groq key status…', failed: 'Groq key status unavailable.',
    missing: 'No Groq key saved.', invalid: 'Groq key needs attention.', saved: 'Groq key saved.'
  };
  const failures = {
    check: 'Qwen unavailable. Check again.',
    useQwen: 'Couldn’t select Qwen. Try again.'
  };
  let page: HTMLDivElement;
  let detailPane: HTMLElement;
  let statusLine = $state<HTMLParagraphElement>();

  // Move focus before the browser disables or removes the focused control.
  $effect.pre(() => {
    const inspected = view.inspected;
    const disabled = polish.localBusy();
    const confirming = view.confirming;
    const sequence = status?.sequence;
    const failure = error;
    // WebKit retains the active element without matching :focus in a non-key window.
    const button = document.activeElement;
    if (!(button instanceof window.HTMLButtonElement) || !page?.isConnected || !page.contains(button)) return;
    const data = button.dataset;
    const action = data.action as LocalAction | undefined;
    if (action && (disabled || data.inspected !== inspected || data.proof !== polish.proof(action)
      || !polish.eligible(action) || (action === 'remove' && data.sequence !== String(sequence))
      || (!confirming && button.closest('.confirmation')))) statusLine?.focus();
    if (data.retry && (!failure || disabled)) statusLine?.focus();
  });

  async function focusSection(details: boolean) {
    const id = view.inspected;
    await tick();
    if (!page?.isConnected || id !== view.inspected) return;
    const target = page.querySelector<HTMLElement>(details ? '#polish-title' : '#polish-' + id);
    target?.focus({ preventScroll: true });
    target?.scrollIntoView({ block: details ? 'start' : 'nearest' });
  }

  async function confirmRemoval(button: HTMLButtonElement, confirm: boolean) {
    const id = localId;
    if (!id || button.dataset.inspected !== id) return;
    if (confirm) {
      if (!polish.requestRemoval(button.dataset)) return;
    } else {
      if (view.confirming?.id !== id || view.confirming.generation !== button.dataset.proof) return;
      view.confirming = null;
    }
    statusLine?.focus();
    await tick();
    if (!page?.isConnected || id !== localId || document.activeElement !== statusLine
      || !!view.confirming !== confirm || polish.localBusy()) return;
    page.querySelector<HTMLButtonElement>(confirm ? '#keep-' + id : '#remove-' + id)?.focus();
  }
</script>

<div class="polish-page" bind:this={page}>
  <PageHeader title="Polish">
    {#snippet actions()}
      <span class="session" role="status" aria-label="Polish session">{summary}</span>
    {/snippet}
  </PageHeader>
  <p class="intro">Polish can correct the final text once, after Replacements and before History and paste.</p>
  {#if polish.hostedAvailable}<p class="notice">Simulation only. No model downloads, API calls or charges.</p>{/if}
  {#if locked}<p class="notice" role="status">Finish dictation to change Polish settings. You can still browse models.</p>{/if}

  <div class="split">
    <section aria-label="Polish models">
      <DashboardCard padding="8px">
        {#each groups as group}
          {#if group.label}<h2 class="group">{group.label} · {group.ids.length}</h2>{/if}
          {#each group.ids as id (id)}
            {@const item = choice(id)}
            {@const inspected = id === view.inspected}
            {@const active = id === selected}
            <button class="row" type="button" id="polish-{id}" aria-pressed={inspected} aria-controls="polish-details"
              onclick={() => {
                if (!inspected) detailPane.scrollTop = 0;
                polish.inspect(id);
              }}>
              <span class="radio" class:active aria-hidden="true"></span>
              <span class="name">{item.name}<span class="detail">{item.detail}</span></span>
              {#if active}<span class="active-label">{(id === 'onivo' || id === 's1') && status?.activeModelId !== id ? 'Selected' : 'Active'}</span>
              {:else if item.later}<span class="later">Later</span>{/if}
            </button>
            {#if inspected}
              <button class="link stacked" type="button" onclick={() => focusSection(true)}>View details for {item.name} ↓</button>
            {/if}
          {/each}
        {/each}
      </DashboardCard>
    </section>

    <section bind:this={detailPane} id="polish-details" aria-labelledby="polish-title">
      <DashboardCard padding="var(--card-pad)">
        <div class="details">
          <div aria-live="polite" aria-atomic="true">
            <h2 id="polish-title" tabindex="-1">{model.name}</h2>
            <p>{model.detail}{view.inspected === selected && selected === 'qwen' ? ' · Active' : ''}</p>
          </div>
          <button class="link stacked" type="button" onclick={() => focusSection(false)}>↑ Back to model list</button>
          {#if view.inspected === 'off' || localId}
            <p role="status" aria-live="off" class="note" tabindex="-1" bind:this={statusLine}>Polish · {summary}</p>
          {/if}
          {#if view.inspected === 'off'}
            <p>Off stops correction and clears your selection. Echo starts with Polish off on each launch.</p>
            {#if error}
              <p class="error" role="alert">{polish.message()}</p>
              {@render retry()}
            {/if}
            {#if polish.eligible('off')}
              {#key status?.generation}{@render localButton('off', 'Turn off Polish')}{/key}
            {/if}
          {:else if model.pricing}
            <p>{model.pricing.provider} would receive the final text and instructions for correction and may charge for tokens. Polish sends no audio.</p>
          {/if}

          {#if model.later}
            <p class="note">Later · {model.later}</p>
          {:else if localId}
            {@render localSetup()}
          {:else if view.inspected === 'qwen'}
            {@render hostedSetup()}
          {/if}
          {#if selected === 'qwen' && (view.inspected === selected || view.inspected === 'off')}
            <button type="button" disabled={locked} onclick={polish.turnOffQwen}>Turn off Polish</button>
          {/if}

          <div class="cost">
            {#if model.pricing}
              {@const rates = model.pricing}
              {@const { amount, invalidFields } = estimate(view.sample, rates)}
              <div class="total">
                <h3>30-day sample</h3>
                {#if amount}<output aria-label="Estimated API fees">{amount}</output>{/if}
              </div>
              <p>Sample only, independent of History. Per dictation, include fixed instructions in input and all billable output.</p>
              <div class="fields">
                {#each sampleFields as [field, label]}
                  {@const invalid = invalidFields.includes(field)}
                  <label>{label}
                    <input type="text" inputmode="numeric" bind:value={view.sample[field]}
                      aria-invalid={invalid} aria-describedby={invalid ? 'sample-error' : undefined} />
                  </label>
                {/each}
              </div>
              {#if amount === null}
                <p id="sample-error" class="error" role="alert">Enter whole numbers of zero or more. Reduce large counts.</p>
              {/if}
              <p>{rates.provider} pricing · Dec 19, 2026{view.inspected === 'haiku' ? ' · Short prompts' : ''}<br />
                USD per 1M tokens · ${(rates.input / 100).toFixed(2)} in / ${(rates.output / 100).toFixed(2)} out</p>
            {:else}
              <div class="total"><h3>30-day API fees</h3><output>$0</output></div>
            {/if}
          </div>
        </div>
      </DashboardCard>
    </section>
  </div>
</div>

{#snippet retry()}
  <button type="button" data-retry="true" disabled={view.reading || !!view.localPending} onclick={e => {
    if (e.currentTarget === document.activeElement) statusLine?.focus();
    void polish.refresh();
  }}>
    {view.reading ? 'Checking…' : error === 'unreachable' ? 'Retry connection' : 'Recheck installation'}
  </button>
{/snippet}

{#snippet localButton(action: LocalAction, label: string)}
  <button type="button" class:primary={action === 'download' || action === 'use'} class:error={action === 'remove'}
    aria-describedby={action === 'remove' ? 'remove-question' : undefined}
    disabled={polish.localBusy()} data-action={action} data-inspected={view.inspected}
    data-proof={polish.proof(action)} data-sequence={status?.sequence}
    onclick={e => polish.localAction(action, e.currentTarget.dataset)}>{label}</button>
{/snippet}

{#snippet localSetup()}
  {#if localId === 's1'}
    <p>Echo corrects text only when the recording starts with an explicit English language hint. Automatic or other language settings skip correction.</p>
  {/if}
  {#if error === 'unreachable'}
    <p class="error" role="alert">{polish.message()}</p>
    {@render retry()}
  {:else if row?.state === 'unavailable' || error === 'unsupported_platform'}
    <p class="note">{polish.message()}</p>
  {:else if row && storage}
    {#if error}
      <p class="error" role="alert">{polish.message()}</p>
    {/if}
    {#if view.confirming}
      <p id="remove-question" role="alert">Remove {model.name} {row.installed ? '(' + storage.installed + ')' : 'partial download'}? Your original imports stay in place.</p>
    {:else if damaged}
      <p>If verification keeps failing, quit Echo and move the affected files aside for safekeeping before downloading again.</p>
    {:else if row.state === 'active'}
      <p>Stop keeps this model selected. Use restarts it. Turn off Polish to clear the selection.</p>
    {:else if row.state === 'verifying' || row.state === 'setting_up'}
      <progress aria-label="Verifying {model.name}"></progress>
    {:else if row.state === 'downloading' || (storage.resume && !status?.operationId)}
      <div class="progress">
        <progress aria-label="{model.name} download" value={row.downloadedBytes} max={row.totalBytes}></progress>
        <p>{(row.downloadedBytes / 1_000_000).toFixed(1)} / {megabytes(row.totalBytes)} · {Math.floor(100 * row.downloadedBytes / row.totalBytes)}%</p>
      </div>
      {#if row.state === 'downloading'}
        <p>Cancel keeps saved progress for Resume.</p>
      {:else if !storage.remaining}
        <p>Resume to verify the complete files offline.</p>
      {/if}
    {:else if row.state === 'installed' || (row.state === 'failed' && row.installed)}
      <p role="status">Verified · {storage.installed} on this Mac.
        {#if activeName}Stop {activeName} before switching.{:else}Choose Use to start correction.{/if}
      </p>
    {:else if row.state === 'missing' || row.state === 'failed'}
      <p>Echo includes the engine and verifies the files automatically. Choose Use separately to start offline correction.</p>
    {/if}
    {#if status?.operationModelId && status.operationModelId !== localId}
      <p>Wait for the current operation to finish before changing this model.</p>
    {/if}
    {#key canCancel ? status?.operationId : row.generation}
      {@render localActions()}
    {/key}
    <details>
      <summary>Storage and download sources</summary>
      <p>{model.name} takes about {storage.installed} installed, including its engine. Both models take about {storage.combined} together.</p>
      <p>Allow space for the remaining download plus a separate installation. Running the model temporarily needs another {storage.installed} for a private copy.</p>
      <p>Model files come from huggingface.co or us.aws.cdn.hf.co. Echo reuses a verified engine when possible. Otherwise it downloads the engine from github.com or release-assets.githubusercontent.com.</p>
      <p>Download hosts see your IP address and requested files. Audio and text stay on this device during correction.</p>
    </details>
  {/if}
{/snippet}

{#snippet localActions()}
  <div class="actions" class:confirmation={!!view.confirming}>
    {#if view.confirming}
      <button type="button" id="keep-{localId}" data-action="remove" data-inspected={localId}
        data-proof={view.confirming.generation} data-sequence={view.confirming.sequence}
        onclick={e => confirmRemoval(e.currentTarget, false)}>Cancel</button>
      {@render localButton('remove', 'Confirm removal')}
    {:else if canCancel}
      {@render localButton('cancel', 'Cancel')}
    {:else}
      {#if polish.eligible('download') && storage}
        {@render localButton('download', storage.label)}
      {:else if polish.eligible('use')}
        {@render localButton('use', 'Use ' + model.name)}
      {:else if polish.eligible('stop')}
        {@render localButton('stop', 'Stop')}
      {/if}
      {#if polish.eligible('off')}{@render localButton('off', 'Turn off Polish')}{/if}
      {#if polish.eligible('remove')}
        <button type="button" id="remove-{localId}" disabled={polish.localBusy()} data-action="remove"
          data-inspected={localId} data-proof={row?.generation} data-sequence={status?.sequence}
          onclick={e => confirmRemoval(e.currentTarget, true)}>Remove</button>
      {/if}
      {#if damaged || error === 'stale_generation' || error === 'invalid_request' || error === 'io_failed'}
        {@render retry()}
      {/if}
    {/if}
  </div>
{/snippet}

{#snippet hostedSetup()}
  <div class="key">
    <p role="status">{keyLabels[key]}</p>
    <button type="button" class="link" onclick={() => ctx.setActiveTab('providers')}>Open Transcription <span aria-hidden="true">→</span></button>
  </div>
  {#if !polish.hostedAvailable}
    <p class="note">The Groq preview is unavailable for Polish in this build. A saved key alone won’t enable Qwen.</p>
  {:else if key === 'saved'}
    {#if view.failure === 'check' || view.failure === 'useQwen'}
      <p class="error" role="alert">{failures[view.failure]}</p>
    {/if}
    {#if view.ready === null}
      <button type="button" disabled={busy} onclick={() => polish.hostedAction('check')}>
        {view.pending === 'check' ? 'Checking…' : 'Check Qwen availability'}
      </button>
    {:else if view.qwenConsent === null}
      <p role="status">Qwen is ready. Allow text processing before selecting it.</p>
      <button type="button" disabled={busy} onclick={polish.consent}>Allow Groq to process text with Qwen 3.8 27B</button>
    {/if}
    {#if view.qwenConsent !== null}
      <div class="actions">
        {#if view.ready !== null && selected !== 'qwen' && !status?.selectedModelId}
          <button type="button" class="primary" disabled={busy} onclick={() => polish.hostedAction('useQwen')}>
            {view.pending === 'useQwen' ? 'Selecting…' : 'Use Qwen'}
          </button>
        {/if}
        <button type="button" disabled={locked} onclick={polish.revoke}>Revoke consent</button>
      </div>
    {/if}
  {/if}
{/snippet}

<style>
  .session { padding-bottom: 3px; color: var(--tone-record); font: var(--t-label); font-variant-numeric: tabular-nums; }
  .polish-page { display: flex; flex-direction: column; flex: 1; min-height: 0; container-type: inline-size; min-width: 0; overflow-wrap: anywhere; }
  .split { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: var(--card-gap); margin-top: var(--card-gap); }
  section { min-width: 0; }
  h2, h3, p { margin: 0; }
  p, label, .detail, .active-label { color: var(--echo-fg-2); font: var(--t-meta); }
  .intro, .notice { padding: 0 4px; text-shadow: var(--echo-field-halo); }
  .notice { color: var(--tone-handsfree); margin-top: 6px; }
  button { min-height: 34px; padding: 6px 14px; border: 0; border-radius: var(--r-bar); background: var(--echo-fill-1); box-shadow: inset 0 0 0 1px var(--echo-hairline); color: var(--echo-fg); font: 500 13px/1.35 var(--font); cursor: pointer; overflow-wrap: anywhere; }
  button:enabled:hover { background: var(--echo-fill-2); }
  button:disabled { opacity: .55; cursor: not-allowed; }
  .primary { background: var(--echo-light); color: var(--echo-ink-on-light); }
  .primary:enabled:hover { background: var(--tone-record); }
  .link { padding: 4px; color: var(--tone-record); background: transparent; box-shadow: none; border-radius: var(--r-control); }
  .stacked { display: none; }
  .row { display: grid; grid-template-columns: 14px minmax(0, 1fr) auto; align-items: center; gap: 10px; width: 100%; padding: 7px 10px; background: transparent; border-radius: var(--r-control); box-shadow: none; text-align: left; font: var(--t-label); }
  .row[aria-pressed="true"], .row[aria-pressed="true"]:hover { background: rgba(var(--lit-tone), .09); box-shadow: inset 0 0 0 1px rgba(var(--lit-tone), .26); }
  .radio { width: 14px; height: 14px; border-radius: 50%; border: 1px solid var(--echo-fg-3); }
  .radio.active { border-color: var(--tone-record); background: var(--tone-record); background-clip: content-box; padding: 2px; }
  .active-label { color: var(--tone-record); }
  .detail { display: block; margin-top: 1px; }
  .later { border-radius: var(--r-bar); padding: 3px 8px; font: 500 11.5px/1.4 var(--font); color: var(--echo-fg-2); background: var(--echo-fill-2); }
  .group { border-top: 1px solid var(--echo-divider); margin: 5px 10px 0; padding: 9px 2px 4px; font: var(--t-caps); letter-spacing: .08em; text-transform: uppercase; color: var(--echo-fg-2); }
  .details, .cost { display: grid; grid-template-columns: minmax(0, 1fr); gap: 12px; }
  #polish-title { font: 600 19px/1.3 var(--font); letter-spacing: -.025em; margin-bottom: 4px; scroll-margin-top: 24px; }
  #polish-title:focus-visible, .note:focus-visible { outline: 2px solid var(--tone-record); outline-offset: 2px; }
  details { color: var(--echo-fg-2); font: var(--t-meta); }
  summary { cursor: pointer; color: var(--tone-record); padding: 7px 0; }
  details p { margin: 8px 0; }
  .progress { font-variant-numeric: tabular-nums; }
  .note { color: var(--echo-fg); }
  .error { color: var(--tone-error-text); }
  .actions, .total, .key { display: flex; align-items: center; flex-wrap: wrap; gap: 8px; }
  .actions:empty { display: none; }
  .total, .key { justify-content: space-between; }
  progress { display: block; margin: 6px 0; width: 100%; height: 8px; accent-color: var(--tone-record); }
  .cost { border-top: 1px solid var(--echo-divider); padding-top: 14px; gap: 9px; }
  h3 { font: var(--t-label); }
  output { font: 600 19px/1.3 var(--font); color: var(--tone-record); font-variant-numeric: tabular-nums; }
  .fields { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 8px; align-items: end; }
  input { display: block; width: 100%; min-width: 0; margin-top: 4px; padding: 8px 10px; border: 0; border-radius: var(--r-control); background: var(--echo-well); box-shadow: inset 0 0 0 1px var(--echo-hairline); font: var(--t-label); color: var(--echo-fg); font-variant-numeric: tabular-nums; }
  @container (min-width: 640px) {
    .split { min-height: 150px; grid-template-rows: minmax(0, 1fr); }
    section { overflow-y: auto; scrollbar-width: thin; scroll-padding: 6px; }
  }
  @container (max-width: 639px) {
    .split { grid-template-columns: minmax(0, 1fr); }
    .stacked { display: block; }
  }
  @container (max-width: 315px) {
    .fields { grid-template-columns: minmax(0, 1fr); }
    .row { padding: 9px 6px; gap: 6px; }
  }
</style>
