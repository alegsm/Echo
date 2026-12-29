import { expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import type { Element, HTMLCanvasElement, Window } from 'happy-dom';
import type { EchoRuntime, EchoRuntimeEvent } from '../src/lib/core/types';
import { initialOverlayState } from '../src/lib/ui/overlay/overlay-controller';
import {
  CYCLE_ENTRY_S,
  ORB_BINS,
  ORB_GATHER_MS,
  ORB_RISE_MS,
  PILL_BINS,
  STILL_PHASE,
  WARNING_BASE_COLOR,
  addHighlights,
  addRestArc,
  buildProfile,
  evalCyclePhase,
  fillLightTexture,
  fillRestLight,
  pair
} from '../src/lib/ui/overlay/border-light';
import { MORPH_OUTWARD_MS, MORPH_RETURN_MS } from '../src/lib/ui/overlay/overlay-shell-phase';
import { emptyPreview, reduceOverlayPreview } from '../src/lib/ui/overlay/overlay-preview';
import { createShellSizeModel, ease } from '../src/lib/ui/overlay/shell-motion';
import { clientHarness } from './helpers/mount-svelte';
import { sourcePath } from './helpers/render-svelte';

// Substitute only the unavailable Canvas 2D context in happy-dom (code-health Tests 8).
function installCanvas2D(win: Window) {
  const composites = new Map<HTMLCanvasElement, number>();
  const created: HTMLCanvasElement[] = [];
  const contexts = new Map<HTMLCanvasElement, Record<string, unknown>>();
  const fillRects = new Map<HTMLCanvasElement, { fillStyle: string; op: string; width: number; height: number }[]>();
  const drawSources = new Map<HTMLCanvasElement, HTMLCanvasElement[]>();
  const drawCalls = new Map<HTMLCanvasElement, { sw: number | undefined; dw: number | undefined; dh: number | undefined }[]>();
  const clearCounts = new Map<HTMLCanvasElement, number>();
  let lastTexture: Uint8ClampedArray | null = null;
  let lastShellTexture: Uint8ClampedArray | null = null;
  let putImageCount = 0;
  let glow: Uint8ClampedArray | null = null;
  let glowUploads = 0;
  const glowImages = new Set<Uint8ClampedArray>();
  const proto = win.HTMLCanvasElement.prototype as unknown as { getContext: (kind: string) => unknown };
  const originalGetContext = proto.getContext;
  proto.getContext = function (
    this: HTMLCanvasElement,
    kind: string
  ) {
    if (kind !== '2d') return null;
    let ctx = contexts.get(this);
    if (!ctx) {
      created.push(this);
      composites.set(this, 0);
      fillRects.set(this, []);
      drawSources.set(this, []);
      drawCalls.set(this, []);
      clearCounts.set(this, 0);
      const state: Record<string, unknown> = {
        canvas: this, lineWidth: 1, lineCap: 'butt', lineJoin: 'miter', lineDashOffset: 0, globalAlpha: 1,
        globalCompositeOperation: 'source-over', strokeStyle: '#000', fillStyle: '#000',
        setTransform() {},
        clearRect: () => {
          if (this.classList.contains('voice-glow')) glow = null;
          clearCounts.set(this, (clearCounts.get(this) ?? 0) + 1);
          drawCalls.set(this, []);
        },
        beginPath() {}, moveTo() {}, lineTo() {}, arc() {}, closePath() {}, setLineDash() {}, stroke() {},
        createImageData(w: number, h: number) { return { width: w, height: h, data: new Uint8ClampedArray(w * h * 4) }; },
        putImageData: (image: { width: number; data: Uint8ClampedArray }) => {
          putImageCount++;
          if (this.classList.contains('voice-glow')) {
            glowUploads++;
            glowImages.add(image.data);
            glow = image.data;
          }
          if (image.width === ORB_BINS) lastTexture = image.data.slice();
          else if (image.width === PILL_BINS) lastShellTexture = image.data.slice();
        },
        fillRect: (_x: number, _y: number, width: number, height: number) => {
          fillRects.get(this)!.push({
            fillStyle: String(state.fillStyle),
            op: String(state.globalCompositeOperation),
            width,
            height
          });
        },
        drawImage: (
          source: HTMLCanvasElement,
          _sx?: number,
          _sy?: number,
          sw?: number,
          _sh?: number,
          _dx?: number,
          _dy?: number,
          dw?: number,
          dh?: number
        ) => {
          composites.set(this, (composites.get(this) ?? 0) + 1);
          drawSources.get(this)!.push(source);
          drawCalls.get(this)!.push({ sw, dw, dh });
        }
      };
      ctx = state;
      contexts.set(this, ctx);
    }
    return ctx;
  };
  return {
    created,
    fillRects,
    drawSources,
    drawCalls,
    clearCounts,
    lastTexture: () => lastTexture,
    lastShellTexture: () => lastShellTexture,
    putImageCount: () => putImageCount,
    glow: () => glow,
    glowUploads: () => glowUploads,
    glowImages,
    restore() { proto.getContext = originalGetContext; },
    draws(target: Element) {
      const canvas = target.querySelector<HTMLCanvasElement>('.shell-light');
      return canvas ? (composites.get(canvas) ?? 0) : 0;
    }
  };
}

// Keep: intact components with only the native window/runtime, canvas context and browser clock simulated.
async function overlay(options: {
  onAction?: (name: string, id: number) => void;
  onDispose?: () => void | Promise<void>;
  onInvoke?: (command: string, args: unknown) => unknown;
  beforeMount?: (win: Window) => void;
} = {}) {
  const h = await clientHarness(new URL('../src/lib/ui/overlay/OverlayApp.svelte', import.meta.url));
  const canvas2d = installCanvas2D(h.window);
  let listener: (event: EchoRuntimeEvent) => void = () => {};
  let snapshot = initialOverlayState().snapshot;
  (h.window as any).__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: 'overlay' }, currentWebview: { label: 'overlay' } },
    invoke: async (command: string, args: unknown) => options.onInvoke?.(command, args)
  };
  const runtime = {
    getSnapshot: async () => snapshot,
    subscribe(fn: typeof listener) { listener = fn; return () => { listener = () => {}; }; },
    resolveInterruption(id: number, action: string) { options.onAction?.(action, id); },
    retryLocal(id: number) { options.onAction?.('retry', id); },
    dismissLocal(id: number) { options.onAction?.('dismiss', id); },
    cancelRecording(id: number) { options.onAction?.('cancel', id); },
    dispose() { return options.onDispose?.(); }
  } as unknown as EchoRuntime;
  async function settle() { for (let i = 0; i < 20; i++) { await Promise.resolve(); h.flush(); } }
  async function send(...events: EchoRuntimeEvent[]) {
    for (const event of events) {
      if (event.type === 'state_changed') snapshot = event.snapshot;
      listener(event);
    }
    h.flush(); await settle();
  }
  async function state(state: typeof snapshot.state) { await send({ type: 'state_changed', snapshot: { ...snapshot, state } }); }
  function hidden(value: boolean) {
    Object.defineProperty(h.window.document, 'hidden', { configurable: true, value });
    h.window.document.dispatchEvent(new h.window.Event('visibilitychange')); h.flush();
  }
  function frames(from: number, to: number) { for (let now = from; now <= to; now += 16) h.frame(now); }
  options.beforeMount?.(h.window);
  h.mount({ createRuntime: () => runtime }); await settle();
  return { ...h, canvas2d, send, state, settle, hidden, framesThrough: frames, async cleanup() { canvas2d.restore(); await h.cleanup(); } };
}

test('idle settles without callbacks; hidden and live motion preferences stop and resume one loop', async () => {
  const h = await overlay();
  try {
    h.framesThrough(0, 2000);
    expect(h.frames.size).toBe(0);
    const orbCanvas = h.target.querySelector<HTMLCanvasElement>('.orb-halo canvas.echo-threaded-ring')!;
    expect(orbCanvas).not.toBeNull();
    expect(h.target.querySelectorAll('.orb-halo circle')).toHaveLength(0);
    expect(h.canvas2d.putImageCount()).toBe(1);
    expect(h.canvas2d.fillRects.get(orbCanvas)).toEqual([]);
    expect(h.canvas2d.drawSources.get(orbCanvas)!.length).toBeGreaterThan(0);
    const dpr = h.window.devicePixelRatio || 1;
    const restProfile = buildProfile(dpr);
    const restLight = new Float32Array(ORB_BINS * 3);
    fillRestLight(restLight, ORB_BINS);
    const expectedRest = new Uint8ClampedArray(ORB_BINS * restProfile.length * 4);
    fillLightTexture(restLight, restProfile, ORB_BINS, restProfile.length, expectedRest);
    expect(h.canvas2d.lastTexture()).toEqual(expectedRest);

    // Zero setAttribute or style writes inside .orb-halo across the whole idle -> active -> idle transitions and settled frames.
    // An inline style write also arrives here: the DOM under test stores it with setAttribute('style').
    const orbHalo = h.target.querySelector('.orb-halo')!;
    let orbDomWrites = 0;
    const origSetAttr = h.window.Element.prototype.setAttribute;
    h.window.Element.prototype.setAttribute = function (this: Element, name: string, value: string) {
      if (orbHalo.contains(this)) orbDomWrites++;
      return origSetAttr.call(this, name, value);
    };
    try {
      await h.state('recording');
      h.framesThrough(2016, 2880);
      expect(h.frames.size).toBe(1);
      await h.state('idle');
      h.framesThrough(2896, 3360);
      expect(h.frames.size).toBe(0);
      await h.state('recording');
      h.framesThrough(3376, 3880);
      expect(h.frames.size).toBe(1);
    } finally {
      h.window.Element.prototype.setAttribute = origSetAttr;
    }
    expect(orbDomWrites).toBe(0);
    expect(orbCanvas.getAttribute('style')).toBeNull();
    expect(orbHalo.getAttribute('style')).toBeNull();

    const textureBeforeHide = h.canvas2d.lastTexture()!;
    expect(textureBeforeHide).not.toBeNull();
    h.hidden(true); expect(h.frames.size).toBe(0);
    h.frame(100000); expect(h.frames.size).toBe(0);
    h.hidden(false); expect(h.frames.size).toBe(1);
    h.frame(100016);
    expect(h.canvas2d.lastTexture()).toEqual(textureBeforeHide);
    h.reduced(true); expect(h.frames.size).toBe(0);
    h.reduced(false); expect(h.frames.size).toBe(1);
    expect(h.target.querySelector('.orb-halo canvas.echo-threaded-ring')).toBe(orbCanvas);
    await h.unmount(); expect(h.frames.size).toBe(0); expect(h.listeners.size).toBe(0);
    expect(h.canvas2d.created.every((c) => c.width === 0 && c.height === 0)).toBe(true);
    h.hidden(true); h.reduced(true); expect(h.frames.size).toBe(0);
  } finally { await h.cleanup(); }
});

test('expanded recording and warning updates do not schedule visual frames', async () => {
  const h = await overlay();
  try {
    (h.target.querySelector('.matrix-shell') as any).click(); await h.settle();
    const drawsBefore = h.canvas2d.draws(h.target);
    await h.send({ type: 'partial_transcript_changed', projection: { dictationId: 'a', ordinal: -1, text: '', eligible: false, phase: 'active' } });
    await h.state('recording');
    await h.send({ type: 'recording_progress', intentId: 'a', sessionId: 's', elapsedMs: 540000, limitMs: 600000 });
    expect(h.target.querySelector('[data-recording-limit]')?.textContent).toBe('Recording stops in 0:59');
    expect(h.frames.size).toBe(0);
    await h.send({ type: 'error', code: 'capture_failed', message: 'Failed' });
    expect(h.frames.size).toBe(0);
    h.elapse(6000); await h.settle();
    expect(h.frames.size).toBe(0);
    h.frame(6100);
    expect(h.canvas2d.draws(h.target)).toBe(drawsBefore);
  } finally { await h.cleanup(); }
});

async function surface(light?: { level: number | null }) {
  const url = sourcePath('src/lib/ui/overlay/OverlaySurface.svelte');
  const h = await clientHarness(`<script>
    import Surface from '${url}';
    let { initial, finished, painted, light } = $props();
    let model = $state(initial), view;
    export const isPainted = words => view.isPainted(words);
    export function update(patch) { Object.assign(model, patch); }
  </script><Surface bind:this={view} {model} {light} onMorphFinished={finished} onFinalPainted={painted} onCollapse={()=>{}} onCopy={()=>{}} onDragEnd={()=>{}} onDragMove={()=>{}} onDragStart={()=>{}} onStop={()=>{}} onToggle={()=>{}} />`);
  const canvas2d = installCanvas2D(h.window);
  const completions: number[] = [], painted: number[] = [];
  const initial = {
    ...initialOverlayState(), snapshot: initialOverlayState().snapshot,
    actionError: null, activityText: 'Listening', animationSpeed: 3, ariaAlertText: '', ariaStatusText: '', copyStatus: null,
    currentModelText: '', errorLabel: '', expanded: false, haloPose: 'halo', hasVisibleError: false,
    hasVisibleSuccess: false, isBusy: true, isLoading: false, particleCount: 60,
    previewWords: [], ringColors: Array(6).fill('#bdeeff'), statusTone: 'active', documentVisible: true
  };
  const component = h.mount({ initial, light, finished: (generation: number) => completions.push(generation),
    painted: (generation: number) => painted.push(generation) }) as { update(patch: object): void; isPainted(words: object[]): boolean };
  function update(patch: object) { component.update(patch); h.flush(); }
  return { ...h, canvas2d, update, completions, painted, isPainted: component.isPainted, async cleanup() { canvas2d.restore(); await h.cleanup(); } };
}

