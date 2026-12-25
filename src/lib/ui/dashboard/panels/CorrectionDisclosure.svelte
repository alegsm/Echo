<script lang="ts">
  import type { HostedModelId, PolishPreferences, PromptPreview } from '#lib/runtime/desktop/polish-client.ts';
  import { companyName } from '#lib/core/settings.ts';
  import { models, hostedProviders } from './polish-catalog';
  import { languages, strengths } from './correction-controller';

  let { id, model, instructions, language }: {
    id: string;
    model: HostedModelId;
    instructions: Pick<PolishPreferences, 'strength' | 'custom'>;
    language: PromptPreview['language'];
  } = $props();
  const provider = $derived(companyName(hostedProviders[model]));
</script>

<div {id}>
  <p>{provider} · {models[model].name}</p>
  <p>For this session, {provider} receives final text after Replacements for {models[model].name}, even when transcription is local.
    Echo sends the recording language ({languages[language]}) and {strengths[instructions.strength]} instructions.
    {#if language === 'bilingual'}Dynamic instructions identify your English and Spanish favorites.{/if}
    AI Correction sends no audio or previews. The provider may charge for tokens.</p>
  {#if model === 'luna'}<p>Echo asks OpenAI not to store the request. OpenAI may still keep it in abuse-monitoring logs for up to 30 days.</p>{/if}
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
