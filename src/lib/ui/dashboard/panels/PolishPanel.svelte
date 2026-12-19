<script lang="ts">
  import { tick } from 'svelte';
  import { getDashboardContext } from '../context';
  import DashboardCard from '../layout/DashboardCard.svelte';
  import PageHeader from '../layout/PageHeader.svelte';
  import { choice, estimate, groups, sampleFields } from './polish-catalog';
  import type { PolishController } from './polish-controller';

  let { polish, back }: { polish: PolishController; back: () => void } = $props();
  const ctx = getDashboardContext();
  const view = $derived(polish.state);
  const model = $derived(choice(view.inspected));
  const locked = $derived(polish.locked());
  const busy = $derived(locked || !!view.pending);
  const key = $derived(polish.keyStatus());
  const keyLabels = {
    unknown: 'Checking Groq key status…', failed: 'Groq key status unavailable.',
    missing: 'No Groq key saved.', invalid: 'Groq key needs attention.', saved: 'Groq key saved.'
  };
  const failures = {
    install: 'Installation failed. Try installing again.', verify: 'Verification failed. Retry or remove the file.',
    useLocal: 'ONIVO couldn’t start. Try again.', stop: 'Couldn’t stop ONIVO. Try again.',
    remove: 'Couldn’t remove ONIVO. Try again.', check: 'Qwen unavailable. Check again.',
    useQwen: 'Couldn’t select Qwen. Try again.'
  };
  let page: HTMLDivElement;

  async function focusSection(details: boolean) {
    const id = view.inspected;
    await tick();
    if (!page?.isConnected || id !== view.inspected) return;
    const target = page.querySelector<HTMLElement>(details ? '#polish-title' : '#polish-' + id);
    target?.focus({ preventScroll: true });
    target?.scrollIntoView({ block: details ? 'start' : 'nearest' });
  }

  async function openProviders() {
    ctx.setActiveTab('providers');
    await tick();
    const heading = document.querySelector<HTMLElement>('.providers-page h1');
    if (heading?.isConnected) heading.focus();
  }
</script>