test('one light loop tracks outward->landed->returning->resting, clears orb, releases shell at rest, delays idle gather, rejects stale completions and writes no DOM per frame', async () => {
  const h = await surface();
  try {
    const dpr = h.window.devicePixelRatio || 1;
    const orbCanvas = h.target.querySelector<HTMLCanvasElement>('.orb-halo canvas.echo-threaded-ring')!;
    const shellCanvas = h.target.querySelector<HTMLCanvasElement>('.orb-halo canvas.shell-light')!;
    const orbHalo = h.target.querySelector('.orb-halo')!;

    // At rest, only the orb canvas holds a backing store; the shell canvas is released at 0x0.
    expect([shellCanvas.width, shellCanvas.height]).toEqual([0, 0]);
    expect(h.frames.size).toBe(1);
    h.frame(0);

    // Zero DOM/attribute writes during frames, and zero style or non-backing-store attribute writes across the whole morph.
    let inFrame = false;
    let frameDomWrites = 0;
    let nonBackingDomWrites = 0;
    const origSetAttr = h.window.Element.prototype.setAttribute;
    h.window.Element.prototype.setAttribute = function (this: Element, name: string, value: string) {
      if (orbHalo.contains(this)) {
        if (inFrame) frameDomWrites++;
        if (name !== 'width' && name !== 'height') nonBackingDomWrites++;
      }
      return origSetAttr.call(this, name, value);
    };
    const tickFrame = (now: number) => {
      inFrame = true;
      try {
        h.frame(now);
      } finally {
        inFrame = false;
      }
    };

    try {
      const orbClearsBefore = h.canvas2d.clearCounts.get(orbCanvas) ?? 0;
      const orbDrawsBefore = h.canvas2d.drawSources.get(orbCanvas)!.length;

      // Outward morph: still one frame loop, orb cleared once, shell sized to 340x56 (* dpr) and kept constant.
      h.update({ shell: { phase: 'outward', generation: 1 } });
      const oldTimers = [...h.timers.values()];
      expect(oldTimers.some((timer) => timer.delay === MORPH_OUTWARD_MS + 32)).toBe(true);
      expect(h.frames.size).toBe(1);
      expect(h.canvas2d.clearCounts.get(orbCanvas)).toBe(orbClearsBefore + 1);
      expect(h.canvas2d.drawCalls.get(orbCanvas)).toEqual([]);
      expect([shellCanvas.width, shellCanvas.height]).toEqual([Math.round(340 * dpr), Math.round(56 * dpr)]);

      // At outward +100 ms (midpoint of 200 ms), straight draws span the size model's w - h and the orb canvas stays untouched.
      const sizeModel = createShellSizeModel('resting', 'active');
      sizeModel.update('outward', 'active', 0, false);
      const midSize = sizeModel.sample(100, { width: 0, height: 0 });
      const expectedStraight = midSize.width - midSize.height;
      tickFrame(100);
      expect(h.frames.size).toBe(1);
      expect(h.canvas2d.drawSources.get(orbCanvas)!.length).toBe(orbDrawsBefore);
      expect([shellCanvas.width, shellCanvas.height]).toEqual([Math.round(340 * dpr), Math.round(56 * dpr)]);
      const midDraws = h.canvas2d.drawCalls.get(shellCanvas)!;
      expect(midDraws.some((d) => d.dw !== undefined && Math.abs(d.dw - expectedStraight / 2) < 1e-6)).toBe(true);
      expect(midDraws.some((d) => d.dw !== undefined && Math.abs(d.dw - expectedStraight) < 1e-6)).toBe(true);

      // Advance to landed at 200 ms: the 256-bin texture equals the cycle on the orb's integrated clock (0.216 s).
      tickFrame(200);
      h.update({ shell: { phase: 'landed', generation: 1 } });
      tickFrame(216);
      expect(h.frames.size).toBe(1);
      expect([shellCanvas.width, shellCanvas.height]).toEqual([Math.round(340 * dpr), Math.round(56 * dpr)]);
      const expectedLanded = (() => {
        const profile = buildProfile(dpr);
        const light = new Float32Array(PILL_BINS * 3);
        const phase = { white: 0, color: 0, gap: 0, stretch: 1 };
        evalCyclePhase(0.216, phase);
        addHighlights(light, PILL_BINS, phase, pair('#bdeeff', [[0, 0, 0], [0, 0, 0]]), 'pill');
        const rgba = new Uint8ClampedArray(PILL_BINS * profile.length * 4);
        fillLightTexture(light, profile, PILL_BINS, profile.length, rgba);
        return rgba;
      })();
      expect(h.canvas2d.lastShellTexture()).toEqual(expectedLanded);

      // Start returning in idle (copy notice ends): stale outward completion timers are rejected,
      // returning uses MORPH_RETURN_MS + 32, shell canvas width stays constant, and the light keeps cycling.
      h.update({
        shell: { phase: 'returning', generation: 2 },
        statusTone: 'idle',
        haloPose: 'rest',
        ringColors: Array(6).fill('#f7f4ef'),
        animationSpeed: 1
      });
      expect([...h.timers.values()].some((timer) => timer.delay === MORPH_RETURN_MS + 32)).toBe(true);
      expect(h.frames.size).toBe(1);
      for (const timer of oldTimers) timer.fn();
      h.flush();
      expect(h.completions).toEqual([]);
      expect(h.frames.size).toBe(1);
      tickFrame(376);
      expect([shellCanvas.width, shellCanvas.height]).toEqual([Math.round(340 * dpr), Math.round(56 * dpr)]);
      expect(h.canvas2d.drawSources.get(orbCanvas)!.length).toBe(orbDrawsBefore);
      tickFrame(536);
      expect(h.frames.size).toBe(1);

      // Entering resting releases the shell canvas to 0x0 and starts the idle gather -> drop sequence on the orb.
      h.update({ shell: { phase: 'resting', generation: 2 } });
      expect([shellCanvas.width, shellCanvas.height]).toEqual([0, 0]);
      expect(h.frames.size).toBe(1);
      // Mid-gather: still animating on the orb canvas (not yet settled at the rest strip).
      tickFrame(536 + ORB_GATHER_MS);
      expect(h.frames.size).toBe(1);
      const expectedRestArc = (() => {
        const profile = buildProfile(dpr);
        const light = new Float32Array(ORB_BINS * 3);
        addRestArc(light, ORB_BINS, 1);
        const rgba = new Uint8ClampedArray(ORB_BINS * profile.length * 4);
        fillLightTexture(light, profile, ORB_BINS, profile.length, rgba);
        return rgba;
      })();
      expect(h.canvas2d.lastTexture()).toEqual(expectedRestArc);
      // After gather + drop: exact rest strip painted and frame loop stops.
      tickFrame(536 + ORB_GATHER_MS + ORB_RISE_MS + 16);
      expect(h.frames.size).toBe(0);
      const expectedRest = (() => {
        const profile = buildProfile(dpr);
        const light = new Float32Array(ORB_BINS * 3);
        fillRestLight(light, ORB_BINS);
        const rgba = new Uint8ClampedArray(ORB_BINS * profile.length * 4);
        fillLightTexture(light, profile, ORB_BINS, profile.length, rgba);
        return rgba;
      })();
      expect(h.canvas2d.lastTexture()).toEqual(expectedRest);

      // Hiding mid-returning still completes the morph via trackShell microtask and stops frames.
      h.update({
        shell: { phase: 'returning', generation: 3 },
        statusTone: 'active',
        haloPose: 'halo',
        ringColors: Array(6).fill('#bdeeff'),
        animationSpeed: 3
      });
      h.update({ documentVisible: false });
      await Promise.resolve();
      h.flush();
      expect(h.frames.size).toBe(0);
      expect(h.completions).toEqual([3]);
    } finally {
      h.window.Element.prototype.setAttribute = origSetAttr;
    }

    expect(frameDomWrites).toBe(0);
    expect(nonBackingDomWrites).toBe(0);
    expect(orbCanvas.getAttribute('style')).toBeNull();
    expect(shellCanvas.getAttribute('style')).toBeNull();
    expect(orbHalo.getAttribute('style')).toBeNull();

    await h.unmount();
    expect(h.timers.size).toBe(0);
    expect(h.canvas2d.created.every((c) => c.width === 0 && c.height === 0)).toBe(true);
  } finally { await h.cleanup(); }
});

// The active cycle at an exact clock and core boost, as the orb or landed pill paints it.
function cycleTexture(shape: 'orb' | 'pill', clockSeconds: number, dpr: number, boost = 0) {
  const bins = shape === 'orb' ? ORB_BINS : PILL_BINS;
  const profile = buildProfile(dpr);
  const light = new Float32Array(bins * 3);
  const phase = { white: 0, color: 0, gap: 0, stretch: 1 };
  evalCyclePhase(clockSeconds, phase);
  addHighlights(light, bins, phase, pair('#bdeeff', [[0, 0, 0], [0, 0, 0]]), shape);
  const out = new Uint8ClampedArray(bins * profile.length * 4);
  fillLightTexture(light, profile, bins, profile.length, out, 1 + boost);
  return out;
}

// Speech can lift colour and alpha, keeping white centres and transparent texels exact.
function voiceBoost(actual: Uint8ClampedArray, base: Uint8ClampedArray) {
  let violations = 0, sum = 0, baseSum = 0, saturated = 0;
  for (let k = 0; k < base.length; k += 4) {
    for (let c = k; c < k + 3; c++) {
      if (actual[c] < base[c] || actual[c] > Math.ceil((255 + base[c]) / 2)) violations++;
    }
    if (actual[k + 3] < base[k + 3]) violations++;
    if (!base[k + 3] && (actual[k] || actual[k + 1] || actual[k + 2] || actual[k + 3])) violations++;
    if (base[k + 3] === 255) saturated++;
    sum += actual[k + 3];
    baseSum += base[k + 3];
  }
  return { violations, ratio: sum / baseSum, saturated };
}

test('voice brightens the moving light in proportion, keeps colour and phase in both shapes, and returns to the unboosted cycle', async () => {
  const light = { level: null as number | null };
  const h = await surface(light);
  try {
    const dpr = h.window.devicePixelRatio || 1;
    const orb = () => h.canvas2d.lastTexture()!;
    const shell = () => h.canvas2d.lastShellTexture()!;
    // The painter integrates its clock per frame, so expectations accumulate the same steps.
    let now = 0, clock = 0;
    const through = (end: number) => { while (now < end) { now += 16; clock += 16 / 1000; h.frame(now); } };

    // Reduced motion stays the static light whatever the level.
    light.level = 1;
    h.update({ reducedMotion: true });
    const still = (() => {
      const profile = buildProfile(dpr);
      const buf = new Float32Array(ORB_BINS * 3);
      addHighlights(buf, ORB_BINS, STILL_PHASE, pair('#bdeeff', [[0, 0, 0], [0, 0, 0]]), 'orb');
      const out = new Uint8ClampedArray(ORB_BINS * profile.length * 4);
      fillLightTexture(buf, profile, ORB_BINS, profile.length, out);
      return out;
    })();
    expect(orb()).toEqual(still);
    expect(h.frames.size).toBe(0);
    h.update({ reducedMotion: false });
    light.level = null;
    h.frame(0);
    through(16);
    expect(orb()).toEqual(cycleTexture('orb', clock, dpr));

    // Louder input brightens more; the core stays saturated and the cycle keeps its clock.
    light.level = 0.5;
    through(32);
    const target = 0.65 * Math.sqrt(0.5);
    expect(orb()).toEqual(cycleTexture('orb', clock, dpr, target * (1 - Math.exp(-16 / 20))));
    const rising = voiceBoost(orb(), cycleTexture('orb', clock, dpr));
    through(160);
    const half = voiceBoost(orb(), cycleTexture('orb', clock, dpr));
    light.level = 1;
    through(320);
    const held = 0.65 + (target * (1 - Math.exp(-144 / 20)) - 0.65) * Math.exp(-160 / 20);
    expect(orb()).toEqual(cycleTexture('orb', clock, dpr, held));
    const full = voiceBoost(orb(), cycleTexture('orb', clock, dpr));
    expect(rising.violations + half.violations + full.violations).toBe(0);
    expect(rising.ratio).toBeGreaterThan(1);
    expect(rising.ratio).toBeLessThan(half.ratio);
    expect(full.saturated).toBeGreaterThan(0);
    expect(half.ratio).toBeGreaterThan(1.15);
    expect(full.ratio).toBeGreaterThan(half.ratio);

    // Quiet returns smoothly, then exactly to the unboosted cycle.
    light.level = 0;
    through(336);
    expect(orb()).toEqual(cycleTexture('orb', clock, dpr, held * Math.exp(-16 / 30)));
    const falling = voiceBoost(orb(), cycleTexture('orb', clock, dpr));
    expect(falling.violations).toBe(0);
    expect(falling.ratio).toBeGreaterThan(1.1);
    expect(falling.ratio).toBeLessThan(full.ratio);
    through(1000);
    expect(orb()).toEqual(cycleTexture('orb', clock, dpr));
    const glow = h.target.querySelector<HTMLCanvasElement>('.voice-glow')!;
    expect(h.canvas2d.clearCounts.get(glow)).toBe(1);
    const silent = h.canvas2d.glowUploads();
    through(1040);
    expect(h.canvas2d.glowUploads()).toBe(silent);
    expect(h.canvas2d.clearCounts.get(glow)).toBe(1);

    // A cleared level drops the boost on the next frame.
    light.level = 1;
    through(1100);
    expect(orb()).toEqual(cycleTexture('orb', clock, dpr, 0.65 * (1 - Math.exp(-64 / 20))));
    light.level = null;
    through(1116);
    expect(orb()).toEqual(cycleTexture('orb', clock, dpr));

    // The live preview pill keeps the pulse through its morph without a reset and pulses once landed.
    light.level = 1;
    h.update({ shell: { phase: 'outward', generation: 1 } });
    through(1324);
    h.update({ shell: { phase: 'landed', generation: 1 } });
    through(1340);
    const landed = voiceBoost(shell(), cycleTexture('pill', clock, dpr));
    expect(landed.violations).toBe(0);
    expect(landed.saturated).toBeGreaterThan(0);
    expect(shell()).toEqual(cycleTexture('pill', clock, dpr, 0.65 * (1 - Math.exp(-224 / 20))));
    light.level = 0;
    through(2000);
    expect(shell()).toEqual(cycleTexture('pill', clock, dpr));
    expect(h.canvas2d.glow()).toBeNull();
    expect(h.canvas2d.glowImages.size).toBe(1);
    expect(h.frames.size).toBe(1);
  } finally { await h.cleanup(); }
});

