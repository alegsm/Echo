<script lang="ts">
  import { createPillLightPainter } from './border-light-painter';

  let { eligible = false, reducedMotion = false, warning = false }: { eligible?: boolean; reducedMotion?: boolean; warning?: boolean } = $props();

  function attachLight(canvas: HTMLCanvasElement) {
    const painter = createPillLightPainter(canvas);
    $effect(() => {
      painter.update({ eligible, reducedMotion, warning });
    });
    return () => {
      painter.dispose();
    };
  }
</script>

<div class="outline-particles">
  {#if warning}
    <svg class="outline-drawing outline-warning-base" viewBox="0 0 332 48" preserveAspectRatio="none" aria-hidden="true">
      <rect class="outline-line" x="1" y="1" width="330" height="46" rx="23" />
    </svg>
  {/if}
  <div class="outline-layers" class:warning-light={warning}>
    <canvas data-outline-particles class="outline-drawing outline-sweep border-light" aria-hidden="true" {@attach attachLight}></canvas>
  </div>
</div>

<style>
  .outline-sweep {
    inset: -4px;
    width: calc(100% + 8px);
    height: calc(100% + 8px);
  }
</style>
