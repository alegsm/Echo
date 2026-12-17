<script lang="ts">
  import { onMount, tick, type Snippet } from 'svelte';
  import { invoke } from '@tauri-apps/api/core';
  import { listen } from '@tauri-apps/api/event';
  import { createLocalModelClient } from '#lib/runtime/desktop/local-model-client.ts';
  import { getDashboardContext } from '../context';
  import { createLocalModelController, type LocalModelView, type LocalModelController } from './local-model-controller';
  import { operationFor, type ProviderOperation } from './provider-selection';

  let { children }: { children: Snippet<[LocalModelView, LocalModelController]> } = $props();
  const ctx = getDashboardContext();
  const view = $state<LocalModelView>({ pending: false, savingSource: false });
  const initial = $state<ProviderOperation>({ busy: false, checking: null });
  const controller = createLocalModelController(
    createLocalModelClient({ invoke, listen }), ctx, view, operationFor(ctx, initial), tick
  );
  onMount(controller.mount);
</script>

{@render children(view, controller)}