<div class="polish-page" bind:this={page}>
  <PageHeader title="Polish">
    {#snippet actions()}
      <button type="button" class="link" onclick={back}><span aria-hidden="true">‹</span> Back to Settings</button>
    {/snippet}
  </PageHeader>
  <p class="intro">Polish would correct the final text once, after Replacements. Speech settings stay the same.</p>
  {#if polish.simulated}<p class="notice">Simulation only. No model downloads, API calls or charges.</p>{/if}
  {#if locked}<p class="notice" role="status">Finish dictation to change Polish settings. You can still browse models.</p>{/if}

  <div class="split">
    <section aria-label="Polish models">
      <DashboardCard padding="8px">
        {#each groups as group}
          {#if group.label}<h2 class="group">{group.label} · {group.ids.length}</h2>{/if}
          {#each group.ids as id (id)}
            {@const item = choice(id)}
            {@const inspected = id === view.inspected}
            {@const active = id === view.active}
            <button class="row" type="button" id="polish-{id}" aria-pressed={inspected} aria-controls="polish-details"
              onclick={() => polish.inspect(id)}>
              <span class="radio" class:active aria-hidden="true"></span>
              <span class="name">{item.name}<span class="detail">{item.detail}</span></span>
              {#if active}<span class="active-label">Active</span>
              {:else if item.later}<span class="later">Later</span>{/if}
            </button>
            {#if inspected}
              <button class="link stacked" type="button" onclick={() => focusSection(true)}>View details for {item.name} ↓</button>
            {/if}
          {/each}
        {/each}
      </DashboardCard>
    </section>

    <section id="polish-details" aria-labelledby="polish-title">
      <DashboardCard padding="var(--card-pad)">
        <div class="details">
          <div aria-live="polite" aria-atomic="true">
            <h2 id="polish-title" tabindex="-1">{model.name}</h2>
            <p>{model.detail}{view.inspected === view.active ? ' · Active' : ''}</p>
          </div>
          <button class="link stacked" type="button" onclick={() => focusSection(false)}>↑ Back to model list</button>
          {#if view.inspected === 'off'}
            <p>With Polish off, your text goes straight from Replacements to delivery. Polish sends nothing to a provider.</p>
            {#if !polish.simulated}<p>Explore the models and compare costs. Correction is unavailable in this build.</p>{/if}
          {:else if model.pricing}
            <p>{model.pricing.provider} would receive the final text and instructions for correction and may charge for tokens. Polish sends no audio.</p>
          {:else}
            <p>Correction would run on this device. Polish sends no text or audio to a provider.</p>
          {/if}

          {#if model.later}
            <p class="note">Later · {model.later}</p>
          {:else if view.inspected === 'onivo'}
            {@render localSetup()}
          {:else if view.inspected === 'qwen'}
            {@render hostedSetup()}
          {/if}
          {#if view.active !== 'off' && (view.inspected === view.active || view.inspected === 'off')}
            <button type="button" disabled={locked} onclick={polish.turnOff}>Turn off Polish</button>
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

{#snippet localSetup()}
  {#if !polish.localAvailable}
    <p class="note">The ONIVO engine is unavailable in this build. Installation and verification require the engine.</p>
  {:else}
    <div role="status">
      {#if view.pending === 'install'}
        <p>Installing · {view.progress}%</p>
        <progress aria-label="Installing ONIVO" max="100" value={view.progress}></progress>
      {:else if view.pending === 'verify'}<p>Verifying file…</p>
      {:else if view.pending === 'remove'}<p>Removing file…</p>
      {:else if view.pending === 'useLocal'}<p>Starting ONIVO…</p>
      {:else if view.pending === 'stop'}<p>Stopping ONIVO…</p>
      {:else if view.file === 'missing'}<p>Install and verify the file before choosing ONIVO.</p>
      {:else if view.file === 'unverified'}<p>File installed. Verify it before use.</p>
      {:else}<p>Verified · {view.resident ? 'In memory' : 'Stopped'}</p>{/if}
    </div>
    {#if view.failure && view.failure !== 'check' && view.failure !== 'useQwen'}
      <p class="error" role="alert">{failures[view.failure]}</p>
    {/if}
    {#if view.resident}<p>Stop frees memory and keeps the installed file and selection.</p>{/if}
    {#if view.confirming}<p role="alert">Remove the 529 MB ONIVO file from this device?</p>{/if}
    <div class="actions">
      {#if view.confirming}
        <button type="button" onclick={polish.cancel}>Cancel</button>
        <button type="button" class="error" onclick={polish.remove}>Confirm removal</button>
      {:else if view.pending === 'install' || view.pending === 'verify'}
        <button type="button" disabled={locked} onclick={polish.cancel}>Cancel</button>
      {:else if view.file === 'missing'}
        <button type="button" class="primary" disabled={busy} onclick={() => polish.localAction('install')}>Install 529 MB</button>
      {:else}
        {#if view.file === 'unverified'}
          <button type="button" class="primary" disabled={busy} onclick={() => polish.localAction('verify')}>Verify file</button>
        {:else if view.active !== 'onivo'}
          <button type="button" class="primary" disabled={busy} onclick={() => polish.localAction('useLocal')}>Use ONIVO</button>
        {/if}
        {#if view.resident}
          <button type="button" disabled={busy} onclick={() => polish.localAction('stop')}>Stop</button>
        {:else if view.active !== 'onivo'}
          <button type="button" disabled={busy} onclick={polish.remove}>Remove</button>
        {/if}
      {/if}
    </div>
  {/if}
{/snippet}

{#snippet hostedSetup()}
  <div class="key">
    <p role="status">{keyLabels[key]}</p>
    <button type="button" class="link" onclick={openProviders}>Open Providers →</button>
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
    {:else}
      <div class="actions">
        {#if view.active !== 'qwen'}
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
  .polish-page { container-type: inline-size; min-width: 0; overflow-wrap: anywhere; }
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
  .row { display: grid; grid-template-columns: 14px minmax(0, 1fr) auto; align-items: center; gap: 10px; width: 100%; padding: 10px 12px; background: transparent; border-radius: var(--r-control); box-shadow: none; text-align: left; font: var(--t-label); }
  .row[aria-pressed="true"], .row[aria-pressed="true"]:hover { background: rgba(var(--lit-tone), .09); box-shadow: inset 0 0 0 1px rgba(var(--lit-tone), .26); }
  .radio { width: 14px; height: 14px; border-radius: 50%; border: 1px solid var(--echo-fg-3); }
  .radio.active { border-color: var(--tone-record); background: var(--tone-record); background-clip: content-box; padding: 2px; }
  .active-label { color: var(--tone-record); }
  .detail { display: block; margin-top: 1px; }
  .later { border-radius: var(--r-bar); padding: 3px 8px; font: 500 11.5px/1.4 var(--font); color: var(--echo-fg-2); background: var(--echo-fill-2); }
  .group { border-top: 1px solid var(--echo-divider); margin: 5px 10px 0; padding: 12px 2px 5px; font: var(--t-caps); letter-spacing: .08em; text-transform: uppercase; color: var(--echo-fg-2); }
  .details, .cost { display: grid; grid-template-columns: minmax(0, 1fr); gap: 12px; }
  #polish-title { font: 600 19px/1.3 var(--font); letter-spacing: -.025em; margin-bottom: 4px; scroll-margin-top: 24px; }
  #polish-title:focus-visible { outline: 2px solid var(--tone-record); outline-offset: 2px; }
  .note { color: var(--echo-fg); }
  .error { color: var(--tone-error-text); }
  .actions, .total, .key { display: flex; align-items: center; flex-wrap: wrap; gap: 8px; }
  .actions:empty { display: none; }
  .total, .key { justify-content: space-between; }
  progress { width: 100%; height: 8px; accent-color: var(--tone-record); }
  .cost { border-top: 1px solid var(--echo-divider); padding-top: 14px; gap: 9px; }
  h3 { font: var(--t-label); }
  output { font: 600 19px/1.3 var(--font); color: var(--tone-record); font-variant-numeric: tabular-nums; }
  .fields { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 8px; align-items: end; }
  input { display: block; width: 100%; min-width: 0; margin-top: 4px; padding: 8px 10px; border: 0; border-radius: var(--r-control); background: var(--echo-well); box-shadow: inset 0 0 0 1px var(--echo-hairline); font: var(--t-label); color: var(--echo-fg); font-variant-numeric: tabular-nums; }
  @container (max-width: 639px) {
    .split { grid-template-columns: minmax(0, 1fr); }
    .stacked { display: block; }
  }
  @container (max-width: 315px) {
    .fields { grid-template-columns: minmax(0, 1fr); }
    .row { padding: 9px 6px; gap: 6px; }
  }
</style>
