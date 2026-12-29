<script lang="ts">
  import type { HostedModelId, HostedTiming, PolishPreferences, PromptPreview } from '#lib/runtime/desktop/polish-client.ts';
  import { companyName } from '#lib/core/settings.ts';
  import { models, hostedNotices, hostedProviders } from './polish-catalog';
  import { languages, strengths } from './correction-controller';
  import { timings } from './hosted-polish-controller';

  let { id, model, timing, instructions, language }: {
    id: string;
    model: HostedModelId;
    timing: HostedTiming;
    instructions: Pick<PolishPreferences, 'strength' | 'custom'>;
    language: PromptPreview['language'];
  } = $props();
  const provider = $derived(companyName(hostedProviders[model]));
</script>

<div {id}>
  <p>{provider} · {models[model].name}</p>
  <p>Correction timing: {timings[timing].name}</p>
  <p>For this session, {provider} receives {timing === 'live' ? 'full drafts and the final text' : 'final text'} after Replacements for {models[model].name}, even when transcription is local.
    Echo sends the recording language ({languages[language]}) and {strengths[instructions.strength]} instructions.
    {#if language === 'bilingual'}Dynamic instructions identify your English and Spanish favorites.{/if}
    {#if timing === 'live'}AI Correction sends no audio.{:else}AI Correction sends no audio or previews. The provider may charge for tokens.{/if}</p>
  {#if timing === 'live'}
    <p>Drafts go out at most once every 5 seconds. Each request may cost money, even if you cancel.</p>
    <p>Without words before Stop, Echo checks only the final text. Live correction is separate from Live speech and also works with Regular speech.</p>
  {/if}
  <p>{hostedNotices[model].storage}</p>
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
