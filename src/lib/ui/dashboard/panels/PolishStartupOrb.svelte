<script lang="ts">
  import { onMount } from 'svelte';
  import OrbLight from '../../overlay/OrbLight.svelte';
  import { resolveTonePose, TONE_COLOR, TONE_SPEED } from '../../overlay/state-tone';

  let visible = $state(false);
  let reducedMotion = $state(false);
  onMount(() => {
    const motion = window.matchMedia('(prefers-reduced-motion: reduce)');
    function sync() {
      visible = document.visibilityState === 'visible';
      reducedMotion = motion.matches;
    }
    sync();
    document.addEventListener('visibilitychange', sync);
    motion.addEventListener('change', sync);
    return () => {
      document.removeEventListener('visibilitychange', sync);
      motion.removeEventListener('change', sync);
    };
  });
</script>

<span class="startup-orb" aria-hidden="true">
  <OrbLight
    class="startup-light"
    tone="active"
    pose={resolveTonePose('active').pose}
    colors={[TONE_COLOR.active]}
    animationSpeed={TONE_SPEED.active}
    eligible={visible && !reducedMotion}
    {reducedMotion}
    transitionMs={reducedMotion ? 0 : 300}
  />
</span>

<style>
  .startup-orb {
    position: relative;
    flex: none;
    width: 22px;
    height: 22px;
    border-radius: 50%;
    background: rgba(0, 0, 0, .96);
    pointer-events: none;
  }
  .startup-orb :global(.startup-light) {
    position: absolute;
    inset: -6px;
    width: 34px;
    height: 34px;
  }
  .startup-orb :global(.shell-light) { display: none; }
</style>
