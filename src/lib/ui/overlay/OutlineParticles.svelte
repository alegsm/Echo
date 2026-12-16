<script lang="ts">
  let { warning = false }: { warning?: boolean } = $props();
</script>

<div class="outline-particles">
  {#if warning}
    <svg class="outline-drawing outline-warning-base" viewBox="0 0 332 48" preserveAspectRatio="none" aria-hidden="true">
      <rect class="outline-line" x="1" y="1" width="330" height="46" rx="23" />
    </svg>
  {/if}
</div>
