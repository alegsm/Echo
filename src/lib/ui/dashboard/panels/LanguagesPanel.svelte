<script lang="ts">
  import { onDestroy, tick } from 'svelte';
  import { languageNames } from '#lib/core/settings.ts';
  import { getDashboardContext } from '../context.js';
  import DashboardCard from '../layout/DashboardCard.svelte';
  import { createLanguagesController, languages, polishGuide, recognitionGuide, unlisted, type LanguagesState } from './languages-controller';

  const ctx = getDashboardContext();
  const view = $state<LanguagesState>({ saving: false });
  const actions = createLanguagesController(ctx, view);
  onDestroy(actions.dispose);
  const settings = $derived(ctx.settings());
  const favorites = $derived(settings.favoriteLanguages);
  const available = $derived(languages.filter(id => !favorites.includes(id)));
  const legacy = $derived(unlisted(settings));
  const staging = $derived(actions.staging());
  const mode = $derived(staging ? 'fixed' : settings.languageMode);
  const minimum = $derived(mode === 'dynamic' && favorites.length === 2);
  const help = $derived('mode-help favorite-help route-help polish-help' + (view.error ? ' language-error' : ''));
  let modeField: HTMLSelectElement;
  let fixedField = $state<HTMLSelectElement>();
  let mainField = $state<HTMLSelectElement>();
  let picker: HTMLSelectElement;

  async function restore(trigger: HTMLElement, pending?: Promise<void>) {
    await pending;
    await tick();
    if (!modeField?.isConnected) return;
    // Reset native selection even if a rejected write left the projection unchanged.
    modeField.value = mode;
    if (fixedField) fixedField.value = settings.language ?? '';
    if (mainField) mainField.value = favorites[0];
    picker.value = '';
    if (document.activeElement !== document.body && document.activeElement !== trigger) return;
    if (staging) fixedField?.focus();
    else if (trigger.id === 'transcription-language') (fixedField ?? modeField).focus();
    else if (trigger.id === 'main-language') (mainField ?? modeField).focus();
    else if (trigger === modeField || trigger.id === 'cancel-fixed' || picker.disabled) modeField.focus();
    else picker.focus();
  }
</script>

