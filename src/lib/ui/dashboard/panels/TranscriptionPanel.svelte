<script lang="ts">
  import { tick } from 'svelte';
  import { getDashboardContext } from '../context.js';
  import { createTranscriptionController, type TranscriptionState } from './transcription-controller';
  import DashboardCard from '../layout/DashboardCard.svelte';

  let { activePolish, openPolish }: { activePolish: string; openPolish: () => void } = $props();
  const ctx = getDashboardContext();
  async function openProviders() {
    ctx.setActiveTab('providers');
    await tick();
    if (document.activeElement === document.body) document.querySelector<HTMLElement>('.providers-page h1')?.focus();
  }
  const languages = [
    ['en', 'English'], ['es', 'Spanish'], ['pt', 'Portuguese'], ['fr', 'French'],
    ['de', 'German'], ['it', 'Italian'], ['nl', 'Dutch'], ['ja', 'Japanese'],
    ['ko', 'Korean'], ['zh', 'Chinese']
  ];
  let savedLanguage = $derived(ctx.settings().language ?? '');
  let unlistedLanguage = $derived(savedLanguage && !languages.some(([code]) => code === savedLanguage));
  const viewState = $state<TranscriptionState>({ promptDraft: undefined, savingLanguage: false, savingPrompt: false, languageError: null, promptError: null });
  const { currentPrompt, saveLanguage, editPrompt, savePrompt } = createTranscriptionController(ctx, viewState);
</script>

<section aria-labelledby="settings-transcription">
  <DashboardCard padding="var(--card-pad)">
    <div class="card-head"><h2 id="settings-transcription" tabindex="-1">Transcription</h2></div>
    <button class="providers-entry" type="button" onclick={openProviders}>Manage models and API keys <span aria-hidden="true">→</span></button>
    <button class="polish-entry" id="settings-polish" type="button" onclick={openPolish}>
      <span>Polish</span><span>{activePolish} <span aria-hidden="true">→</span></span>
    </button>
    <h3>Hosted</h3>
    <div class="language-row">
      <div><label for="transcription-language">Language</label><p id="language-help">Auto-detect identifies the spoken language; a fixed language is faster and steadier for short dictations.</p></div>
      <select id="transcription-language" class="language-picker" value={savedLanguage} disabled={viewState.savingLanguage} aria-invalid={!!viewState.languageError} aria-describedby={viewState.languageError ? 'language-help language-error' : 'language-help'} onchange={saveLanguage}>
        <option value="">Auto-detect</option>
        {#each languages as [code, name]}<option value={code}>{name}</option>{/each}
        {#if unlistedLanguage}<option value={savedLanguage}>{savedLanguage}</option>{/if}
      </select>
    </div>
    {#if viewState.languageError}<p class="error" id="language-error" role="alert">{viewState.languageError}</p>{/if}
    <div class="prompt-row">
      <div><label for="transcription-prompt">Custom prompt</label><p id="prompt-help">Style or context sent to Groq or OpenAI for Hosted recordings.</p></div>
      <textarea id="transcription-prompt" rows="3" value={currentPrompt()} readonly={viewState.savingPrompt} aria-busy={viewState.savingPrompt} aria-invalid={!!viewState.promptError} aria-describedby={viewState.promptError ? 'prompt-help prompt-error' : 'prompt-help'} oninput={editPrompt} onblur={savePrompt}></textarea>
      {#if viewState.promptError}<p class="error" id="prompt-error" role="alert">{viewState.promptError}</p>{/if}
    </div>
  </DashboardCard>
</section>

<style>
  section { grid-column: 1 / -1; min-width: 0; }
  .card-head { display: flex; align-items: center; min-height: 28px; margin-bottom: 8px; }
  h2 { margin: 0; font: var(--t-caps); letter-spacing: 0.08em; text-transform: uppercase; color: var(--echo-fg-3); }
  h3 { margin: 16px 0 0; padding-top: 16px; border-top: 1px solid var(--echo-divider); font: var(--t-label); font-weight: 600; }
  .providers-entry { align-self: flex-start; padding: 8px 0; border: 0; background: transparent; color: var(--tone-record); font: var(--t-label); cursor: pointer; }
  .polish-entry { display: flex; align-items: center; justify-content: space-between; gap: 8px; margin-top: 8px; padding: 12px 0 0; background: transparent; border: 0; border-top: 1px solid var(--echo-divider); color: var(--echo-fg); cursor: pointer; font: var(--t-label); text-align: left; }
  .polish-entry > span:last-child { color: var(--tone-record); }
  .language-row { display: grid; grid-template-columns: minmax(0, 1fr) auto; gap: 18px; align-items: center; padding: 12px 0; }
  .prompt-row { display: grid; gap: 10px; padding-top: 12px; border-top: 1px solid var(--echo-divider); }
  label { font: var(--t-label); color: var(--echo-fg); }
  p { margin: 3px 0 0; font: var(--t-meta); color: var(--echo-fg-3); }
  textarea { box-sizing: border-box; min-width: 0; border: 0; border-radius: var(--r-control); background: var(--echo-well); box-shadow: inset 0 0 0 1px var(--echo-hairline); color: var(--echo-fg); font: var(--t-body); transition: box-shadow var(--fast) ease; }
  textarea { width: 100%; padding: 11px 14px; line-height: 1.5; resize: vertical; }
  .error { color: var(--tone-error-text); overflow-wrap: anywhere; }
  @media (max-width: 520px) { .language-row { grid-template-columns: minmax(0, 1fr); gap: 10px; } }
</style>
