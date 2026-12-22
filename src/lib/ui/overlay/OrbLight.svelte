<script lang="ts">
  import { onMount } from 'svelte';
  import { REST_LINE_COLOR } from './border-light';
  import { createOrbLightPainter, type OrbLightPainter } from './border-light-painter';
  import { emptyShell, type ShellPhase } from './overlay-shell-phase';
  import type { StatusTone, TonePose } from './state-tone';

  type Props = {
    class?: string;
    eligible?: boolean;
    warning?: boolean;
    reducedMotion?: boolean;
    shell?: ShellPhase;
    motion?: { colors: string[]; speed: number };
    /** Recording level for the voice pulse; read per frame, never subscribed. */
    light?: { level: number | null };
    glowCanvas?: HTMLCanvasElement;
    colors: string[];
    tone: StatusTone;
    pose: TonePose;
    animationSpeed: number;
    transitionMs: number;
  };

  let {
    class: className = '',
    colors,
    tone,
    pose,
    animationSpeed,
    transitionMs,
    eligible = true,
    reducedMotion = false,
    warning = false,
    shell = emptyShell,
    motion,
    glowCanvas,
    light
  }: Props = $props();

  let painter: OrbLightPainter | undefined;

  function ensurePainter(doc: Document): OrbLightPainter {
    if (!painter) painter = createOrbLightPainter(doc);
    return painter;
  }

  function attachLight(canvas: HTMLCanvasElement) {
    const active = ensurePainter(canvas.ownerDocument);
    active.setLightCanvas(canvas);
    return () => {
      active.clearLightCanvas(canvas);
    };
  }

  function attachShell(canvas: HTMLCanvasElement) {
    const active = ensurePainter(canvas.ownerDocument);
    active.setShellCanvas(canvas);
    return () => {
      active.clearShellCanvas(canvas);
    };
  }

  function attachBase(canvas: HTMLCanvasElement) {
    const active = ensurePainter(canvas.ownerDocument);
    active.setBaseCanvas(canvas);
    return () => {
      active.clearBaseCanvas(canvas);
    };
  }

  // Read live motion samples without subscribing frames to Svelte reactivity.
  const readColor = () => (reducedMotion ? colors[0] : motion?.colors[0] ?? colors[0]) ?? REST_LINE_COLOR;
  const readSpeed = () => motion?.speed ?? animationSpeed;
  const readLevel = () => light?.level ?? null;

  onMount(() => {
    return () => {
      painter?.dispose();
      painter = undefined;
    };
  });

  $effect(() => {
    const canvas = glowCanvas;
    if (!canvas) return;
    const active = ensurePainter(canvas.ownerDocument);
    active.setGlowCanvas(canvas);
    return () => active.clearGlowCanvas(canvas);
  });

  $effect(() => {
    tone;
    pose;
    shell;
    colors;
    motion;
    animationSpeed;
    transitionMs;
    eligible;
    reducedMotion;
    warning;
    painter?.update({
      tone,
      pose,
      shell,
      eligible,
      reducedMotion,
      warning,
      transitionMs,
      readColor,
      readSpeed,
      capture: light,
      readLevel
    });
  });
</script>

{#snippet drawing()}
  <canvas class={className} aria-hidden="true" {@attach attachLight}></canvas>
  <canvas class="shell-light" aria-hidden="true" {@attach attachShell}></canvas>
{/snippet}

{#if warning}
  <canvas class="warning-base" aria-hidden="true" {@attach attachBase}></canvas>
  <span class="warning-light">{@render drawing()}</span>
{:else}
  {@render drawing()}
{/if}