test('preview batches geometry reads, moves the caret by transform, then sleeps and rejects stale observers', async () => {
  const h = await surface();
  let reads = 0;
  const resize: (() => void)[] = [], mutations: (() => void)[] = [];
  h.install('ResizeObserver', class { constructor(fn: () => void) { resize.push(fn); } observe() {} disconnect() {} });
  h.install('MutationObserver', class { constructor(fn: () => void) { mutations.push(fn); } observe() {} disconnect() {} });
  const prototype = h.window.HTMLElement.prototype;
  const original = prototype.getBoundingClientRect;
  prototype.getBoundingClientRect = function() {
    reads++;
    return { left: 0, top: 0, width: 50, height: 18, bottom: 18, right: 50, x: 0, y: 0, toJSON() {} } as any;
  };
  const contentStyleObserver = new h.window.MutationObserver(() => {});
  try {
    // Content mounts during outward and stays mounted through landed without remounting or remeasuring.
    h.update({ shell: { phase: 'outward', generation: 1 }, previewText: 'first words', previewWords: [
      { id: 'one', text: 'first', arrivedAt: 0, revealDelayMs: 0, revealDurationMs: 60, chunkOrdinal: 0 },
      { id: 'two', text: 'words', arrivedAt: 0, revealDelayMs: 72, revealDurationMs: 60, chunkOrdinal: 0 }
    ] });
    const main = h.target.querySelector('main')!;
    const pillDuringOutward = h.target.querySelector('[data-preview-pill]');
    const clipLayer = pillDuringOutward!.parentElement!;
    expect(clipLayer.parentElement!.matches('[data-morph-shell]')).toBeTrue();
    expect(clipLayer.querySelector('.outline-particles')).not.toBeNull();
    expect(clipLayer.previousElementSibling!.matches('canvas.voice-glow[aria-hidden="true"]')).toBeTrue();
    const clip = h.target.querySelector('[data-preview-clip]') as any;
    const content = h.target.querySelector('[data-preview-content]') as any;
    contentStyleObserver.observe(content, { attributes: true, attributeFilter: ['style'] });
    const words = [...h.target.querySelectorAll<any>('[data-preview-word]')];
    const reveals = words.map((word) => {
      const matches = [...word.querySelectorAll('.preview-reveal')];
      expect(matches).toHaveLength(1);
      return matches[0];
    });
    const trails = words.map((word) => word.querySelector('.preview-trail'));
    expect(words.map((word) => word.textContent)).toEqual(['first', 'words']);
    expect(content?.textContent?.trim()).toBe('first words');
    expect(words.every((word) => !word.hasAttribute('data-text'))).toBe(true);
    expect(reveals.map((reveal) => [reveal.getAttribute('aria-hidden'), reveal.getAttribute('data-text'), reveal.textContent])).toEqual([
      ['true', 'first', ''],
      ['true', 'words', '']
    ]);
    expect(reveals.every((reveal, i) => reveal.nextElementSibling === trails[i])).toBe(true);
    expect(trails.map((trail) => [trail?.getAttribute('aria-hidden'), trail?.getAttribute('data-text'), trail?.textContent])).toEqual([
      ['true', 'first', ''],
      ['true', 'words', '']
    ]);
    expect(words.map((word) => [word.style.getPropertyValue('--reveal-duration'), word.style.getPropertyValue('--reveal-delay')])).toEqual([
      ['60ms', '0ms'],
      ['60ms', '72ms']
    ]);
    h.frame(0);
    const measured = reads;
    expect(measured).toBeGreaterThan(0);
    expect(contentStyleObserver.takeRecords()).toHaveLength(1);
    expect(content.style.transform).toBe('translateY(0px)');
    expect(content.style.getPropertyValue('--preview-offset')).toBe('');
    h.update({ shell: { phase: 'landed', generation: 1 } });
    expect(h.target.querySelector('[data-preview-pill]')).toBe(pillDuringOutward);
    expect([...h.target.querySelectorAll('[data-preview-word]')]).toEqual(words);
    const caret = h.target.querySelector('[data-preview-caret]') as any;
    h.frame(30);
    expect(reads).toBe(measured);
    expect(contentStyleObserver.takeRecords()).toHaveLength(0);
    expect(caret.style.transform).toContain('translate');
    expect(caret.style.left).toBe(''); expect(caret.style.top).toBe('');
    Object.defineProperty(clip, 'clientHeight', { configurable: true, value: 36 });
    resize.forEach(fn => fn()); resize.forEach(fn => fn());
    mutations.forEach(fn => fn());
    expect(reads).toBe(measured);
    h.frame(60); expect(reads).toBeGreaterThan(measured);
    expect(contentStyleObserver.takeRecords()).toHaveLength(1);
    expect(content.style.transform).toBe('translateY(18px)');
    h.update({ documentVisible: false }); expect(h.frames.size).toBe(0);
    expect(main.getAttribute('data-visual-paused')).toBe('true');
    expect(h.target.querySelectorAll('.preview-word-suspended')).toHaveLength(2);
    const drawsWhileHidden = h.canvas2d.draws(h.target);
    h.frame(90);
    expect(h.canvas2d.draws(h.target)).toBe(drawsWhileHidden);
    h.update({ documentVisible: true });
    expect(main.getAttribute('data-visual-paused')).toBe('false');
    expect(h.target.querySelectorAll('.preview-word-suspended')).toHaveLength(0);
    expect(words[1].style.getPropertyValue('--reveal-delay')).toBe('-18ms');
    expect(words[1].classList.contains('preview-word-settled')).toBe(false);
    expect([...h.target.querySelectorAll('[data-preview-word]')]).toEqual(words);
    expect([...h.target.querySelectorAll('.preview-reveal')]).toEqual(reveals);
    expect([...h.target.querySelectorAll('.preview-trail')]).toEqual(trails);
    h.update({ documentVisible: false }); expect(h.frames.size).toBe(0);
    const drawsWhileHiddenAgain = h.canvas2d.draws(h.target);
    h.frame(500);
    expect(h.canvas2d.draws(h.target)).toBe(drawsWhileHiddenAgain);
    h.update({ documentVisible: true });
    expect(h.target.querySelectorAll('.preview-word-settled')).toHaveLength(2);
    expect([...h.target.querySelectorAll('.preview-reveal')]).toEqual(reveals);
    expect([...h.target.querySelectorAll('.preview-trail')]).toEqual(trails);
    const drawsAfterVisible = h.canvas2d.draws(h.target);
    h.frame(500);
    // The outline canvas painter remains active; the caret stops after its final fade.
    expect(h.frames.size).toBe(1);
    expect(h.canvas2d.draws(h.target)).toBeGreaterThan(drawsAfterVisible);
    const drawsBeforeReduce = h.canvas2d.draws(h.target);
    h.update({ reducedMotion: true });
    expect(h.frames.size).toBe(0);
    const drawsAfterReduce = h.canvas2d.draws(h.target);
    expect(drawsAfterReduce).toBeGreaterThan(drawsBeforeReduce);
    h.frame(550);
    expect(h.canvas2d.draws(h.target)).toBe(drawsAfterReduce);
    expect(h.target.querySelectorAll('.preview-word-settled')).toHaveLength(2);
    h.update({ shell: { phase: 'returning', generation: 2 } });
    expect(h.target.querySelector('[data-preview-pill]')).toBeNull();
    h.update({ previewText: '', previewWords: [], shell: { phase: 'resting', generation: 2 } });
    resize.forEach(fn => fn()); mutations.forEach(fn => fn()); h.frame(600);
    expect(h.target.querySelectorAll('[data-preview-word]')).toHaveLength(0);
    expect(h.target.querySelectorAll('.preview-reveal')).toHaveLength(0);
    expect(h.target.querySelectorAll('.preview-trail')).toHaveLength(0);
    expect(h.target.querySelector('[data-preview-caret]')).toBeNull(); expect(h.frames.size).toBe(0);
  } finally { contentStyleObserver.disconnect(); prototype.getBoundingClientRect = original; await h.cleanup(); }
});

/** A landed preview of two words in boxes and styles that the test changes. */
async function paintedSurface(reducedMotion: boolean) {
  const h = await surface();
  const view = { pill: 1, word: 1, reveal: 'block', face: 'block', glyph: 1, transform: 'none', content: undefined as string | undefined, visibility: 'visible', left: 0, top: 0, height: 18, clip: 0, looks: 0 };
  const proto = h.window.HTMLElement.prototype;
  proto.getBoundingClientRect = function() {
    const words = [...h.target.querySelectorAll('[data-preview-word]')], i = words.indexOf(this);
    const box = i < 0 ? { left: 0, top: view.clip, width: 296, height: 36 }
      : { left: view.left + i * 50, top: view.clip + view.top, width: 40, height: view.height };
    return { ...box, right: box.left + box.width, bottom: box.top + box.height, x: 0, y: 0, toJSON() {} } as any;
  };
  Object.defineProperties(proto, { clientWidth: { configurable: true, get: () => 296 }, clientHeight: { configurable: true, get: () => 36 },
    offsetTop: { configurable: true, get(this: Element) { return this.matches('[data-preview-word]') ? view.top : 0; } } });
  h.install('getComputedStyle', (node: Element, pseudo?: string) => {
    const isGlyph = node.matches('.preview-reveal');
    if (pseudo) view.looks++;
    return { display: pseudo ? view.face : isGlyph ? view.reveal : 'block', lineHeight: '18px', overflow: node.matches('[data-preview-clip]') ? 'hidden' : 'visible',
      visibility: pseudo ? view.visibility : 'visible', transform: isGlyph ? view.transform : 'none',
      opacity: String(pseudo ? view.glyph : node.matches('[data-preview-pill]') ? view.pill
        : node.matches('[data-word-id="casa"]') ? view.word : 1),
      content: pseudo ? view.content ?? JSON.stringify(node.getAttribute('data-text')) : 'normal' };
  });
  const fonts = new h.window.EventTarget();
  Object.defineProperty(h.window.document, 'fonts', { value: fonts });
  // The browser reports a mutation before the next frame.
  const mutations = new Set<() => void>();
  h.install('MutationObserver', class { constructor(private fn: () => void) {} observe() { mutations.add(this.fn); } disconnect() { mutations.delete(this.fn); } });
  const resizes = new Set<() => void>();
  h.install('ResizeObserver', class { constructor(private fn: () => void) {} observe() { resizes.add(this.fn); } disconnect() { resizes.delete(this.fn); } });
  const words = ['amber', 'casa'].map(text => ({ id: text, text, arrivedAt: 0, revealDelayMs: 0, revealDurationMs: 0, chunkOrdinal: 0 }));
  h.update({ reducedMotion, documentVisible: true, shell: { phase: 'landed', generation: 1 }, placement: 1,
    previewText: 'amber casa', previewWords: words });
  return { ...h, view, fonts, words, mutated() { mutations.forEach(fn => fn()); }, resized() { resizes.forEach(fn => fn()); } };
}

// Keep: the text goes out on this report, so it needs two frames in a row in which every visible word is there in full. One
// good frame, or two that differ, prove nothing.
test('a finished text is reported once, after two matching frames of legible words', async () => {
  for (const reducedMotion of [false, true]) {
    const h = await paintedSurface(reducedMotion);
    try {
      h.frame(16); h.frame(32);
      expect(h.painted).toEqual([]);
      if (reducedMotion) expect(h.frames.size).toBe(0);
      let now = 32, generation = 0;
      const frame = () => h.frame(now += 16);
      h.update({ awaitingPaint: ++generation });
      frame();
      expect(h.painted).toEqual([]);
      frame(); frame();
      expect(h.painted).toEqual([1]);
      if (reducedMotion) expect(h.frames.size).toBe(0);

      const good = { ...h.view };
      for (const bad of [{ pill: 0.9 }, { glyph: 0.5 }, { word: 0 }, { pill: 0.97, word: 0.97 }, { reveal: 'none' }, { face: 'none' }, { transform: 'matrix(1, 0, 0, 1, -12, 0)' }, { content: 'none' },
        { content: '"caza"' }, { visibility: 'hidden' }, { left: 280 }, { top: 30 }, { top: 40 },
        // The last row is above the clip, or its edge cuts through it, also when it ends a word of three rows.
        { top: -30 }, { top: -9 }, { top: -45, height: 54 }, { height: 0 }]) {
        h.painted.length = 0;
        h.update({ awaitingPaint: ++generation });
        frame();
        Object.assign(h.view, bad);
        frame(); frame(); frame();
        expect([bad, h.painted]).toEqual([bad, []]);
        Object.assign(h.view, good);
        frame();
        expect([bad, h.painted]).toEqual([bad, []]);
        frame();
        expect([bad, h.painted]).toEqual([bad, [generation]]);
      }

      // The first rows of a long word have scrolled out, and its end is there to read.
      h.painted.length = 0;
      Object.assign(h.view, { top: -18, height: 54 });
      h.update({ awaitingPaint: ++generation });
      frame(); frame();
      expect(h.painted).toEqual([generation]);
      Object.assign(h.view, good);

      // Another place, another window and other words each start the count again. A window that still moves counts for nothing.
      h.painted.length = 0;
      h.update({ awaitingPaint: ++generation });
      frame();
      h.view.left = 8;
      frame();
      expect(h.painted).toEqual([]);
      h.update({ placement: undefined });
      frame(); frame(); frame();
      expect(h.painted).toEqual([]);
      h.update({ placement: 2 });
      frame();
      h.update({ previewText: 'amber', previewWords: h.words.slice(0, 1) });
      frame();
      expect(h.painted).toEqual([]);
      frame();
      expect(h.painted).toEqual([generation]);

      h.update({ awaitingPaint: ++generation });
      frame();
      h.update({ awaitingPaint: undefined });
      frame(); frame();
      expect(h.painted).toHaveLength(1);
    } finally { await h.cleanup(); }
  }
});

