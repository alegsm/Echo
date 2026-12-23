<script lang="ts">
  import { getDashboardContext } from '../context.js';
  import { createTranscriptionController, type TranscriptionState } from './transcription-controller';
  import { promptLine, watchPhrasebookFit, type PhrasebookFitState } from './phrasebook-fit';
  import DashboardCard from '../layout/DashboardCard.svelte';

  const ctx = getDashboardContext();
  const viewState = $state<TranscriptionState>({ promptDraft: undefined, savingPrompt: false, promptError: null });
  const { currentPrompt, editPrompt, savePrompt } = createTranscriptionController(ctx, viewState);
  const fitState = $state<PhrasebookFitState>({});
  $effect(watchPhrasebookFit(ctx, fitState));
  const cut = $derived(promptLine(fitState.fit));
  const describedBy = $derived(`prompt-help${cut ? ' prompt-fit' : ''}${viewState.promptError ? ' prompt-error' : ''}`);
</script>

<section aria-labelledby="settings-transcription">
  <DashboardCard padding="var(--card-pad)">
    <div class="card-head"><h2 id="settings-transcription" tabindex="-1">Transcription</h2></div>
    <button class="providers-entry" type="button" onclick={() => ctx.setActiveTab('providers')}>Manage models and API keys <span aria-hidden="true">→</span></button>
    <h3>Hosted</h3>
    <div class="prompt-row">
      <div><label for="transcription-prompt">Custom prompt</label><p id="prompt-help">Style or context sent to Groq or OpenAI for Hosted recordings.</p><p id="prompt-fit" role="status">{cut}</p></div>
      <textarea id="transcription-prompt" rows="3" value={currentPrompt()} readonly={viewState.savingPrompt} aria-busy={viewState.savingPrompt} aria-invalid={!!viewState.promptError} aria-describedby={describedBy} oninput={editPrompt} onblur={savePrompt}></textarea>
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
  .prompt-row { display: grid; gap: 10px; padding-top: 12px; border-top: 1px solid var(--echo-divider); }
  label { font: var(--t-label); color: var(--echo-fg); }
  p { margin: 3px 0 0; font: var(--t-meta); color: var(--echo-fg-3); }
  [role=status] { color: var(--echo-fg-2); }
  [role=status]:empty { margin: 0; }
  textarea { box-sizing: border-box; min-width: 0; border: 0; border-radius: var(--r-control); background: var(--echo-well); box-shadow: inset 0 0 0 1px var(--echo-hairline); color: var(--echo-fg); font: var(--t-body); transition: box-shadow var(--fast) ease; }
  textarea { width: 100%; padding: 11px 14px; line-height: 1.5; resize: vertical; }
  .error { color: var(--tone-error-text); overflow-wrap: anywhere; }
</style>
