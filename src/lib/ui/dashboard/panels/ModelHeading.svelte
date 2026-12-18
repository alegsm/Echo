<script lang="ts">
  let { index, name, detail }: { index: number; name: string; detail: string } = $props();
  const bars = $derived(Array.from({ length: 13 }, (_, k) => {
    const j = k - 6;
    const amplitude = Math.exp(-(j * j) / 30);
    const height = Math.round(2 + amplitude * (11 + 8 * Math.cos(1.7 * j + index * 3.4) + 6 * Math.sin(.8 * j + index * 1.7)));
    return { x: 2 + k * 3.5, height, opacity: .44 + .54 * amplitude };
  }));
</script>

<div class="model-heading">
  <svg class:local={index === 0} viewBox="0 0 46 42" aria-hidden="true" stroke="currentColor" stroke-width="2.1" stroke-linecap="round">
    {#each bars as bar}<path d="M{bar.x} {21 - bar.height * .68}v{bar.height * 1.36}" opacity={bar.opacity} />{/each}
  </svg>
  <div><h3>{name}</h3><p>{detail}</p></div>
</div>

<style>
  .model-heading { min-width: 0; display: flex; align-items: center; gap: 12px; overflow-wrap: anywhere; }
  svg { flex: 0 0 40px; width: 40px; height: 38px; color: var(--tone-loading); }
  .local { color: var(--tone-record); }
  h3 { margin: 0; font: 600 15px/1.25 var(--font); letter-spacing: -.025em; }
  p { margin: 3px 0 0; font: var(--t-meta); color: var(--echo-fg-2); }
</style>