// Keep: a text that the user reads already costs no frame, so this answer must be no for everything that is not on screen as it is.
test('words count as painted only where and as the last frame showed them', async () => {
  const h = await paintedSurface(false);
  let now = 0;
  const frame = () => h.frame(now += 16);
  try {
    expect(h.isPainted(h.words)).toBeFalse();
    frame();
    expect(h.isPainted(h.words)).toBeTrue();
    expect(h.isPainted(h.words.slice(0, 1))).toBeFalse();
    for (const other of [{ id: 'caza' }, { text: 'caza' }, { separator: '\n' }, { trailing: ' ' }]) {
      expect(h.isPainted([h.words[0], { ...h.words[1], ...other }])).toBeFalse();
    }
    for (const hidden of [{ pill: 0 }, { word: 0 }, { reveal: 'none' }, { face: 'none' }]) {
      Object.assign(h.view, hidden);
      expect([hidden, h.isPainted(h.words)]).toEqual([hidden, false]);
      Object.assign(h.view, { pill: 1, word: 1, reveal: 'block', face: 'block' });
      expect(h.isPainted(h.words)).toBeTrue();
    }
    h.update({ placement: 2 });
    expect(h.isPainted(h.words)).toBeFalse();
    h.update({ placement: 1 });
    expect(h.isPainted(h.words)).toBeTrue();

    // A font that arrives can move every word, and a notice hides them all.
    for (const change of [() => h.fonts.dispatchEvent(new h.window.Event('loadingdone')),
      () => { h.update({ copyNotice: 'Copied' }); h.update({ copyNotice: '' }); },
      () => { h.update({ documentVisible: false }); h.update({ documentVisible: true }); }]) {
      change();
      expect(h.isPainted(h.words)).toBeFalse();
      frame();
      expect(h.isPainted(h.words)).toBeTrue();
    }

    // Whatever stands elsewhere now was not seen there, and nothing counts that a frame showed in part, in motion or struck out.
    for (const moved of [{ left: 8 }, { top: 9 }, { clip: 4 }, { height: 17 }]) {
      const { looks: _, ...before } = h.view;
      Object.assign(h.view, moved);
      expect([moved, h.isPainted(h.words)]).toEqual([moved, false]);
      Object.assign(h.view, before);
      expect(h.isPainted(h.words)).toBeTrue();
    }
    for (const bad of [{ transform: 'matrix(1, 0, 0, 1, -12, 0)' }, { glyph: 0.5 }, { visibility: 'hidden' }, { top: -30 }, { top: -9 }]) {
      const { looks: _, ...before } = h.view;
      Object.assign(h.view, bad);
      h.mutated();
      frame();
      Object.assign(h.view, before);
      expect([bad, h.isPainted(h.words)]).toEqual([bad, false]);
      h.mutated();
      frame();
      expect([bad, h.isPainted(h.words)]).toEqual([bad, true]);
    }
    h.update({ previewWords: h.words.map(word => ({ ...word, outgoing: true })) });
    expect(h.isPainted(h.words)).toBeFalse();
    h.update({ previewWords: h.words });

    // A clip that moves and comes back between two frames was seen in the other place.
    h.view.clip = 4;
    h.resized();
    h.view.clip = 0;
    expect(h.isPainted(h.words)).toBeFalse();
    frame();
    expect(h.isPainted(h.words)).toBeTrue();

    const late = [h.words[0], { ...h.words[1], id: 'late', arrivedAt: now, revealDurationMs: 60 }];
    h.update({ previewWords: late });
    h.mutated();
    frame();
    expect(h.isPainted(late)).toBeFalse();
    for (let i = 0; i < 6; i++) frame();
    expect(h.isPainted(late)).toBeTrue();

    // The caret still fades for some frames. None of them looks at every word again.
    const { looks } = h.view;
    for (let i = 0; i < 5; i++) frame();
    expect(h.view.looks).toBe(looks);
    expect(h.isPainted(late)).toBeTrue();
    expect(h.view.looks).toBeGreaterThan(looks);
  } finally { await h.cleanup(); }
});

test('the mounted overlay waits for the corrected word’s original wipe before reporting it visible', async () => {
  const h = await overlay();
  const proto = h.window.HTMLElement.prototype;
  const original = proto.getBoundingClientRect;
  proto.getBoundingClientRect = function() {
    return { left: 0, top: 0, width: 32, height: 18, bottom: 18, right: 32, x: 0, y: 0, toJSON() {} } as any;
  };
  const words = () => [...h.target.querySelectorAll<import('happy-dom').HTMLElement>('[data-preview-word]')];
  const send = (ordinal: number) => h.send({ type: 'partial_transcript_changed', projection: {
    dictationId: 'live', phase: 'active', eligible: true, ordinal, changedWords: [],
    text: 'We should leave by the end of the ' + (ordinal ? 'night' : 'light'),
    corrections: ordinal ? { tailStart: 0, baseOrdinal: 0, edits: [{ start: 34, end: 39, fromStart: 34, fromEnd: 39 }] }
      : { tailStart: 0, edits: [] }
  } });
  try {
    await h.state('recording');
    await send(0);
    const clip = h.target.querySelector('[data-preview-clip]')!;
    Object.defineProperties(clip, { clientHeight: { value: 36 }, clientWidth: { value: 296 } });
    const before = words();
    for (const node of before) Object.defineProperty(node, 'offsetHeight', { value: 18 });
    const caret = h.target.querySelector('[data-preview-caret]');
    h.frame(165);
    await send(1);
    const night = words().at(-1)!;
    Object.defineProperty(night, 'offsetHeight', { value: 18 });
    expect(night.textContent).toBe('night');
    expect(night.classList.contains('preview-word-settled')).toBeFalse();
    expect(night.style.getPropertyValue('--reveal-delay')).toBe('243ms');
    expect(words()[7]).toBe(before[7]);
    expect(h.target.querySelector('[data-preview-caret]')).toBe(caret);
    for (const [id, timer] of h.timers) if (timer.delay === 232) { h.timers.delete(id); timer.fn(); }
    h.flush();
    h.frame(407);
    expect(night.classList.contains('preview-replaced')).toBeFalse();
    h.frame(409);
    expect(night.classList.contains('preview-replaced')).toBeTrue();
    expect(night.style.getPropertyValue('--reveal-delay')).toBe('243ms');
    expect(words().at(-1)).toBe(night);
  } finally { proto.getBoundingClientRect = original; await h.cleanup(); }
});

test('replacement motion keeps stable nodes and caret, and stops on notices or reduced motion', async () => {
  const h = await surface();
  let preview = emptyPreview;
  const update = (ordinal: number, text: string, changedWords: { start: number; end: number }[]) => {
    preview = reduceOverlayPreview(preview, { type: 'partial_transcript_changed', projection: {
      dictationId: 'live', ordinal, text, changedWords, phase: 'active', eligible: true
    } });
    h.update({ previewText: preview.text, previewWords: preview.words });
  };
  const nodes = () => [...h.target.querySelectorAll('[data-preview-word]')];
  const animated = () => [...h.target.querySelectorAll('.preview-replaced')].map(el => el.textContent);
  const caret = () => h.target.querySelector('[data-preview-caret]');
  try {
    h.update({ shell: { phase: 'landed', generation: 1 } });
    update(0, 'one two three four five', []);
    h.frame(70);
    const words = nodes(), edge = caret();
    expect(edge).not.toBeNull();
    update(1, 'one Two three Four five', [{ start: 4, end: 7 }, { start: 14, end: 18 }]);
    expect(animated()).toEqual(['Two', 'Four']);
    for (const i of [0, 2, 4]) expect(nodes()[i]).toBe(words[i]);
    expect(caret()).toBe(edge);
    const revised = nodes();
    h.frame(85);
    update(2, preview.text, [{ start: 4, end: 7 }, { start: 14, end: 18 }]);
    h.update({ warningText: 'Recording stops soon.' });
    expect(nodes()).toEqual(revised);
    expect(caret()).toBe(edge);
    h.update({ transcriptionNotice: 'Retrying' });
    expect(animated()).toEqual([]);
    h.update({ transcriptionNotice: '' });
    expect(nodes()).toEqual(revised);
    expect(caret()).toBe(edge);
    expect(animated()).toEqual([]);
    update(3, 'one  <Echo> three Four five ', [{ start: 5, end: 11 }]);
    expect(h.target.querySelector('[data-preview-content]')?.textContent).toBe(preview.text);
    expect(animated()).toEqual(['<Echo>']);
    h.update({ reducedMotion: true });
    expect(animated()).toEqual([]);
    expect(caret()).toBeNull();
    expect(h.target.querySelectorAll('.preview-word-settled')).toHaveLength(5);
    h.update({ reducedMotion: false });
    expect(animated()).toEqual([]);
    h.update({ documentVisible: false });
    update(4, 'one two THREE Four five', [{ start: 8, end: 13 }]);
    h.update({ documentVisible: true });
    expect(animated()).toEqual([]);
    update(5, 'one two three four five', []);
    expect(animated()).toEqual([]);
  } finally { await h.cleanup(); }
});

// Keep: the real stylesheets on the intact surface show every message Echo writes in one colour and dictated
// words in white, with and without increased contrast. A signed build proves the painted pixels.
test.each([['normal', false], ['increased', true]] as const)('%s contrast colours every overlay message and no transcript, correction, setting or control', async (_label, moreContrast) => {
  const h = await surface();
  for (const name of ['overlay-shell', 'overlay-details']) {
    const css = readFileSync(new URL(`../src/lib/ui/overlay/${name}.css`, import.meta.url), 'utf8');
    const style = h.window.document.createElement('style');
    // happy-dom never matches prefers-contrast, so apply that block directly.
    style.textContent = moreContrast ? css.replaceAll('@media (prefers-contrast: more)', '@media all') : css;
    h.window.document.head.append(style);
  }
  const color = (node: Element) => h.window.getComputedStyle(node).color.toLowerCase();
  const dictated = ['alpha', 'bravo', 'charlie delta', 'echo foxtrot'];
  const [first, second, transcript, unsaved] = dictated;
  const preview = reduceOverlayPreview(emptyPreview, { type: 'partial_transcript_changed', projection: {
    dictationId: 'live', ordinal: 0, text: `${first} ${second}`, changedWords: [], phase: 'active', eligible: true
  } });
  const previewWords = preview.words.map((word, index) => ({ ...word, outgoing: index === 1 }));
  const idle = { ...initialOverlayState().snapshot, activeShortcut: 'Synthetic key' };
  const rest = {
    expanded: true, shell: { phase: 'resting', generation: 1 }, isBusy: false, isLoading: false, hasVisibleError: false,
    hasVisibleSuccess: false, actionError: null, errorLabel: '', activityText: '', actions: {}, unsaved: [], recoveryNotice: '',
    copyNotice: '', transcriptionNotice: '', warningText: '', copyStatus: null, previewText: '', previewWords: [],
    currentModelText: 'Synthetic model', snapshot: idle, statusTone: 'idle'
  };
  const compact = { expanded: false, shell: { phase: 'landed', generation: 1 }, previewText: preview.text, previewWords };
  const recovery = { id: 1, count: 2, secondsRemaining: 30 };
  const done = { ...idle, state: 'done' };
  // Each state lists how many message elements it shows.
  const states: [string, object, number][] = [
    ['countdown over preview', { ...compact, warningText: 'Synthetic countdown' }, 1],
    ['compact notice', { ...compact, recoveryNotice: 'Synthetic notice' }, 1],
    ['countdown over repeat notice', { warningText: 'Synthetic countdown', copyNotice: 'Synthetic repeat' }, 2],
    ['interrupted', { actions: { recovery: { ...recovery, interrupted: true } } }, 3],
    ['unsaved', { unsaved: [{ id: 'u', text: unsaved }] }, 1],
    ['local failure', { actions: { recovery }, snapshot: { ...idle, transcriptionSource: 'local' } }, 3],
    ['transcription notice', { transcriptionNotice: 'Synthetic piece notice' }, 1],
    ['error', { hasVisibleError: true, actionError: 'Synthetic failure' }, 2],
    ['transcript', { hasVisibleSuccess: true, copyStatus: 'Synthetic result', snapshot: { ...done, lastTranscript: { id: 't', text: transcript } } }, 1],
    ['success without text', { hasVisibleSuccess: true, snapshot: done }, 2],
    ['activity', { isBusy: true, activityText: 'Synthetic activity', snapshot: { ...idle, state: 'recording' } }, 2],
    ['finishing', { actions: { pendingJob: 1 } }, 1],
    ['idle', {}, 1]
  ];
  try {
    const seen = new Set<string>();
    for (const [state, patch, count] of states) {
      h.update({ ...rest, ...patch });
      const shown = [...h.target.querySelectorAll('.overlay *')].filter(node =>
        !node.closest('expanded' in patch ? '.sr-only, .detail' : '.sr-only')
        && [...node.childNodes].some(child => child.nodeType === 3 && child.textContent?.trim()));
      const messages = shown.filter(node => !node.closest('button, dl') && !dictated.includes(node.textContent.trim()));
      expect([state, messages.length]).toEqual([state, count]);
      seen.add(messages.map(node => node.textContent).join('|'));
      for (const node of shown) {
        const words = dictated.includes(node.textContent.trim());
        const expected = messages.includes(node) ? '#9fd8ff' : node.matches('.preview-outgoing') ? '#ffaaa8' : words ? '#fff' : 'neutral';
        const actual = color(node);
        expect([state, node.textContent, Boolean(node.closest('.system-message')), expected === 'neutral' && actual !== '#9fd8ff' ? 'neutral' : actual])
          .toEqual([state, node.textContent, messages.includes(node), expected]);
      }
      const text = h.target.querySelector('textarea');
      expect([state, text && [text.value, color(text), text.closest('.system-message')]])
        .toEqual([state, state === 'unsaved' ? [unsaved, '#fff', null] : null]);
    }
    // Every state rendered its own messages.
    expect(seen.size).toBe(states.length);
  } finally { await h.cleanup(); }
});