<section aria-labelledby="settings-languages">
  <DashboardCard padding="var(--card-pad)">
    <header>
      <h2 id="settings-languages" tabindex="-1">Languages</h2>
      <span role="status">{view.saving ? 'Saving…' : view.saved ? 'Languages saved' : ''}</span>
    </header>
    <div class="choices">
      <div>
        <label for="language-mode">Mode</label>
        <select class="language-picker" id="language-mode" bind:this={modeField} value={mode}
          disabled={view.saving} aria-describedby={help} aria-invalid={!!view.error}
          onchange={e => restore(e.currentTarget, actions.chooseMode(e.currentTarget.value))}>
          <option value="automatic">Automatic</option>
          <option value="dynamic" disabled={favorites.length < 2}>Dynamic</option>
          <option value="fixed">Fixed</option>
        </select>
      </div>
      {#if mode === 'fixed'}
        <div>
          <label for="transcription-language">Fixed language</label>
          <select class="language-picker" id="transcription-language" bind:this={fixedField} value={settings.language ?? ''}
            disabled={view.saving} aria-describedby={help} aria-invalid={!!view.error}
            onchange={e => restore(e.currentTarget, actions.chooseFixed(e.currentTarget.value))}>
            {#if staging}<option value="" disabled>Choose a language</option>{/if}
            {#each languages as code}<option value={code}>{languageNames[code]}</option>{/each}
            {#if legacy}<option value={legacy}>{legacy}</option>{/if}
          </select>
        </div>
        {#if staging}
          <button id="cancel-fixed" type="button" disabled={view.saving} onclick={e => { actions.cancel(); void restore(e.currentTarget); }}>Cancel</button>
        {/if}
      {:else if mode === 'dynamic'}
        <div>
          <label for="main-language">Main language</label>
          <select class="language-picker" id="main-language" bind:this={mainField} value={favorites[0]}
            disabled={view.saving} aria-describedby={help} aria-invalid={!!view.error}
            onchange={e => restore(e.currentTarget, actions.makeMain(e.currentTarget.value))}>
            {#each favorites as id (id)}<option value={id}>{languageNames[id]}</option>{/each}
          </select>
        </div>
      {/if}
    </div>
    <p id="mode-help">Automatic detects speech. Fixed gives one hint. Dynamic lets you switch mid-sentence. Changes start with the next recording.</p>
    <div class="favorite-row">
      <div>
        <label for="favorite-language">Favorite languages</label>
        <p id="favorite-help">
          {#if staging}Choose a Fixed language or cancel to edit favorites.
          {:else if minimum}Add another favorite or leave Dynamic before removing one.
          {:else}Add at least two for Dynamic. Other modes ignore favorites.{/if}
        </p>
      </div>
      <select class="language-picker" id="favorite-language" bind:this={picker} value=""
        disabled={view.saving || staging || !available.length} aria-describedby={help} aria-invalid={!!view.error}
        onchange={e => restore(e.currentTarget, actions.add(e.currentTarget.value))}>
        <option value="" disabled>{available.length ? 'Add language' : 'All added'}</option>
        {#each available as id}<option value={id}>{languageNames[id]}</option>{/each}
      </select>
    </div>
    {#if favorites.length}
      <ul aria-label="Favorite languages">
        {#each favorites as id (id)}
          <li><button type="button" aria-label="Remove {languageNames[id]}" aria-describedby="favorite-help"
            disabled={view.saving || staging || minimum} onclick={e => restore(e.currentTarget, actions.remove(id))}>
            {languageNames[id]} <span aria-hidden="true">×</span>
          </button></li>
        {/each}
      </ul>
    {/if}
    {#if view.error}<p role="alert" id="language-error">{view.error}</p>{/if}
    <footer>
      <p id="route-help">{recognitionGuide(settings)} <button type="button" onclick={() => ctx.setActiveTab('providers')}>Open Transcription →</button></p>
      <p id="polish-help">{polishGuide(settings)}
        {#if settings.languageMode !== 'dynamic'}Dynamic AI Correction requires just English and Spanish.{/if}
      </p>
    </footer>
  </DashboardCard>
</section>

<style>
  section { grid-column: 1 / -1; min-width: 0; }
  header, .choices, .favorite-row, ul { display: flex; align-items: center; flex-wrap: wrap; gap: 8px 12px; }
  header, .favorite-row { justify-content: space-between; }
  header { min-height: 24px; color: var(--echo-fg-2); font: var(--t-meta); margin-bottom: 8px; }
  h2:focus-visible { outline: 2px solid var(--tone-record); outline-offset: 2px; }
  h2 { margin: 0; font: var(--t-caps); letter-spacing: .08em; text-transform: uppercase; }
  .choices { align-items: flex-end; }
  .choices > div { flex: 1 1 156px; min-width: 0; }
  .choices select { margin-top: 6px; width: 100%; }
  .favorite-row { margin-top: 14px; }
  .favorite-row > div { flex: 1 1 190px; }
  label { color: var(--echo-fg); font: var(--t-label); }
  p { margin: 5px 0 0; font: var(--t-meta); color: var(--echo-fg-2); overflow-wrap: anywhere; }
  ul { padding: 0; margin: 10px 0 0; list-style: none; gap: 6px; }
  button { padding: 0; border: 0; background: transparent; color: var(--tone-record); font: var(--t-meta); cursor: pointer; }
  #cancel-fixed { min-height: 38px; }
  li button { min-height: 32px; padding: 5px 10px; border-radius: var(--r-control); background: var(--echo-fill-2); color: var(--echo-fg); }
  li button span { margin-left: 6px; color: var(--echo-fg-2); }
  li button:enabled:hover { background: var(--echo-fill-3); }
  li button:disabled { cursor: default; }
  li button:disabled span { opacity: .45; }
  footer { margin-top: 14px; padding-top: 7px; border-top: 1px solid var(--echo-divider); }
  footer button { min-height: 24px; }
  [role=alert] { color: var(--tone-error-text); }
</style>
