<script lang="ts">
  import { getDashboardContext } from '../context';
  import { saveModelOption, type ModelOption, type ProviderOperation } from './provider-selection';

  let { option, operation }: { option: ModelOption; operation: ProviderOperation } = $props();
  const ctx = getDashboardContext();
  let error = $state<string>();

  async function toggle() {
    if (operation.busy) return;
    error = undefined;
    error = await saveModelOption(ctx, operation, option.key);
  }
</script>

<div class="option-row">
  <div>
    <span>{option.label}</span>
    <p id="{option.key}-help">{option.help}</p>
    {#if error}<p class="error" role="alert">{error}</p>{/if}
  </div>
  <!-- Pending saves use aria-disabled so the switch keeps keyboard focus. -->
  <button type="button" class="echo-switch" role="switch" aria-label={option.label} aria-checked={ctx.settings()[option.key]}
    aria-describedby="{option.key}-help" aria-disabled={operation.busy} onclick={() => void toggle()}></button>
</div>

<style>
  .option-row { display: flex; align-items: center; justify-content: space-between; gap: 16px; }
  .option-row > div { min-width: 0; }
  span { font: var(--t-label); color: var(--echo-fg); }
  p { margin: 3px 0 0; font: var(--t-meta); color: var(--echo-fg-2); }
  .error { color: var(--tone-error-text); overflow-wrap: anywhere; }
  .echo-switch[aria-disabled="true"] { opacity: 0.45; cursor: default; }
</style>
