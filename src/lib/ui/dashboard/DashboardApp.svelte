<script module lang="ts">
  import type { DashboardSeed } from './dashboard-controller';
  import type { HistoryInitialState } from './panels/HistoryPanel.svelte';
  import type { FirstLaunchInitialState } from './panels/FirstLaunchPanel.svelte';
  import type { PhrasebookInitialState } from './panels/PhrasebookPanel.svelte';

  export type DashboardInitialState = DashboardSeed & {
    historyPanel?: HistoryInitialState;
    setup?: FirstLaunchInitialState;
    phrasebook?: PhrasebookInitialState;
  };
</script>

<script lang="ts">
  import { onMount, onDestroy, tick, untrack } from 'svelte';
  import { invoke } from '@tauri-apps/api/core';
  import { listen } from '@tauri-apps/api/event';
  import { createPolishClient } from '#lib/runtime/desktop/polish-client.ts';
  import { createProviderCredentialsClient } from '#lib/runtime/desktop/provider-credentials-client.ts';
  import './dashboard-app.css';
  import './dashboard-tokens.css';
  import { observeDashboardMotion } from './dashboard-motion';
  import ParticleField from './ParticleField.svelte';
  import { createEchoRuntime } from '#lib/runtime/runtime.ts';
  import { provideDashboardContext, provideKeys } from './context';
  import { createDashboardController, initialDashboardState } from './dashboard-controller';
  import DashboardNav from './nav/DashboardNav.svelte';
  import TitleBar from './TitleBar.svelte';
  import HistoryPanel from './panels/HistoryPanel.svelte';
  import ProvidersPanel from './panels/ProvidersPanel.svelte';
  import PolishPanel from './panels/PolishPanel.svelte';
  import SettingsPanel from './panels/SettingsPanel.svelte';
  import PhrasebookPanel from './panels/PhrasebookPanel.svelte';
  import { initialReplacementsState } from './panels/replacements-controller';
  import FirstLaunchPanel from './panels/FirstLaunchPanel.svelte';
  import AlertBanner from './AlertBanner.svelte';
  import ModelNotices from './ModelNotices.svelte';
  import { createKeyController, initialKeyState } from './panels/key-controller';
  import { createPolishController, initialPolishState } from './panels/polish-controller';

  let { initialState = {} }: {
    initialState?: DashboardInitialState;
  } = $props();
  let motionAllowed = $state(false);
  onMount(() => observeDashboardMotion({ window, document }, (motion) => { motionAllowed = motion.active; }));
  const initial = untrack(() => initialState);
  const html = typeof document !== 'undefined' ? document.documentElement : null;
  // Component-owned proxies keep controller writes reactive across panel remounts.
  const viewState = $state(initialDashboardState(initial));
  const editor = $state(initialReplacementsState());
  const keyState = $state(initialKeyState());
  const polishState = $state(initialPolishState());
  let scroller: HTMLElement;
  function focusLostToHeading() {
    if (document.activeElement === document.body) scroller.querySelector<HTMLElement>('h1')?.focus();
  }
  const controller = createDashboardController(viewState, {
    leavePage: tab => {
      keys.leave();
      if (tab === 'polish') polish.leave();
    },
    resetScroll: () => { scroller.scrollTop = 0; },
    focusHeading: focusLostToHeading,
    focusModels: section => {
      scroller.querySelector('.model-catalog')?.scrollTo?.(0, 0);
      scroller.querySelector<HTMLElement>(section ? '.section-heading h2' : 'h1')?.focus({ preventScroll: true });
    },
    snapshotChanged: () => {
      keys.snapshotChanged();
      polish.snapshotChanged();
    },
    credentialsChanged: () => polish.credentialsChanged(),
    reconcileKey: () => polish.reconcileKey(),
    settingsChanged: status => polish.strength.settingsChanged(status),
    focusLanguages: () => {
      const heading = document.getElementById('settings-languages');
      heading?.focus({ preventScroll: true });
      heading?.scrollIntoView({ block: 'start' });
    },
    tick, focusPermissions: () => {
      const heading = document.getElementById('settings-permissions');
      heading?.focus({ preventScroll: true });
      heading?.scrollIntoView({ block: 'start' });
    }
  });
  const keys = createKeyController(controller.context, keyState, createProviderCredentialsClient({ invoke, listen }),
    provider => polishState.status?.hosted?.provider === provider);
  const polish = createPolishController(controller.context, polishState, () => viewState.settingsTab === 'polish',
    createPolishClient({ invoke, listen }), keys);
  const { selectTab } = controller;
  const alert = $derived(controller.alert());
  provideDashboardContext(controller.context);
  provideKeys(keys);
  onMount(() => controller.mount(() => createEchoRuntime({ hotkeyOwner: false }), html));
  onDestroy(() => {
    polish.dispose();
    keys.dispose();
    html?.removeAttribute('data-theme');
    html?.removeAttribute('data-accent');
  });
</script>

<svelte:head>
  <title>Echo Dashboard</title>
</svelte:head>

<ParticleField />
<div class="dashboard-shell" data-motion-paused={!motionAllowed}>
  <div class="dashboard-main">
    <TitleBar />
    <DashboardNav {motionAllowed} activeTab={viewState.settingsTab} onselect={selectTab} />
    <main bind:this={scroller} class="dashboard-scroller" class:models-open={viewState.settingsTab === 'providers' || viewState.settingsTab === 'polish'}>
      <div class="dashboard-column">
        <div aria-live="polite" aria-atomic="true" class="action-error-live">
          {#if alert}
            <AlertBanner label={alert.label} message={alert.message} />
          {/if}
        </div>
        <ModelNotices focusHeading={focusLostToHeading} />
        {#if viewState.settingsTab === 'setup'}
          <FirstLaunchPanel initialState={initial.setup} />
        {:else if viewState.settingsTab === 'history'}
          <HistoryPanel initialState={initial.historyPanel} />
        {:else if viewState.settingsTab === 'phrasebook'}
          <PhrasebookPanel initialState={initial.phrasebook} {editor} />
        {:else if viewState.settingsTab === 'providers'}
          <ProvidersPanel />
        {:else if viewState.settingsTab === 'polish'}
          <PolishPanel {polish} />
        {:else}
          <SettingsPanel />
        {/if}
      </div>
    </main>
  </div>
</div>