// Keep: warning-only layers mirror the orb canvas shape; host renders and traces verify colour and compositing.
test('warning layers share geometry and mount only during warnings', async () => {
  const h = await surface();
  try {
    expect(h.target.querySelector('.orb-halo > canvas.echo-threaded-ring')).not.toBeNull();
    expect(h.target.querySelector('.orb-halo .warning-light')).toBeNull();
    expect(h.target.querySelector('.orb-halo .warning-base')).toBeNull();
    h.update({ statusTone: 'warning', ringColors: Array(6).fill('#ff5b64') });
    h.frame(0); h.frame(16);
    const base = h.target.querySelector<HTMLCanvasElement>('.orb-halo canvas.warning-base')!;
    const bright = h.target.querySelector<HTMLCanvasElement>('.orb-halo .warning-light canvas.echo-threaded-ring')!;
    const brightShell = h.target.querySelector<HTMLCanvasElement>('.orb-halo .warning-light canvas.shell-light')!;
    expect(base).not.toBeNull(); expect(bright).not.toBeNull(); expect(brightShell).not.toBeNull();
    expect(base.width).toBeGreaterThan(0);
    expect(base.width).toBe(bright.width);
    expect(base.height).toBe(bright.height);
    expect(h.canvas2d.drawSources.get(base)?.at(-1)).toBe(bright);
    expect(h.canvas2d.fillRects.get(base)?.at(-1)).toEqual({
      fillStyle: WARNING_BASE_COLOR, op: 'source-in', width: base.width, height: base.height
    });
    expect(h.frames.size).toBe(1);
    expect(h.target.querySelector('main')!.style.getPropertyValue('--warning-delay')).toBe('');
    h.update({ reducedMotion: true }); expect(h.frames.size).toBe(0);
    for (const statusTone of ['loading', 'success', 'error']) {
      h.update({ statusTone, reducedMotion: false });
      expect(h.target.querySelector('.orb-halo > canvas.echo-threaded-ring')).not.toBeNull();
      expect(h.target.querySelector('.orb-halo .warning-base')).toBeNull();
      expect(h.target.querySelector('.orb-halo .warning-light')).toBeNull();
    }
    expect(base.width).toBe(0);
    expect(base.height).toBe(0);
  } finally { await h.cleanup(); }
});

// Keep: intact app tone changes must repaint a suppressed orb light without any frame.
test.each(['handsFree', 'transcribing'] as const)('reduced motion paints the target colour on transition to %s', async (target) => {
  const h = await overlay();
  try {
    h.reduced(true);
    await h.send({ type: 'partial_transcript_changed', projection: {
      dictationId: 'a', ordinal: -1, text: '', eligible: false, phase: 'active'
    } });
    await h.state('recording');
    if (target === 'transcribing') {
      await h.send({ type: 'recording_progress', intentId: 'a', sessionId: 's', elapsedMs: 540000, limitMs: 600000 });
      expect(h.target.querySelector('main')?.getAttribute('data-tone')).toBe('warning');
      await h.state('transcribing');
    } else {
      await h.send({ type: 'hands_free_changed', active: true });
    }
    expect(h.target.querySelector('.orb-halo canvas.echo-threaded-ring')).not.toBeNull();
    const expectedHex = target === 'handsFree' ? '#ffd18a' : '#c9b8ff';
    const dpr = h.window.devicePixelRatio || 1;
    const profile = buildProfile(dpr);
    const light = new Float32Array(ORB_BINS * 3);
    addHighlights(light, ORB_BINS, STILL_PHASE, pair(expectedHex, [[0, 0, 0], [0, 0, 0]]), 'orb');
    const expected = new Uint8ClampedArray(ORB_BINS * profile.length * 4);
    fillLightTexture(light, profile, ORB_BINS, profile.length, expected);
    expect(h.canvas2d.lastTexture()).toEqual(expected);
    expect(h.frames.size).toBe(0);
  } finally { await h.cleanup(); }
});

// Keep: idle -> active lifts the rest arc before splitting, and hidden terminal feedback restarts at CYCLE_ENTRY_S and expires without frames.
test('idle to active lifts the rest arc and hidden terminal feedback expires without frames', async () => {
  const h = await overlay();
  const expectedFrameTexture = (hex: string, clockSeconds: number) => {
    const dpr = h.window.devicePixelRatio || 1;
    const profile = buildProfile(dpr);
    const light = new Float32Array(ORB_BINS * 3);
    const phase = { white: 0, color: 0, gap: 0, stretch: 1 };
    evalCyclePhase(clockSeconds, phase);
    addHighlights(light, ORB_BINS, phase, pair(hex, [[0, 0, 0], [0, 0, 0]]), 'orb');
    const out = new Uint8ClampedArray(ORB_BINS * profile.length * 4);
    fillLightTexture(light, profile, ORB_BINS, profile.length, out);
    return out;
  };
  const expectedRestArcTexture = () => {
    const dpr = h.window.devicePixelRatio || 1;
    const profile = buildProfile(dpr);
    const light = new Float32Array(ORB_BINS * 3);
    addRestArc(light, ORB_BINS, 1);
    const out = new Uint8ClampedArray(ORB_BINS * profile.length * 4);
    fillLightTexture(light, profile, ORB_BINS, profile.length, out);
    return out;
  };
  try {
    await h.state('recording');
    h.frame(16);
    expect(h.canvas2d.lastTexture()).toEqual(expectedRestArcTexture());
    h.frame(32);
    expect(h.canvas2d.lastTexture()).toEqual(expectedRestArcTexture());
    await h.send({ type: 'partial_transcript_changed', projection: {
      dictationId: 'rise', eligible: false, phase: 'active', ordinal: -1, text: '', changedWords: []
    } });
    await h.send({ type: 'recording_level', intentId: 'rise', sessionId: 's', measuredAtMs: Date.now(), level: 1 });
    h.frame(64);
    const image = h.canvas2d.glow()!;
    const alpha = (row: number) => image[(row * 570 + 285) * 4 + 3];
    const peakRow = Math.floor((40 - 21 * ease(64 / ORB_RISE_MS)) * 1.5);
    expect(alpha(peakRow)).toBeGreaterThan(180);
    expect(alpha(peakRow)).toBeGreaterThan(alpha(28)); // The strip has yet to reach the top.
    expect(alpha(91)).toBe(0);
    // Run >1 s of animated frames (past the 420 ms rise+split) so a missed restart on hidden error lands far from CYCLE_ENTRY_S.
    h.framesThrough(80, 1808);
    const stale = [...h.frames.values()];
    h.hidden(true); expect(h.frames.size).toBe(0);
    stale.forEach(fn => fn(1824)); h.flush(); expect(h.frames.size).toBe(0);
    expect(h.canvas2d.glow()).toBeNull();
    await h.send({ type: 'error', code: 'capture_failed', message: 'Failed' });
    expect(h.target.querySelector('main')?.getAttribute('data-tone')).toBe('error');
    expect(h.frames.size).toBe(0);
    // A restart while hidden opens rotating at CYCLE_ENTRY_S when the overlay returns.
    h.hidden(false); expect(h.frames.size).toBe(1);
    h.frame(1840);
    expect(h.canvas2d.lastTexture()).toEqual(expectedFrameTexture('#ff5a2d', CYCLE_ENTRY_S));
    h.hidden(true); expect(h.frames.size).toBe(0);
    h.elapse(6840);
    expect(h.target.querySelector('main')?.getAttribute('data-tone')).toBe('active');
    expect(h.frames.size).toBe(0);
  } finally { await h.cleanup(); }
});

// Keep: a cancelled terminal timer cannot expire feedback from a newer event.
test('stale terminal timers leave newer feedback visible for its own lifetime', async () => {
  const h = await overlay();
  try {
    h.hidden(true);
    await h.send({ type: 'error', code: 'capture_failed', message: 'First' });
    const old = [...h.timers.values()].find(timer => timer.delay === 4000)!;
    await h.state('recording');
    await h.send({ type: 'error', code: 'capture_failed', message: 'Second' });
    old.fn(); h.flush();
    expect(h.target.querySelector('main')?.getAttribute('data-tone')).toBe('error');
    expect(h.target.querySelector('[role="alert"]')?.textContent).toBe('Second');
  } finally { await h.cleanup(); }
});

// Keep: appending a wrapped row retains earlier geometry; resizing invalidates all rows.
test('preview append remeasures the last wrapped row while earlier rows stay cached', async () => {
  const h = await surface();
  const resize: (() => void)[] = [], mutation: (() => void)[] = [];
  h.install('ResizeObserver', class { constructor(fn: () => void) { resize.push(fn); } observe() {} disconnect() {} });
  h.install('MutationObserver', class { constructor(fn: () => void) { mutation.push(fn); } observe() {} disconnect() {} });
  const prototype = h.window.HTMLElement.prototype;
  const original = prototype.getBoundingClientRect;
  const reads = new Map<string, number>();
  prototype.getBoundingClientRect = function() {
    const id = this.dataset.wordId ?? 'content';
    reads.set(id, (reads.get(id) ?? 0) + 1);
    const top = Number(id) >= 2 ? 18 : 0;
    return { left: 0, top, width: 50, height: 18, bottom: top + 18, right: 50, x: 0, y: top, toJSON() {} } as any;
  };
  const words = Array.from({ length: 5 }, (_, i) => ({ id: String(i), text: 'word', arrivedAt: 0, revealDelayMs: i * 60, revealDurationMs: 48, chunkOrdinal: 0 }));
  try {
    h.update({ shell: { phase: 'landed', generation: 1 }, previewText: 'word word word word', previewWords: words.slice(0, 4) });
    h.frame(0);
    expect(reads.get('0')).toBe(1); expect(reads.get('3')).toBe(1);
    h.update({ previewText: 'word word word word word', previewWords: words });
    mutation.forEach(fn => fn());
    h.frame(16);
    expect(reads.get('0')).toBe(1); expect(reads.get('1')).toBe(1);
    expect(reads.get('2')).toBe(2); expect(reads.get('3')).toBe(2); expect(reads.get('4')).toBe(1);
    resize.forEach(fn => fn()); h.frame(32);
    expect(reads.get('0')).toBe(2); expect(reads.get('4')).toBe(2);
    const edited = [...words];
    edited[1] = { ...words[1], id: 'new', text: 'Word' };
    h.update({ previewText: 'word Word word word word', previewWords: edited });
    mutation.forEach(fn => fn()); h.frame(48);
    expect(reads.get('0')).toBe(3); expect(reads.get('new')).toBe(1); expect(reads.get('4')).toBe(3);
  } finally { prototype.getBoundingClientRect = original; await h.cleanup(); }
});

