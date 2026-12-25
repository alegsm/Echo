<script lang="ts">
  import { acceptsFavorites, hostedLanguageNotice } from './languages-controller';
  import { onMount, tick, type Snippet } from 'svelte';
  import { invoke } from '@tauri-apps/api/core';
  import { listen } from '@tauri-apps/api/event';
  import { createAppleSpeechClient, type AppleApproval } from '#lib/runtime/desktop/apple-speech-client.ts';
  import { createAppleController, languageName, type AppleController, type AppleView } from './apple-speech-controller';
  import { createLocalModelClient } from '#lib/runtime/desktop/local-model-client.ts';
  import { getDashboardContext } from '../context';
  import { createLocalModelSession, type EngineView, type LocalModelView, type LocalModelController } from './local-model-controller';
  import { localName, parakeet, parakeetQ8, providerOptions } from '#lib/core/settings.ts';
  import type { DestinationConsent } from '#lib/core/types.ts';
  import { names, operationFor, recording, sharingNotice, type ProviderOperation } from './provider-selection';

  let { children }: { children: Snippet<[LocalModelController[], AppleController]> } = $props();
  const ctx = getDashboardContext();
  const views = $state<LocalModelView[]>([
    { modelId: parakeet, pending: false, savingSource: false },
    { modelId: parakeetQ8, pending: false, savingSource: false }
  ]);
  const engine = $state<EngineView>({});
  const initial = $state<ProviderOperation>({ busy: false });
  const operation = operationFor(ctx, initial);
  let dialog: HTMLDialogElement;
  let installation = $state<AppleApproval>();
  let pending = $state<DestinationConsent>();
  let resolve: ((approved: boolean) => void) | undefined;
  let trigger: HTMLElement | null;
  const target = $derived(providerOptions.find(option => pending?.to === 'hosted' && option.id === pending.providerId));
  const destination = $derived(pending?.to === 'local'
    ? localName(pending.toLocalModel, pending.toAppleSpeechLocale) : 'Hosted');

  function close(approved = false) {
    if (!resolve) return;
    const settle = resolve;
    const fromApple = !!trigger?.closest('#apple-speech');
    const ownedFocus = dialog.contains(document.activeElement) || document.activeElement === document.body;
    resolve = undefined;
    pending = undefined;
    installation = undefined;
    dialog.close();
    settle(approved);
    if (!ownedFocus) return;
    if (trigger?.isConnected) trigger.focus();
    else if (fromApple) void tick().then(() => {
      if (document.activeElement === document.body) apple.focusLanguage();
    });
  }

  function key(event: KeyboardEvent) {
    if (event.key === 'Escape') {
      event.preventDefault();
      close();
    } else if (event.key === 'Tab') {
      event.preventDefault();
      const [cancel, confirm] = dialog.querySelectorAll('button');
      (document.activeElement === cancel ? confirm : cancel).focus();
    }
  }

  function ask(consent: DestinationConsent | AppleApproval) {
    return new Promise<boolean>(settle => {
      trigger = document.activeElement instanceof HTMLElement ? document.activeElement : null;
      resolve = settle;
      if ('generation' in consent) installation = consent;
      else pending = consent;
      void tick().then(() => {
        if (resolve !== settle) return;
        dialog.showModal();
        dialog.querySelector('button')?.focus();
      });
    });
  }

  onMount(() => {
    operation.confirmDestination = ask;
    return () => {
      close();
      operation.confirmDestination = undefined;
    };
  });

  const session = createLocalModelSession(
    createLocalModelClient({ invoke, listen }), ctx, views, engine, operation, tick
  );
  onMount(session.mount);
  const speech = $state<AppleView>({});
  const apple = createAppleController(createAppleSpeechClient({ invoke, listen }), ctx, speech, operation, ask, tick);
  onMount(apple.mount);
  $effect(apple.syncRevision);
  $effect(() => {
    if ((installation || pending) && recording(ctx)) close();
  });
</script>

{@render children(session.models, apple)}

<dialog bind:this={dialog} aria-labelledby="switch-title" aria-describedby="switch-detail" onkeydown={key}
  oncancel={event => { event.preventDefault(); close(); }}>
  {#if installation}
    <h3 id="switch-title">Install {languageName(installation.locale)}?</h3>
    <div id="switch-detail">
      <p>Echo will ask macOS to reserve and download this language for Apple Speech. macOS manages the files and may keep them after cancellation.</p>
      <p>Your recording destination stays the same. Choose Use Apple Speech separately to switch.</p>
    </div>
  {:else}
    <h3 id="switch-title">Switch to {destination}?</h3>
    <div id="switch-detail">
      {#if target}
        <p>Echo will upload future recordings to {target.label} for {names[target.model]}. {target.label} may charge for transcription.</p>
        {#if sharingNotice(ctx.settings(), target.id)}<p>{sharingNotice(ctx.settings(), target.id)}</p>{/if}
        {#if acceptsFavorites(target.id)}<p>{hostedLanguageNotice}</p>{/if}
        {#if pending?.to === 'hosted' && !pending.keySaved}<p>No API key is saved for {target.label}. {ctx.settings().hostedFallback ? 'Add a key to use Hosted.' : 'Add one before recording.'}</p>{/if}
      {/if}
      {#if pending?.fromAppleSpeechLocale}
        <p>Switching from Apple Speech · {pending.fromAppleSpeechLocale} discards audio for every pending Local retry.</p>
      {:else if pending}
        <p>Switching unloads {localName(pending.fromLocalModel)} and discards audio for every pending Local retry. Echo keeps the model file.</p>
      {/if}
    </div>
  {/if}
  <div class="actions">
    <button type="button" onclick={() => close()}>Cancel</button>
    <button type="button" onclick={() => close(true)}>{#if installation}Install language{:else}Switch to {destination}{/if}</button>
  </div>
</dialog>

<style>
  dialog { max-width: min(380px, calc(100vw - 32px)); padding: var(--card-pad); border: 1px solid var(--echo-hairline); border-radius: var(--r-card); background: var(--echo-canvas); color: var(--echo-fg); }
  dialog::backdrop { background: rgba(0, 0, 0, 0.6); }
  h3 { margin: 0; font: var(--t-label); font-weight: 600; }
  p { margin: 8px 0 12px; font: var(--t-body); color: var(--echo-fg-2); }
  .actions { display: flex; flex-wrap: wrap; gap: 8px; justify-content: flex-end; }
  button { min-height: 36px; padding: 6px 16px; border: 0; border-radius: var(--r-bar); background: var(--echo-fill-1); color: var(--echo-fg); font: var(--t-label); cursor: pointer; }
  button:last-child { background: var(--echo-light); color: var(--echo-ink-on-light); }
</style>
