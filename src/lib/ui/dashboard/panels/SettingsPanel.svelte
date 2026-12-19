<script lang="ts">
  import { tick } from 'svelte';
  import { models } from './polish-catalog';
  import type { PolishController } from './polish-controller';
  import PolishPanel from './PolishPanel.svelte';
  import PageHeader from '../layout/PageHeader.svelte';
  import KeybindsPanel from './KeybindsPanel.svelte';
  import TranscriptionPanel from './TranscriptionPanel.svelte';
  import PermissionsPanel from './PermissionsPanel.svelte';
  import BackgroundPanel from './BackgroundPanel.svelte';
  import DebugLogRow from './DebugLogRow.svelte';
  import { getDashboardContext } from '../context.js';
  let { polish }: { polish: PolishController } = $props();
  const ctx = getDashboardContext();
  let page: HTMLDivElement;

  async function showPolish(open: boolean) {
    if (open) polish.state.open = true;
    else polish.close();
    await tick();
    if (!page?.isConnected || polish.state.open !== open) return;
    const target = page.querySelector<HTMLElement>(open ? 'h1' : '#settings-polish');
    target?.focus({ preventScroll: true });
    target?.scrollIntoView({ block: open ? 'start' : 'nearest' });
  }
</script>

<div class="settings-page" bind:this={page}>
  {#if polish.state.open}
    <PolishPanel {polish} back={() => showPolish(false)} />
  {:else}
    <PageHeader title="Settings" />
    <button type="button" class="setup-entry" onclick={() => ctx.setActiveTab('setup')}>{ctx.setupRequired() ? 'Finish setup to start transcribing' : 'Run setup again'}</button>
    <div class="settings-grid">
      <KeybindsPanel />
      <TranscriptionPanel activePolish={models[polish.state.active].name} openPolish={() => showPolish(true)} />
      <PermissionsPanel />
      <BackgroundPanel />
      <DebugLogRow />
    </div>
  {/if}
</div>

<style>
  .setup-entry { align-self: flex-start; padding: 6px 4px; border: 0; background: transparent; color: var(--echo-fg-2); font: var(--t-meta); cursor: pointer; }
  .settings-page { display: flex; flex-direction: column; gap: var(--card-gap); }
  .settings-grid { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: var(--card-gap); }
  @media (max-width: 900px) {
    .settings-grid { grid-template-columns: minmax(0, 1fr); }
  }
</style>
