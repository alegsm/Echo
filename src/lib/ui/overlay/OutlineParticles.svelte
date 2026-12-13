<script lang="ts">
  import { roundedRectPerimeter } from './outline-particles';
  import { createSweepPainter } from './sweep-painter';

  const filterId = $props.id();
  const perimeter = roundedRectPerimeter(330, 46, 23);

  let { eligible = false, reducedMotion = false, warning = false }: { eligible?: boolean; reducedMotion?: boolean; warning?: boolean } = $props();

  function attachSweep(canvas: HTMLCanvasElement) {
    const painter = createSweepPainter(canvas);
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
    <!-- Keep the static filtered line in its own SVG so sweep paints never refilter it. -->
    <svg class="outline-drawing outline-static" viewBox="0 0 332 48" preserveAspectRatio="none" aria-hidden="true">
      <defs>
        <filter id={`${filterId}-glow`} filterUnits="userSpaceOnUse" x="-12" y="-12" width="356" height="72">
          <feDropShadow dx="0" dy="0" stdDeviation="1" style="flood-color: var(--glass-glow, rgba(189, 238, 255, 0.65));" />
        </filter>
      </defs>
      <rect class="outline-line" filter={`url(#${filterId}-glow)`} x="1" y="1" width="330" height="46" rx="23" pathLength={perimeter} />
    </svg>
    <canvas data-outline-particles class="outline-drawing outline-sweep outline-light" aria-hidden="true" {@attach attachSweep}></canvas>
  </div>
</div>

<style>
  .outline-sweep {
    inset: -4px;
    width: calc(100% + 8px);
    height: calc(100% + 8px);
  }
</style>