// Keep: guards against per-frame WebKit style calculation retention from animated clip-path, registered lengths or gradient calc().
test('overlay stylesheet drives word reveal and trail with transforms instead of animated clip-path or gradient calculations', () => {
  const css = readFileSync(new URL('../src/lib/ui/overlay/overlay-shell.css', import.meta.url), 'utf8')
    .replace(/\/\*[\s\S]*?\*\//g, '');

  const propertyBlocks = [...css.matchAll(/@property\s+(--[\w-]+)\s*\{([^}]*)\}/g)];
  for (const [, name, body] of propertyBlocks) {
    expect(name).not.toBe('--preview-trail-edge');
    expect(body).not.toMatch(/syntax\s*:\s*['"][^'"]*(?:length|percentage)[^'"]*['"]/i);
  }
  expect(css).not.toContain('--preview-trail-edge');
  expect(css).not.toMatch(/\.preview-word(?:-[a-z]+)?::after/);

  const wordRule = css.match(/(?:^|\})\s*\.preview-word\s*\{([^}]*)\}/)?.[1] ?? '';
  expect(wordRule).toMatch(/visibility\s*:\s*hidden/);
  expect(wordRule).not.toMatch(/\banimation(?:-name|-duration|-delay)?\s*:/);
  expect(wordRule).not.toMatch(/\bclip-path\s*:/);
  expect(css).not.toMatch(/(?:^|\})\s*\.preview-word-settled\s*\{/);

  const revealRule = css.match(/(?:^|\})\s*\.preview-reveal\s*\{([^}]*)\}/)?.[1] ?? '';
  const revealAfterRule = css.match(/(?:^|\})\s*\.preview-reveal::after\s*\{([^}]*)\}/)?.[1] ?? '';
  expect(revealRule).not.toBe('');
  expect(revealAfterRule).not.toBe('');
  expect(revealRule).toMatch(/visibility\s*:\s*visible/);
  expect(revealRule).toMatch(/overflow\s*:\s*hidden/);
  expect(revealRule).toMatch(/transform-box\s*:\s*content-box/);
  expect(revealRule).toMatch(/animation\s*:[^;]*max\(\s*0ms\s*,\s*var\(--reveal-delay\)\s*\)/);
  expect(revealRule).toMatch(/animation\s*:[^;]*var\(--reveal-duration\)\s+linear\s+var\(--reveal-delay\)/);
  expect(revealRule).not.toMatch(/\b(?:clip-path|will-change)\s*:/);
  expect(revealRule).not.toMatch(/\bforwards\b/);
  expect(revealAfterRule).toMatch(/content\s*:\s*attr\(data-text\)/);
  expect(revealAfterRule).toMatch(/font\s*:\s*inherit/);
  expect(revealAfterRule).toMatch(/transform-box\s*:\s*border-box/);
  expect(revealAfterRule).toMatch(/animation\s*:[^;]*var\(--reveal-duration\)\s+linear\s+var\(--reveal-delay\)/);
  expect(revealAfterRule).not.toMatch(/\b(?:clip-path|will-change)\s*:/);
  expect(revealAfterRule).not.toMatch(/\bforwards\b/);

  const trailRule = css.match(/(?:^|\})\s*\.preview-trail\s*\{([^}]*)\}/)?.[1] ?? '';
  const trailAfterRule = css.match(/(?:^|\})\s*\.preview-trail::after\s*\{([^}]*)\}/)?.[1] ?? '';
  expect(trailRule).not.toBe('');
  expect(trailAfterRule).not.toBe('');
  expect(trailRule).toMatch(/visibility\s*:\s*visible/);

  // Static mask on the span (prefixed and unprefixed) with no dynamic var() or calc() stops.
  const maskValues = [...trailRule.matchAll(/(?:-webkit-)?mask-image\s*:\s*([^;]+);/g)].map((m) => m[1]);
  expect(maskValues).toHaveLength(2);
  for (const value of maskValues) {
    expect(value).toContain('linear-gradient(');
    expect(value).not.toMatch(/\b(?:var|calc)\(/);
  }
  expect(trailRule).toMatch(/transform-box\s*:\s*content-box/);
  expect(trailAfterRule).toMatch(/transform-box\s*:\s*content-box/);
  expect(trailAfterRule).toMatch(/content\s*:\s*attr\(data-text\)/);
  expect(trailRule).not.toMatch(/\bwill-change\s*:/);
  expect(trailAfterRule).not.toMatch(/\bwill-change\s*:/);

  // Every @keyframes block in the stylesheet must avoid clip-path, calc() and custom properties.
  const allKeyframes = [...css.matchAll(/@keyframes\s+([\w-]+)\s*\{((?:[^{}]|\{[^}]*\})*)\}/g)];
  expect(allKeyframes.length).toBeGreaterThan(0);
  const allKeyframeBodies = new Map(allKeyframes.map(([, name, body]) => [name, body]));
  expect(allKeyframeBodies.has('preview-word-reveal')).toBe(false);
  for (const [, body] of allKeyframeBodies) {
    expect(body).not.toMatch(/\bclip-path\s*:/i);
    expect(body).not.toMatch(/\bcalc\(/i);
    expect(body).not.toMatch(/--[\w-]+/);
  }

  // Reveal keyframes must animate only transform and opacity (opposing travels plus opacity gate).
  const revealKeyframes = [...allKeyframeBodies.entries()].filter(([name]) => name.startsWith('preview-reveal'));
  expect(revealKeyframes.length).toBeGreaterThanOrEqual(3);
  for (const [, body] of revealKeyframes) {
    const stepBlocks = [...body.matchAll(/\{([^}]*)\}/g)].map((m) => m[1]);
    expect(stepBlocks.length).toBeGreaterThanOrEqual(2);
    for (const block of stepBlocks) {
      const props = [...block.matchAll(/([\w-]+)\s*:/g)].map((m) => m[1]);
      expect(props.length).toBeGreaterThan(0);
      expect(props.every((prop) => prop === 'transform' || prop === 'opacity')).toBe(true);
    }
  }
  const revealTravelBodies = revealKeyframes.map(([, body]) => body).filter((body) => body.includes('translateX'));
  expect(revealTravelBodies).toHaveLength(2);
  expect(revealTravelBodies.some((body) => body.includes('translateX(-100%)') && body.includes('translateX(0%)'))).toBe(true);
  expect(revealTravelBodies.some((body) => body.includes('translateX(100%)') && body.includes('translateX(0%)'))).toBe(true);
  expect(revealKeyframes.some(([, body]) => /from\s*\{\s*opacity\s*:\s*0\s*;?\s*\}[\s\S]*to\s*\{\s*opacity\s*:\s*0\s*;?\s*\}/.test(body))).toBe(true);

  // Trail keyframes must animate only transform/opacity without calc(), custom properties or mask animation.
  const trailKeyframes = [...allKeyframeBodies.entries()].filter(([name]) => name.startsWith('preview-word-trail'));
  expect(trailKeyframes.length).toBeGreaterThanOrEqual(3);
  for (const [, body] of trailKeyframes) {
    expect(body).not.toMatch(/(?:-webkit-)?mask(?:-position|-image)?\s*:/);
  }
  const trailTravelBodies = trailKeyframes.map(([, body]) => body).filter((body) => body.includes('translateX'));
  expect(trailTravelBodies).toHaveLength(2);
  expect(trailTravelBodies.some((body) => body.includes('translateX(-100%)') && body.includes('translateX(0%)'))).toBe(true);
  expect(trailTravelBodies.some((body) => body.includes('translateX(100%)') && body.includes('translateX(0%)'))).toBe(true);

  // Pause, suspension, settlement and reduced-motion rules cover both reveal and trail layers.
  expect(css).toMatch(/main\[data-visual-paused='true'\][^\{]*\.preview-reveal[^\{]*\.preview-reveal::after[^\{]*\{[^}]*animation-play-state\s*:\s*paused\s*!important/);
  expect(css).toMatch(/main\[data-visual-paused='true'\][^\{]*\.preview-trail[^\{]*\.preview-trail::after\s*\{[^}]*animation-play-state\s*:\s*paused\s*!important/);
  expect(css).toMatch(/\.preview-word-suspended\s+\.preview-reveal[\s\S]*?\.preview-word-suspended\s+\.preview-reveal::after\s*\{[^}]*animation\s*:\s*none\s*!important[^}]*visibility\s*:\s*hidden/);
  expect(css).toMatch(/\.preview-word-suspended\s+\.preview-trail[\s\S]*?\.preview-word-suspended\s+\.preview-trail::after\s*\{[^}]*animation\s*:\s*none\s*!important/);
  expect(css).toMatch(/\.preview-word-settled\s+\.preview-reveal[\s\S]*?\.preview-word-settled\s+\.preview-reveal::after\s*\{[^}]*animation\s*:\s*none/);
  expect(css).toMatch(/\.preview-word-settled\s+\.preview-reveal\s*\{[^}]*overflow\s*:\s*visible/);
  expect(css).toMatch(/\.preview-word-settled\s+\.preview-trail[\s\S]*?\.preview-word-settled\s+\.preview-trail::after\s*\{[^}]*display\s*:\s*none/);

  const reducedMotionCss = [...css.matchAll(/@media\s*\(prefers-reduced-motion:\s*reduce\)\s*\{((?:[^{}]|\{[^}]*\})*)\}/g)]
    .map((m) => m[1])
    .join('\n');
  expect(reducedMotionCss).not.toMatch(/\.preview-word\s*\{[^}]*visibility\s*:\s*visible/);
  expect(reducedMotionCss).toMatch(/\.preview-reveal\s*,\s*\.preview-reveal::after\s*\{[^}]*animation\s*:\s*none\s*!important/);
  expect(reducedMotionCss).toMatch(/\.preview-reveal\s*\{[^}]*overflow\s*:\s*visible/);
  expect(reducedMotionCss).toMatch(/\.preview-trail[\s\S]*?\.preview-trail::after\s*\{[^}]*display\s*:\s*none/);
});

test('OverlayApp flushes WebKit style cache once 500 ms after post-dictation rest, never at startup, while active or when rest is interrupted', async () => {
  const h = await overlay();
  try {
    // Substitute unavailable FontFace/FontFaceSet in happy-dom (code-health Tests 8).
    const created: { family: string; source: string }[] = [];
    let loadCalls = 0;
    const events: { op: 'add' | 'delete'; face: unknown }[] = [];
    class FakeFontFace {
      constructor(public family: string, public source: string) {
        created.push(this);
      }
      load() {
        loadCalls++;
        return Promise.resolve(this);
      }
    }
    const fakeFonts = {
      add(face: unknown) { events.push({ op: 'add', face }); return this; },
      delete(face: unknown) { events.push({ op: 'delete', face }); return true; },
      addEventListener() {},
      removeEventListener() {}
    };
    Object.defineProperty(h.window, 'FontFace', { configurable: true, value: FakeFontFace });
    Object.defineProperty(h.window.document, 'fonts', { configurable: true, value: fakeFonts });

    const timersWithDelay = (delay: number) => [...h.timers.entries()].filter(([, t]) => t.delay === delay);
    const fireDelay = (delay: number) => {
      for (const [id, timer] of timersWithDelay(delay)) {
        h.timers.delete(id);
        timer.fn();
      }
      h.flush();
    };

    const clickButton = async (selector: string) => {
      (h.target.querySelector(selector) as unknown as { click(): void }).click();
      h.settleEvents();
      await h.settle();
    };

    // No flush at startup or after expanding/collapsing without a dictation.
    expect(timersWithDelay(500)).toHaveLength(0);
    await clickButton('button.matrix-shell');
    await clickButton('button.collapse-button');
    expect(timersWithDelay(500)).toHaveLength(0);
    expect(events).toEqual([]);

    // Recording with preview words, cancelling into a returning morph, and visible terminal feedback do not schedule a flush.
    await h.state('recording');
    await h.send({
      type: 'partial_transcript_changed',
      projection: { dictationId: 'd1', phase: 'active', eligible: true, text: 'hello world', ordinal: -1 }
    });
    expect(timersWithDelay(500)).toHaveLength(0);
    // Cancel directly to idle while shell is morphing back: shell is not resting yet, so overlayAtRest is false.
    await h.state('idle');
    expect(h.target.querySelector('main')?.getAttribute('data-morph-phase')).toBe('returning');
    expect(timersWithDelay(500)).toHaveLength(0);
    // Finish the returning morph (352 ms timer from trackShell): now shell is resting and the 500 ms wait starts.
    fireDelay(352);
    expect(h.target.querySelector('main')?.getAttribute('data-morph-phase')).toBe('resting');
    expect(timersWithDelay(500)).toHaveLength(1);
    expect(events).toEqual([]);

    // Interrupting rest within 500 ms cancels the wait without flushing.
    await h.state('recording');
    expect(timersWithDelay(500)).toHaveLength(0);
    expect(events).toEqual([]);

    // Terminal feedback hides after 4000 ms, entering rest and scheduling the 500 ms wait.
    await h.send({
      type: 'state_changed',
      snapshot: { ...initialOverlayState().snapshot, state: 'done', lastTranscript: { id: 't1', text: 'hello world' } as any }
    });
    await h.send({ type: 'transcript_completed', dictationId: 'd2', transcript: { id: 't1', text: 'hello world' } as any });
    expect(timersWithDelay(500)).toHaveLength(0);
    fireDelay(4000);
    expect(timersWithDelay(500)).toHaveLength(1);

    // Expanding within 500 ms also cancels the wait; collapsing starts a fresh 500 ms wait.
    await clickButton('button.matrix-shell');
    expect(timersWithDelay(500)).toHaveLength(0);
    await clickButton('button.collapse-button');
    expect(timersWithDelay(500)).toHaveLength(1);

    // Waiting the full 500 ms adds one FontFace once, and deletes it 300 ms later.
    fireDelay(500);
    expect(created).toHaveLength(1);
    expect(created[0]).toEqual({ family: 'echo-style-cache-flush', source: 'local("Helvetica")' });
    expect(loadCalls).toBe(0);
    expect(events).toEqual([{ op: 'add', face: created[0] }]);
    expect(timersWithDelay(300)).toHaveLength(1);
    fireDelay(300);
    expect(events).toEqual([
      { op: 'add', face: created[0] },
      { op: 'delete', face: created[0] }
    ]);

    // No second flush while remaining at rest or after expanding/collapsing without another dictation.
    await h.state('idle');
    await clickButton('button.matrix-shell');
    await clickButton('button.collapse-button');
    expect(timersWithDelay(500)).toHaveLength(0);
    expect(events).toHaveLength(2);

    // Unmounting while the 300 ms delete hold is active cancels its timer and deletes the pending face.
    await h.state('recording');
    await h.state('idle');
    fireDelay(500);
    expect(created).toHaveLength(1);
    expect(events).toEqual([
      { op: 'add', face: created[0] },
      { op: 'delete', face: created[0] },
      { op: 'add', face: created[0] }
    ]);
    expect(timersWithDelay(300)).toHaveLength(1);
    await h.unmount();
    expect(events).toEqual([
      { op: 'add', face: created[0] },
      { op: 'delete', face: created[0] },
      { op: 'add', face: created[0] },
      { op: 'delete', face: created[0] }
    ]);
    expect(h.timers.size).toBe(0);
  } finally {
    await h.cleanup();
  }
});

test('OverlayApp recycles only at rest: cancels pending flush timers, marks resumed, disposes once, then reloads once', async () => {
  const trace: string[] = [];
  let resolveDispose!: () => void;
  let disposePromise: Promise<void> | undefined;
  const h = await overlay({
    onDispose() {
      trace.push('dispose:start');
      disposePromise = new Promise<void>((resolve) => {
        resolveDispose = () => {
          trace.push('dispose:end');
          resolve();
        };
      });
      return disposePromise;
    }
  });
  try {
    h.window.location.reload = () => { trace.push('reload'); };

    const fontEvents: { op: 'add' | 'delete'; face: unknown }[] = [];
    class FakeFontFace {
      constructor(public family: string, public source: string) {}
    }
    Object.defineProperty(h.window, 'FontFace', { configurable: true, value: FakeFontFace });
    Object.defineProperty(h.window.document, 'fonts', {
      configurable: true,
      value: {
        add(face: unknown) { fontEvents.push({ op: 'add', face }); return this; },
        delete(face: unknown) { fontEvents.push({ op: 'delete', face }); return true; },
        addEventListener() {},
        removeEventListener() {}
      }
    });

    const timersWithDelay = (delay: number) => [...h.timers.entries()].filter(([, t]) => t.delay === delay);
    const fireDelay = (delay: number) => {
      for (const [id, timer] of timersWithDelay(delay)) {
        h.timers.delete(id);
        timer.fn();
      }
      h.flush();
    };
    const clickButton = async (selector: string) => {
      (h.target.querySelector(selector) as unknown as { click(): void }).click();
      h.settleEvents();
      await h.settle();
    };

    // Refused while recording.
    await h.state('recording');
    await h.send({ type: 'recycle_requested' });
    expect(trace).toEqual([]);
    expect(h.window.sessionStorage.getItem('echo-overlay-resumed')).toBeNull();
    await h.state('idle');

    // Refused while expanded.
    await clickButton('button.matrix-shell');
    await h.send({ type: 'recycle_requested' });
    expect(trace).toEqual([]);
    await clickButton('button.collapse-button');

    // Refused while copy notice is visible.
    await h.send({ type: 'repeat_result', outcome: 'copied' });
    await h.send({ type: 'recycle_requested' });
    expect(trace).toEqual([]);
    fireDelay(2000);
    await h.settle();
    // Finish any shell return morph from the copy notice.
    fireDelay(352);
    await h.settle();

    // Start the 300 ms style-cache flush delete hold before requesting recycle.
    expect(timersWithDelay(500)).toHaveLength(1);
    fireDelay(500);
    expect(timersWithDelay(300)).toHaveLength(1);
    expect(fontEvents.map((e) => e.op)).toEqual(['add']);

    // At rest: cancels the pending flush timer, marks resumed, awaits dispose, then reloads once.
    await h.send({ type: 'recycle_requested' });
    expect(trace).toEqual(['dispose:start']);
    expect(h.window.sessionStorage.getItem('echo-overlay-resumed')).not.toBeNull();
    expect(timersWithDelay(300)).toHaveLength(0);
    expect(fontEvents.map((e) => e.op)).toEqual(['add', 'delete']);

    resolveDispose();
    await disposePromise;
    await h.settle();
    expect(trace).toEqual(['dispose:start', 'dispose:end', 'reload']);

    // Unmounting after recycle does not dispose a second time.
    await h.unmount();
    expect(trace).toEqual(['dispose:start', 'dispose:end', 'reload']);
  } finally {
    await h.cleanup();
  }

  // A resumed mount consumes the sessionStorage marker and passes keepCell: true to position_overlay.
  const placements: unknown[] = [];
  const resumed = await overlay({
    beforeMount(win) {
      win.sessionStorage.setItem('echo-overlay-resumed', '1');
    },
    onInvoke(command, args) {
      if (command === 'position_overlay') placements.push(args);
    }
  });
  try {
    expect(placements).toEqual([{
      width: 80, height: 80, bottomGap: 0, keepCell: true, sourceCellOffset: { x: 0, y: 0 }
    }]);
    expect(resumed.window.sessionStorage.getItem('echo-overlay-resumed')).toBeNull();
  } finally {
    await resumed.cleanup();
  }
});

test('interrupted speech is actionable during preview work without live countdown chatter', async () => {
  const actions: [string, number][] = [];
  const h = await overlay({ onAction: (name, id) => actions.push([name, id]) });
  try {
    h.reduced(true);
    await h.state('transcribing');
    const button = (selector: string) => h.target.querySelector<import('happy-dom').HTMLButtonElement>(selector)!;
    const recovery = { id: 7, count: 1, secondsRemaining: 60, interrupted: true };
    await h.send({ type: 'dictation_actions_changed', recovery });
    expect(h.target.querySelector('[data-preview-pill]')?.textContent).toContain('60s');
    expect(h.window.document.activeElement).toBe(h.window.document.body);
    const announcement = () => [...h.target.querySelectorAll('[role="status"]')].map(el => el.textContent).join('');
    const first = announcement();
    expect(first).toContain('Recording interrupted');
    await h.send({ type: 'dictation_actions_changed', recovery: { ...recovery, secondsRemaining: 59 } });
    expect(announcement()).toBe(first);
    button('.matrix-shell').click();
    h.settleEvents();
    await h.settle();
    expect(h.window.document.activeElement === button('.recover-history')).toBeTrue();
    button('.recover-history').click();
    await h.send({ type: 'dictation_actions_changed', recovery: { ...recovery, id: 8 } });
    button('.discard-recording').focus();
    button('.discard-recording').click();
    await h.send({ type: 'dictation_actions_changed' });
    expect(actions).toEqual([['recover', 7], ['discard', 8]]);
    expect(h.window.document.activeElement === button('.collapse-button')).toBeTrue();
    expect(announcement()).not.toContain('Recording interrupted');
  } finally { await h.cleanup(); }
});

test('unrecoverable speech stays visible through refresh and unsaved recovery stays readable until dismissal', async () => {
  const h = await overlay();
  try {
    h.reduced(true);
    const message = 'Recording interrupted. Too short to recover.';
    await h.send({ type: 'error', interrupted: true, code: 'empty_audio', message });
    await h.state('idle');
    expect(h.target.querySelector('[data-preview-pill]')?.textContent).toContain(message);
    expect(h.target.querySelector('[data-preview-pill] .system-message')?.textContent).toBe(message);
    expect(h.target.querySelector('main')?.getAttribute('data-tone')).toBe('error');
    expect(h.target.querySelector('[role="alert"]')?.textContent).toBe(message);
    expect([...h.target.querySelectorAll('[role="status"]')].some(node => node.textContent.includes(message))).toBeFalse();
    await h.send({ type: 'transcript_completed', recovered: { saved: false },
      transcript: { id: 'unsaved', text: 'synthetic transcript' } as never });
    for (const timer of h.timers.values()) if (timer.delay === 4000) timer.fn();
    await h.settle();
    expect(h.target.querySelector('[data-preview-pill]')?.textContent).toContain('Not saved');
    h.target.querySelector<import('happy-dom').HTMLButtonElement>('.matrix-shell')!.click();
    h.settleEvents();
    await h.settle();
    const text = h.target.querySelector<import('happy-dom').HTMLTextAreaElement>('.detail textarea')!;
    expect(text.value).toBe('synthetic transcript');
    expect(text.readOnly).toBeTrue();
    const buttons = h.target.querySelectorAll<import('happy-dom').HTMLButtonElement>('.detail button');
    expect([...buttons].map(button => button.textContent)).toEqual(['Dismiss']);
    buttons[0].click();
    await h.settle();
    expect(h.target.querySelector('.detail textarea')).toBeNull();
  } finally { await h.cleanup(); }
});

test('unsaved recoveries wait behind the next offer and dismiss one transcript at a time', async () => {
  const h = await overlay();
  try {
    h.reduced(true);
    const unsaved = (id: string, text: string) => h.send({ type: 'transcript_completed',
      recovered: { saved: false }, transcript: { id, text } as never });
    const button = (selector: string) => h.target.querySelector<import('happy-dom').HTMLButtonElement>(selector)!;
    const text = () => h.target.querySelector<import('happy-dom').HTMLTextAreaElement>('.detail textarea')?.value;
    await unsaved('a', 'First result');
    button('.matrix-shell').click();
    h.settleEvents();
    await h.settle();
    expect(text()).toBe('First result');
    await h.state('recording');
    await h.state('idle');
    await h.send({ type: 'dictation_actions_changed', recovery: { id: 8, interrupted: true, count: 1, secondsRemaining: 45 } });
    expect(text()).toBeUndefined();
    expect(button('.recover-history')).not.toBeNull();
    await h.send({ type: 'dictation_actions_changed', pendingJob: 9 });
    await unsaved('b', 'Second result');
    await unsaved('b', 'Second result');
    await h.send({ type: 'dictation_actions_changed' });
    expect(text()).toBe('First result');
    expect(h.target.querySelector('.detail-content p')?.textContent).toContain('2');
    expect([...h.target.querySelectorAll('[role="status"]')].some(node => node.textContent.includes('2 unsaved transcripts'))).toBeTrue();
    const first = button('.detail-actions button');
    first.focus();
    first.click();
    first.click();
    await h.settle();
    expect(text()).toBe('Second result');
    const next = button('.detail-actions button');
    expect(h.window.document.activeElement === next).toBeTrue();
    next.click();
    await h.settle();
    expect(text()).toBeUndefined();
    expect(h.window.document.activeElement === button('.collapse-button')).toBeTrue();
  } finally { await h.cleanup(); }
});

test('Local recovery survives the feedback timer, opens by keyboard and retires on expiry', async () => {
  const actions: [string, number][] = [];
  const h = await overlay({ onAction: (name, id) => actions.push([name, id]) });
  try {
    h.reduced(true);
    const button = (selector: string) => h.target.querySelector<import('happy-dom').HTMLButtonElement>(selector)!;
    const recovery = { id: 9, secondsRemaining: 35, count: 1 };
    await h.send({ type: 'state_changed', snapshot: { ...initialOverlayState().snapshot, transcriptionSource: 'local', state: 'error', lastError: 'local_failed' } });
    await h.send({ type: 'error', code: 'local_failed', message: 'Local transcription failed.' });
    await h.send({ type: 'dictation_actions_changed', recovery });
    for (const timer of h.timers.values()) if (timer.delay === 4000) timer.fn();
    await h.settle();
    expect(h.target.querySelector('[data-preview-pill]')?.textContent).toContain('35s');
    expect(h.window.document.activeElement).toBe(h.window.document.body);
    const orb = button('.matrix-shell');
    orb.focus();
    orb.click();
    h.settleEvents();
    await h.settle();
    expect(h.window.document.activeElement).toBe(button('.retry-local'));
    button('.retry-local').click();
    await h.send({ type: 'dictation_actions_changed', pendingJob: 10 });
    expect(h.window.document.activeElement === button('.cancel-job')).toBe(true);
    button('.cancel-job').click();
    await h.send({ type: 'dictation_actions_changed', recovery: { ...recovery, id: 11 } });
    expect(h.window.document.activeElement === button('.retry-local')).toBe(true);
    button('.dismiss-local').focus();
    button('.dismiss-local').click();
    await h.send({ type: 'dictation_actions_changed' });
    expect(h.window.document.activeElement === button('.collapse-button')).toBe(true);
    expect(button('.retry-local')).toBeNull();
    await h.send({ type: 'dictation_actions_changed', pendingJob: 12 });
    expect(h.window.document.activeElement === button('.collapse-button')).toBe(true);
    await h.send({ type: 'dictation_actions_changed' });
    expect(h.target.querySelector('.idle-grid')?.textContent).toContain('Local · Parakeet');
    await h.send({ type: 'state_changed', snapshot: { ...initialOverlayState().snapshot, transcriptionSource: 'local',
      localModel: 'apple-speech', appleSpeechLocale: 'en-GB' } });
    expect(h.target.querySelector('.idle-grid')?.textContent).toContain('Local · Apple Speech · en-GB');
    expect(actions).toEqual([['retry', 9], ['cancel', 10], ['dismiss', 11]]);
  } finally { await h.cleanup(); }
});

test('Apple Speech recovery identifies the failed locale and cancels only the current retry', async () => {
  const actions: [string, number][] = [];
  const h = await overlay({ onAction: (name, id) => actions.push([name, id]) });
  try {
    h.reduced(true);
    const button = (selector: string) => h.target.querySelector<import('happy-dom').HTMLButtonElement>(selector)!;
    await h.send({ type: 'state_changed', snapshot: { ...initialOverlayState().snapshot, transcriptionSource: 'local',
      localModel: 'apple-speech', appleSpeechLocale: 'en-GB', state: 'error', lastError: 'local_failed' } });
    await h.send({ type: 'dictation_actions_changed', recovery: { id: 13, secondsRemaining: 60, count: 1 } });
    button('.matrix-shell').click();
    h.settleEvents();
    await h.settle();
    expect(h.target.querySelector('.detail-content')?.textContent).toContain('Apple Speech · en-GB');
    button('.retry-local').click();
    await h.send({ type: 'dictation_actions_changed', pendingJob: 14 });
    expect(button('.retry-local')).toBeNull();
    button('.cancel-job').click();
    await h.send({ type: 'dictation_actions_changed' });
    expect(button('.cancel-job')).toBeNull();
    expect(actions).toEqual([['retry', 13], ['cancel', 14]]);
  } finally { await h.cleanup(); }
});

// Keep: the overlay names neither the removed model nor its ID, and offers no Local fallback.
test('a removed Hosted model shows Choose a model and the refusal names where to choose', async () => {
  const h = await overlay();
  try {
    h.reduced(true);
    const snapshot = { ...initialOverlayState().snapshot, activeProviderId: 'xai-stt' };
    await h.send({ type: 'state_changed', snapshot });
    h.target.querySelector<import('happy-dom').HTMLButtonElement>('.matrix-shell')!.click();
    h.settleEvents();
    await h.settle();
    expect(h.target.querySelector('.idle-grid')?.textContent).toContain('Choose a model');
    await h.send({ type: 'state_changed', snapshot: { ...snapshot, activeProviderId: 'deepgram-nova-3' } });
    expect(h.target.querySelector('.idle-grid')?.textContent).toContain('Deepgram / nova-3');
    await h.send({ type: 'state_changed', snapshot: { ...snapshot, state: 'error', lastError: 'hosted_model_required' } });
    await h.send({ type: 'error', code: 'hosted_model_required', message: '' });
    expect(h.target.querySelector('.detail-content')?.textContent).toContain('Choose a transcription model in Transcription > Hosted models.');
    expect(h.target.textContent).not.toContain('xai');
    expect(h.target.querySelector('.retry-local')).toBeNull();
  } finally { await h.cleanup(); }
});

// Keep: the compact overlay is the only window a user sees while dictating.
test('a refused recording says where to choose a model without expanding, then clears', async () => {
  const h = await overlay();
  const refuse = async () => {
    await h.send({ type: 'state_changed', snapshot: { ...initialOverlayState().snapshot, activeProviderId: 'xai-stt',
      state: 'error', lastError: 'hosted_model_required' } });
    await h.send({ type: 'error', code: 'hosted_model_required', message: '' });
  };
  const pill = () => h.target.querySelector('[data-preview-pill] [data-transcription-notice]')?.textContent;
  const message = 'Choose a transcription model in Transcription > Hosted models.';
  try {
    h.reduced(true);
    for (let attempt = 0; attempt < 2; attempt++) {
      await refuse();
      expect(h.target.querySelector('main')?.classList.contains('expanded')).toBeFalse();
      expect(pill()).toBe(message);
      // One announcement, from the alert.
      expect(h.target.querySelector('[role="alert"]')?.textContent).toBe(message);
      expect([...h.target.querySelectorAll('[role="status"]')].some(node => node.textContent.includes(message))).toBeFalse();
      for (const timer of [...h.timers.values()]) if (timer.delay === 4000) timer.fn();
      await h.settle();
      expect(pill()).toBeUndefined();
    }
    // Other errors keep their detail for the expanded view.
    await h.send({ type: 'error', code: 'provider_failed', message: '' });
    expect(pill()).toBeUndefined();
  } finally { await h.cleanup(); }
});

test('Q8 recovery names the selected variant', async () => {
  const h = await overlay();
  try {
    h.reduced(true);
    await h.send({ type: 'state_changed', snapshot: { ...initialOverlayState().snapshot, transcriptionSource: 'local',
      localModel: 'parakeet-v3-q8-0', state: 'error', lastError: 'local_failed' } });
    await h.send({ type: 'dictation_actions_changed', recovery: { id: 17, secondsRemaining: 60, count: 1 } });
    h.target.querySelector<import('happy-dom').HTMLButtonElement>('.matrix-shell')!.click();
    h.settleEvents();
    await h.settle();
    expect(h.target.querySelector('.detail-content')?.textContent).toContain('Local · Parakeet v3 Q8_0');
  } finally { await h.cleanup(); }
});

test.each(['projection', 'delivery', 'silent'])('visible release with %s first swaps glyphs once and holds placement through paste', async (order) => {
  const placements: unknown[] = [];
  const h = await overlay({ onInvoke(command, args) {
    if (command === 'position_overlay') placements.push(args);
  } });
  const proto = h.window.HTMLElement.prototype;
  const original = proto.getBoundingClientRect;
  const resizes = new Set<() => void>();
  h.install('ResizeObserver', class {
    constructor(private fn: () => void) {}
    observe() { resizes.add(this.fn); }
    disconnect() { resizes.delete(this.fn); }
  });
  proto.getBoundingClientRect = function() {
    return { left: 0, top: 0, width: 40, height: 18, bottom: 18, right: 40, x: 0, y: 0, toJSON() {} } as any;
  };
  function fire(delay: number) {
    const timers = [...h.timers].filter(([, timer]) => timer.delay === delay);
    expect(timers).toHaveLength(1);
    for (const [id, timer] of timers) { h.timers.delete(id); timer.fn(); }
    h.flush();
  }
  const words = () => [...h.target.querySelectorAll('[data-preview-word]')];
  const glowing = (selector: string) => [...h.target.querySelectorAll(selector)].map(el => el.textContent);
  const projection = { dictationId: 'intent', ordinal: 2, eligible: true, text: 'open git hub now', changedWords: [], canCorrect: true };
  const settled: EchoRuntimeEvent = { type: 'partial_transcript_changed', projection: { ...projection, phase: 'completed', text: '' } };
  const done: EchoRuntimeEvent = {
    type: 'transcript_completed', dictationId: 'intent', transcript: { text: 'open GitHub now' } as never,
    corrections: { baseOrdinal: 2, tailStart: 0, edits: [{ start: 5, end: 11, fromStart: 5, fromEnd: 12 }] }
  };
  try {
    await h.state('recording');
    await h.send({ type: 'partial_transcript_changed', projection: { ...projection, phase: 'active' } });
    fire(232);
    const clip = h.target.querySelector('[data-preview-clip]')!;
    Object.defineProperties(clip, { clientHeight: { value: 36 }, clientWidth: { value: 296 } });
    for (const node of words()) Object.defineProperty(node, 'offsetHeight', { value: 18 });
    h.frame(500);
    const first = words()[0], last = words()[3];
    const before = placements.length;
    await h.state('stopping');
    expect(h.target.querySelector('[data-preview-caret]')).toBeNull();
    await h.state('transcribing');
    if (order === 'projection') await h.send(settled);
    if (order === 'silent') {
      await h.send({ ...done, corrections: { baseOrdinal: 2, tailStart: 0, edits: [] } });
      expect(words().map(w => w.textContent)).toEqual(['open', 'GitHub', 'now']);
      expect(words()[0]).toBe(first);
      expect(words()[2]).toBe(last);
      expect(glowing('.preview-replaced, .preview-outgoing')).toEqual([]);
      expect(h.target.querySelector('.preview-pill.fading')).not.toBeNull();
      return;
    }
    await h.send(done);
    if (order === 'delivery') await h.send(settled);
    await h.state('inserting');
    await h.state('done');
    expect(glowing('.preview-outgoing')).toEqual(['git', 'hub']);
    h.frame(599);
    expect(glowing('.preview-outgoing')).toEqual(['git', 'hub']);
    h.frame(600);
    fire(100);
    for (const node of words()) if (!Object.hasOwn(node, 'offsetHeight')) Object.defineProperty(node, 'offsetHeight', { value: 18 });
    for (const resize of resizes) resize();
    h.frame(600);
    expect(glowing('.preview-replaced')).toEqual(['GitHub']);
    expect(words()[0]).toBe(first);
    expect(words()[2]).toBe(last);
    await h.send(done);
    h.frame(919);
    expect(h.target.querySelector('.preview-pill.fading')).toBeNull();
    h.frame(920);
    fire(320);
    expect(h.target.querySelector('.preview-pill.fading')).not.toBeNull();
    expect(glowing('.preview-replaced')).toEqual([]);
    expect(placements).toHaveLength(before);
    h.frame(1120);
    fire(200);
    expect(words()).toHaveLength(0);
    expect(h.target.querySelector('main')?.getAttribute('data-morph-phase')).toBe('returning');
    await h.send(done);
    expect(words()).toHaveLength(0);
    expect(h.target.querySelectorAll('h1')).toHaveLength(1);
  } finally { proto.getBoundingClientRect = original; await h.cleanup(); }
});

// Runs one script twice with the same frames and events, levels only in the first run,
// so equal textures mean no pulse and broader coverage means the pulse reached the light.
test('the voice pulse follows fresh levels of the live recording through its preview, and leaves for notices, warnings, details, hiding and stop', async () => {
  const original = Date.now;
  async function run(withLevels: boolean) {
    let now = 1_000_000;
    Date.now = () => now;
    // Drive the shell size clock from the harness clock instead of happy-dom's real-time timeline.
    const h = await overlay({ beforeMount: (win) => Object.defineProperty(win.document, 'timeline', {
      configurable: true, value: { get currentTime() { return performance.now(); } }
    }) });
    const shots: { where: 'orb' | 'pill'; texture: Uint8ClampedArray; glowing: boolean }[] = [];
    let t = 0;
    const tick = (ms = 160) => { const end = t + ms; while (t < end) { t += 16; h.frame(t); } };
    const shot = () => {
      const pill = h.target.querySelector('main')?.getAttribute('data-morph-phase') !== 'resting';
      const glowing = h.canvas2d.glow()?.some((byte, i) => i % 4 === 3 && byte > 0) ?? false;
      shots.push({ where: pill ? 'pill' : 'orb', glowing, texture: (pill ? h.canvas2d.lastShellTexture() : h.canvas2d.lastTexture())! });
    };
    const level = async (value: number | null, intentId = 'a', measuredAtMs = now, sessionId = 's-' + intentId) => {
      if (withLevels) await h.send({ type: 'recording_level', intentId, sessionId, measuredAtMs, level: value });
      else await h.settle();
      tick();
      shot();
    };
    const partial = (projection: object) => h.send({ type: 'partial_transcript_changed', projection: {
      dictationId: 'a', ordinal: -1, eligible: true, phase: 'active', text: '', changedWords: [], ...projection
    } as never });
    const click = async (selector: string) => {
      h.target.querySelector<import('happy-dom').HTMLButtonElement>(selector)!.click();
      await h.settle();
    };
    try {
      await partial({ eligible: false });
      await h.state('requesting_microphone');
      await level(1); // 0: not recording yet
      await h.state('recording');
      now += 200;
      await level(0.5); // 1
      await level(1); // 2
      const expiry = [...h.timers.values()].find(timer => timer.delay === 150);
      if (withLevels) {
        expect(expiry).toBeDefined();
        for (const [sessionId, value, stamp] of [
          ['s-a', 1, now - 151], ['s-a', 1, now + 1], ['s-a', 1, now - 0.5],
          ['s-a', -0.1, now], ['s-a', Infinity, now], ['other', 1, now]
        ] as const) {
          await h.send({ type: 'recording_level', intentId: 'a', sessionId, measuredAtMs: stamp, level: value });
        }
        expect([...h.timers.values()]).toContain(expiry!);
      }
      h.elapse(t);
      tick(16);
      if (withLevels) expect(h.canvas2d.glow()).not.toBeNull();
      tick(208);
      expect(h.canvas2d.glow()).toBeNull();
      if (withLevels) {
        for (const [sessionId, value] of [['s-a', NaN], ['s-a', 1.1], ['other', 1]] as const) {
          await h.send({ type: 'recording_level', intentId: 'a', sessionId, measuredAtMs: now, level: value });
        }
      }
      tick();
      shot(); // 3: expired, invalid and foreign levels leave the light unboosted
      h.hidden(true);
      now += 10;
      h.hidden(false);
      await level(1, 'a', now - 1); // 4: measured while hidden
      await level(1); // 5
      await click('.matrix-shell');
      expect(h.canvas2d.glow()).toBeNull();
      if (withLevels) await h.send({ type: 'recording_level', intentId: 'a', sessionId: 's-a', measuredAtMs: now, level: 1 });
      expect(h.frames.size).toBe(0);
      now += 10;
      await click('.collapse-button');
      await level(1, 'a', now - 1); // 6: measured before collapse
      h.window.dispatchEvent(new h.window.Event('pagehide'));
      await level(1); // 7
      h.window.dispatchEvent(new h.window.Event('pageshow'));
      await level(1); // 8
      await partial({ ordinal: 0, text: 'hello there' });
      shot(); // 9: the outward morph's first paint, before any frame, keeps the pulse
      await level(1); // 10: live preview, outward
      for (const [id, timer] of [...h.timers].filter(([, timer]) => timer.delay === 232)) { h.timers.delete(id); timer.fn(); }
      h.flush();
      await level(1); // 11: landed
      await partial({ ordinal: 0, text: 'hello there', status: 'retrying', statusOrdinal: 1 });
      await level(1); // 12: transcription notice
      await partial({ ordinal: 0, text: 'hello there', status: 'recovered', statusOrdinal: 1 });
      await partial({ ordinal: 1, text: 'hello friends', corrections: {
        baseOrdinal: 0, tailStart: 0, edits: [{ start: 6, end: 13, fromStart: 6, fromEnd: 11 }]
      } });
      await level(1); // 13: preview again, through corrections
      // The light never subscribes to the level: under reduced motion, accepted levels repaint nothing.
      h.reduced(true);
      expect(h.canvas2d.glow()).toBeNull();
      const stillDraws = h.canvas2d.draws(h.target);
      for (const value of [0.5, 1]) {
        if (withLevels) await h.send({ type: 'recording_level', intentId: 'a', sessionId: 's-a', measuredAtMs: now, level: value });
      }
      expect(h.canvas2d.draws(h.target)).toBe(stillDraws);
      h.reduced(false);
      // Same session, other intent: only the intent guard keeps this null from retiring the pulse.
      await level(null, 'foreign', now, 's-a'); // 14: still pulsing
      await h.send({ type: 'recording_progress', intentId: 'a', sessionId: 's-a', elapsedMs: 540_000, limitMs: 600_000 });
      shot(); // 15: the warning's first paint, before any frame, holds no pulse
      await level(1); // 16: final-minute warning
      await h.state('stopping');
      await level(1); // 17: stopped
      await partial({ phase: 'completed', ordinal: 2, text: '' });
      await h.state('idle');
      await partial({ dictationId: 'b', eligible: false });
      await h.state('recording');
      await level(1, 'b'); // 18: next intent, while the last preview returns
      await level(null, 'b'); // 19: retired
      await level(1, 'b'); // 20: stays retired
      await partial({ dictationId: 'c', eligible: false });
      await level(1, 'c'); // 21
      const begin: EchoRuntimeEvent = { type: 'partial_transcript_changed', projection: {
        dictationId: 'd', eligible: false, phase: 'active', ordinal: -1, text: '', changedWords: []
      } };
      if (withLevels) await h.send(begin, {
        type: 'recording_level', intentId: 'd', sessionId: 's-d', measuredAtMs: now, level: 0
      });
      else await h.send(begin);
      expect(h.canvas2d.glow()).toBeNull();
      tick(16);
      shot(); // 22: a new input arrived after clear but before a painter tick
      await level(1, 'd'); // 23
      await h.send({ type: 'recording_progress', intentId: 'd', sessionId: 's-d', elapsedMs: 500, limitMs: 600_000, microphoneFallback: true });
      shot(); // 24: fallback hides both boosts immediately
      await level(1, 'd'); // 25
      await h.send({ type: 'recording_progress', intentId: 'd', sessionId: 's-d', elapsedMs: 5000, limitMs: 600_000 });
      await level(1, 'd'); // 26
      await h.send({ type: 'error', code: 'capture_failed', message: '' });
      expect(h.canvas2d.glow()).toBeNull();
      tick(16); // Compare the first error frame on its restarted cycle in both runs.
      shot(); // 27
      await level(1, 'd'); // 28
      return shots;
    } finally { Date.now = original; await h.cleanup(); }
  }
  const voiced = await run(true);
  const quiet = await run(false);
  const pulsed = voiced.map((shot, index) => {
    expect(shot.where).toBe(quiet[index].where);
    expect(quiet[index].glowing).toBeFalse();
    expect(shot.glowing, `shot ${index}`).toBe(!shot.texture.every((value, i) => value === quiet[index].texture[i]));
    const boost = voiceBoost(shot.texture, quiet[index].texture);
    expect(boost.violations).toBe(0);
    if (boost.ratio === 1) expect(shot.texture).toEqual(quiet[index].texture);
    return boost.ratio > 1.15 ? shot.where : boost.ratio === 1 ? '' : `partial ${boost.ratio}`;
  });
  expect(pulsed).toEqual([
    '', 'orb', 'orb', '', '', 'orb', '', '', 'orb', 'pill', 'pill',
    'pill', '', 'pill', 'pill', '', '', '', 'pill', '', '',
    'pill', '', 'pill', '', '', 'pill', '', ''
  ]);
});
