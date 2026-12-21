<script lang="ts">
  import type { HostedModelId, PolishPreferences, PromptPreview } from '#lib/runtime/desktop/polish-client.ts';
  import type { KeySource } from '#lib/runtime/desktop/polish-credentials-client.ts';
  import { models, hostedProviders, providers } from './polish-catalog';
  import { languages, strengths } from './correction-controller';

  let { id, model, source, instructions, language }: {
    id: string;
    model: HostedModelId;
    source: KeySource;
    instructions: Pick<PolishPreferences, 'strength' | 'custom'>;
    language: PromptPreview['language'];
  } = $props();
</script>

<div {id}>
  <p>{providers[hostedProviders[model]]} · {models[model].name} · {source === 'dedicated' ? 'AI Correction' : 'Transcription'} key</p>
  <p>For this session, {providers[hostedProviders[model]]} receives final text after Replacements, even after local transcription,
    with {strengths[instructions.strength]} instructions and the recording language ({languages[language]}).
    {#if language === 'bilingual'}Dynamic instructions identify your English and Spanish favorites.{/if}
    AI Correction sends no audio or previews. The provider may charge for tokens.</p>
  {#if language === 'unsupported'}<p>Echo skips correction until you choose supported languages.</p>{/if}
  {#if instructions.strength === 'custom'}
    <p>Custom instructions sent with each request</p>
    <pre>{instructions.custom}</pre>
  {/if}
</div>

<style>
  div {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 6px;
    min-width: 0;
    padding: 9px 12px;
    border-radius: var(--r-control);
    background: var(--correction-surface);
    font: var(--t-meta);
    color: var(--echo-fg-2);
    text-shadow: none;
    overflow-wrap: anywhere;
  }
  p { margin: 0; }
  p:first-child { color: var(--echo-fg); font: var(--t-label); }
  pre { margin: 0; white-space: pre-wrap; overflow-wrap: anywhere; font: inherit; color: var(--echo-fg); }
</style>
