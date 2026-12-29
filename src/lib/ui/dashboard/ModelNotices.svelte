<script lang="ts">
  import { tick } from 'svelte';
  import {
    needsHostedModel, retiredAccounts, retiredModels, retiredProviders, savedKey,
    type RetiredAccount
  } from '#lib/core/settings.ts';
  import { getDashboardContext } from './context';
  import { keyGone } from './dashboard-controller';
  import DashboardCard from './layout/DashboardCard.svelte';
  import { hostedModel, names, switchNotice } from './panels/provider-selection';

  let { focusHeading }: { focusHeading: () => void } = $props();
  const ctx = getDashboardContext();
  const settings = $derived(ctx.settings());
  const scribe = $derived(hostedModel(ctx, 'elevenlabs-scribe-v3')!);
  const unchosen = $derived(needsHostedModel(settings) ? retiredAccounts.find((id) => id === settings.providerId) : undefined);
  const saved = (account: RetiredAccount) => settings.providerKeySaved?.[account] === true;
  const keyState = (account: RetiredAccount) => ctx.retiredKey?.(account) ?? {};
  const unused = $derived(retiredAccounts.filter((id) => id !== unchosen && saved(id) && !keyGone(keyState(id))));
  let accepting = $state(false);
  let acceptError = $state(false);

  async function accept() {
    if (accepting) return;
    accepting = true;
    acceptError = false;
    try {
      const revision = ctx.settingsRevision?.();
      await ctx.updateSettings({ providerId: 'elevenlabs-scribe-v3' }, revision === undefined ? undefined : { revision });
    } catch {
      // The store reloads before rejecting, so a commit whose reply was lost has already hidden this.
      acceptError = true;
    }
    accepting = false;
    await tick();
    focusHeading();
  }

  async function deleteKey(account: RetiredAccount) {
    await ctx.deleteRetiredKey?.(account);
    await tick();
    focusHeading();
  }

  function outcome(account: RetiredAccount) {
    const provider = retiredProviders[account];
    switch (keyState(account).outcome) {
      case 'deleted': return `Your ${provider} key was deleted.`;
      case 'not_found': return `No saved ${provider} key was found.`;
      case 'failed': return `Echo couldn’t delete your ${provider} key. Try again.`;
      case 'unconfirmed': return `Echo couldn’t confirm deletion of your ${provider} key. Check your system credential store.`;
      default: return '';
    }
  }
</script>

<div class="model-notices">
  {#if settings.movedFromScribeV2}
    <section aria-labelledby="notice-scribe">
      <DashboardCard padding="var(--card-pad)">
        <h2 id="notice-scribe">Scribe v3 update</h2>
        <p>Scribe v2 is no longer available, so Echo changed your Hosted model to {names[scribe.model]}.
          {#if savedKey(settings, 'elevenlabs-scribe-v3')}It uses your saved ElevenLabs key.
          {:else}Add an ElevenLabs key in Transcription &gt; Hosted models before you record with it.{/if}
          {scribe.rate} {switchNotice(ctx, scribe.id)}</p>
        <div class="actions">
          <button type="button" aria-disabled={accepting} onclick={() => void accept()}>Got it</button>
        </div>
        <p class="error" role="alert">{acceptError ? 'Echo couldn’t save this. Try again.' : ''}</p>
      </DashboardCard>
    </section>
  {/if}
  {#if unchosen}
    <section aria-labelledby="notice-choose">
      <DashboardCard padding="var(--card-pad)">
        <h2 id="notice-choose">Choose a transcription model</h2>
        <p>{retiredModels[unchosen]} is no longer available. Choose a Hosted or Local model before you record.
          {#if saved(unchosen)}Saving your choice deletes your saved {retiredProviders[unchosen]} key.{/if}</p>
        <div class="actions">
          <button type="button" onclick={() => ctx.openModels?.('hosted')}>Open Hosted models</button>
        </div>
      </DashboardCard>
    </section>
  {/if}
  {#each unused as account (account)}
    <section aria-labelledby="notice-{account}">
      <DashboardCard padding="var(--card-pad)">
        <h2 id="notice-{account}">Unused {retiredProviders[account]} key</h2>
        <p>Echo no longer offers {retiredProviders[account]} transcription, but your {retiredProviders[account]} key is still saved.</p>
        <div class="actions">
          <!-- Keep the button focusable while the deletion runs, so a retry needs no new focus. -->
          <button type="button" aria-describedby="notice-{account}" aria-disabled={!!keyState(account).busy}
            onclick={() => void deleteKey(account)}>Delete key</button>
        </div>
      </DashboardCard>
    </section>
  {/each}
  <!-- These stay mounted, so screen readers announce an outcome that arrives after its notice closes. -->
  {#each retiredAccounts as account (account)}
    <p class="outcome" class:error={['failed', 'unconfirmed'].includes(keyState(account).outcome ?? '')} role="status">{outcome(account)}</p>
  {/each}
</div>

<style>
  .model-notices { flex: none; display: flex; flex-direction: column; gap: 8px; }
  /* Empty, it must not add a second column gap above the page. */
  .model-notices:not(:has(section, .outcome:not(:empty))) { margin-bottom: calc(-1 * var(--card-gap)); gap: 0; }
  h2 { margin: 0; font: var(--t-label); font-weight: 600; color: var(--echo-fg); }
  p { margin: 6px 0 0; font: var(--t-meta); color: var(--echo-fg-2); }
  p:empty { display: contents; }
  .outcome { margin: 0 4px; text-shadow: var(--echo-field-halo); }
  .error { color: var(--tone-error-text); }
  .actions { display: flex; flex-wrap: wrap; gap: 8px; margin-top: 12px; }
  button { min-height: 34px; padding: 0 16px; border: 0; border-radius: var(--r-bar); background: var(--echo-fill-1); box-shadow: inset 0 0 0 1px var(--echo-hairline); color: var(--echo-fg); font: 500 13px/1 var(--font); cursor: pointer; }
  button:hover { background: var(--echo-fill-2); }
  button[aria-disabled='true'] { opacity: 0.55; cursor: default; }
</style>
