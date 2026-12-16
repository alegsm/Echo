import { expect, test } from 'bun:test';
import { Window, type Element, type HTMLCanvasElement } from 'happy-dom';
import { clientHarness } from './helpers/mount-svelte';
import { compileRenderer, sourcePath } from './helpers/render-svelte';
import * as outline from '../src/lib/ui/overlay/outline-particles';
import {
  PILL_BINS,
  PILL_BOTTOM_STRAIGHT_BINS,
  PILL_HALF_STRAIGHT_BINS,
  STILL_PHASE,
  addHighlights,
  buildProfile,
  evalCyclePhase,
  fillLightTexture,
  pair
} from '../src/lib/ui/overlay/border-light';
import { TONE_COLOR } from '../src/lib/ui/overlay/state-tone';

const perimeter = outline.roundedRectPerimeter(330, 46, 23);
const tailLength = 80 + perimeter * 400 / 2400;
function tailOpacity(behind: number, perimeter: number): number {
  return Math.max(0, 1 - behind / (80 + perimeter * 400 / 2400));
}

type DrawCall = {
  source: HTMLCanvasElement;
  sx: number;
  sy: number;
  sw: number;
  sh: number;
  dx: number;
  dy: number;
  dw: number;
  dh: number;
  alpha: number;
  compositeOp: string;
  transform: number[];
};

type RecordedContext = {
  canvas: HTMLCanvasElement;
  draws: DrawCall[];
  totalDraws: number;
  putCount: number;
  lastTexture: Uint8ClampedArray | null;
  lastTextureSize: { width: number; height: number } | null;
  globalCompositeOperation: string;
};

function expectedPillTexture(color: string, clockSeconds: number | null, dpr = 1): Uint8ClampedArray {
  const profile = buildProfile(dpr);
  const light = new Float32Array(PILL_BINS * 3);
  const tonePair = pair(color, [
    [0, 0, 0],
    [0, 0, 0]
  ]);
  if (clockSeconds === null) {
    addHighlights(light, PILL_BINS, STILL_PHASE, tonePair, 'pill');
  } else {
    const phase = { white: 0, color: 0, gap: 0, stretch: 1 };
    evalCyclePhase(clockSeconds, phase);
    addHighlights(light, PILL_BINS, phase, tonePair, 'pill');
  }
  const rgba = new Uint8ClampedArray(PILL_BINS * profile.length * 4);
  fillLightTexture(light, profile, PILL_BINS, profile.length, rgba);
  return rgba;
}

// Substitute only the unavailable Canvas 2D context in happy-dom (code-health Tests 8).
function installCanvas2D(win: Window) {
  const contexts = new Map<HTMLCanvasElement, RecordedContext>();
  const createdCanvases: HTMLCanvasElement[] = [];
  const resizeCounts = new Map<HTMLCanvasElement, number>();

  const trackCanvas = (canvas: HTMLCanvasElement) => {
    if (resizeCounts.has(canvas)) return;
    resizeCounts.set(canvas, 0);
    createdCanvases.push(canvas);
    let width = 0;
    let height = 0;
    Object.defineProperty(canvas, 'width', {
      configurable: true,
      get: () => width,
      set: (value: number) => {
        width = value;
        resizeCounts.set(canvas, (resizeCounts.get(canvas) ?? 0) + 1);
      }
    });
    Object.defineProperty(canvas, 'height', {
      configurable: true,
      get: () => height,
      set: (value: number) => {
        height = value;
      }
    });
  };

  const proto = win.HTMLCanvasElement.prototype as unknown as { getContext: (kind: string) => unknown };
  const originalGetContext = proto.getContext;
  proto.getContext = function (this: HTMLCanvasElement, kind: string) {
    if (kind !== '2d') return null;
    trackCanvas(this);
    let record = contexts.get(this);
    if (!record) {
      let currentTransform = [1, 0, 0, 1, 0, 0];
      let currentFillStyle = '#000000';
      const state: RecordedContext & Record<string, unknown> = {
        canvas: this,
        draws: [],
        totalDraws: 0,
        putCount: 0,
        lastTexture: null,
        lastTextureSize: null,
        globalAlpha: 1,
        globalCompositeOperation: 'source-over',
        get fillStyle() {
          return currentFillStyle;
        },
        set fillStyle(value: string) {
          if (typeof value === 'string' && value.length > 0 && value !== 'none') {
            currentFillStyle = value;
          }
        },
        setTransform(a: number, b: number, c: number, d: number, e: number, f: number) {
          currentTransform = [a, b, c, d, e, f];
        },
        clearRect() {
          state.draws = [];
        },
        createImageData(w: number, h: number) {
          return { width: w, height: h, data: new Uint8ClampedArray(w * h * 4) };
        },
        putImageData(image: { width: number; height: number; data: Uint8ClampedArray }) {
          state.putCount++;
          state.lastTextureSize = { width: image.width, height: image.height };
          state.lastTexture = image.data.slice();
        },
        fillRect() {},
        drawImage(
          source: HTMLCanvasElement,
          sx = 0,
          sy = 0,
          sw = source.width,
          sh = source.height,
          dx = 0,
          dy = 0,
          dw = sw,
          dh = sh
        ) {
          state.totalDraws++;
          state.draws.push({
            source,
            sx,
            sy,
            sw,
            sh,
            dx,
            dy,
            dw,
            dh,
            alpha: state.globalAlpha as number,
            compositeOp: state.globalCompositeOperation,
            transform: [...currentTransform]
          });
        }
      };
      record = state;
      contexts.set(this, record);
    }
    return record;
  };

  return {
    contexts,
    createdCanvases,
    resizeCounts,
    restore() {
      proto.getContext = originalGetContext;
    },
    shellContext(target: Element): RecordedContext {
      const canvas = target.querySelector<HTMLCanvasElement>('.shell-light')!;
      return contexts.get(canvas)!;
    },
    textureContext(target: Element): RecordedContext {
      const firstDraw = this.shellContext(target).draws[0];
      return contexts.get(firstDraw.source)!;
    }
  };
}

test('head walks clockwise from the top-left tangent and resumes the monotonic lap', () => {
  expect(perimeter).toBeCloseTo(568 + 46 * Math.PI);
  for (const [time, fraction] of [[0, 0], [600, 0.25], [1200, 0.5], [1800, 0.75], [2400, 0], [3000, 0.25], [24600, 0.25]]) {
    expect(outline.sweepHeadDistance(time, perimeter)).toBeCloseTo(perimeter * fraction);
  }
});

test('tail has one brightest head and fades continuously to the base over about 200px', () => {
  expect(tailOpacity(0, perimeter)).toBe(1);
  let previous = 1;
  for (let behind = 1; behind <= tailLength; behind++) {
    const opacity = tailOpacity(behind, perimeter);
    expect(opacity).toBeLessThan(previous);
    expect(previous - opacity).toBeLessThanOrEqual(0.06);
    expect(opacity).toBeGreaterThanOrEqual(0);
    previous = opacity;
  }
  expect(tailOpacity(tailLength / 2, perimeter)).toBeCloseTo(0.5);
  expect(tailOpacity(tailLength, perimeter)).toBe(0);
  expect(tailOpacity(perimeter - 1, perimeter)).toBe(0);
});

test('nested light layers composite to the linear tail within a 0.06 step', () => {
  const pieces = outline.sweepLightPieces(perimeter, 128);
  expect(pieces).toHaveLength(128);
  const step = tailLength / pieces.length;
  expect(pieces.at(-1)!.length).toBeCloseTo(tailLength);
  let previous = 1;
  for (let index = 0; index <= pieces.length; index++) {
    const composite = 1 - pieces.slice(index).reduce((transmission, piece) => transmission * (1 - piece.opacity), 1);
    expect(composite).toBeCloseTo(tailOpacity(index * step, perimeter), 12);
    expect(previous - composite).toBeLessThanOrEqual(0.06);
    if (index < pieces.length) {
      expect(pieces[index].length).toBeCloseTo((index + 1) * step);
      const midpoint = (index + 0.5) * step;
      expect(Math.abs(composite - tailOpacity(midpoint, perimeter))).toBeLessThanOrEqual(1 / 128);
    }
    previous = composite;
  }
});

// Keep: landed-pill eligibility, reduced-motion still pose, zero per-frame DOM writes and detach cleanup on merged painter.
test('merged painter landed-pill loop follows explicit eligibility and motion, writes no DOM per frame and releases on detach', async () => {
  const mounted = await clientHarness(`<script>
    import OrbLight from '${sourcePath('src/lib/ui/overlay/OrbLight.svelte')}';
    let visible = $state(true), eligible = $state(false), reducedMotion = $state(false);
    let tone = $state('active'), colors = $state(Array(6).fill('${TONE_COLOR.active}'));
    export function show(value) { visible = value; }
    export function allow(value) { eligible = value; }
    export function reduce(value) { reducedMotion = value; }
    export function setTone(nextTone, hex) { tone = nextTone; colors = Array(6).fill(hex); }
  </script>{#if visible}<span class="orb-halo"><OrbLight class="echo-threaded-ring" {eligible} {reducedMotion} {tone} pose="halo" {colors} animationSpeed={3} transitionMs={300} shell={{ phase: 'landed', generation: 1 }} /></span>{/if}`);
  const canvas2d = installCanvas2D(mounted.window);
  try {
    Object.defineProperty(mounted.window, 'devicePixelRatio', { configurable: true, writable: true, value: 1 });
    const component = mounted.mount() as {
      show(value: boolean): void;
      allow(value: boolean): void;
      reduce(value: boolean): void;
      setTone(tone: string, hex: string): void;
    };
    const canvas = () => mounted.target.querySelector<HTMLCanvasElement>('.shell-light')!;
    expect(canvas().tagName).toBe('CANVAS');
    expect(canvas().getAttribute('aria-hidden')).toBe('true');
    expect(mounted.frames.size).toBe(0);

    // Enabling eligibility starts one loop on the orb's integrated clock (starting at 0 s).
    component.allow(true);
    mounted.flush();
    expect(mounted.frames.size).toBe(1);
    expect(canvas2d.textureContext(mounted.target).lastTexture).toEqual(expectedPillTexture(TONE_COLOR.active, 0, 1));

    // Zero setAttribute or style writes inside .orb-halo across 30 animated landed-pill frames.
    const haloRoot = mounted.target.querySelector('.orb-halo')!;
    let domWrites = 0;
    const origSetAttr = mounted.window.Element.prototype.setAttribute;
    mounted.window.Element.prototype.setAttribute = function (this: Element, name: string, value: string) {
      if (haloRoot.contains(this)) domWrites++;
      return origSetAttr.call(this, name, value);
    };
    try {
      for (let i = 0; i < 30; i++) mounted.frame(i * 16);
    } finally {
      mounted.window.Element.prototype.setAttribute = origSetAttr;
    }
    expect(domWrites).toBe(0);
    expect(canvas().getAttribute('style')).toBeNull();
    expect(haloRoot.getAttribute('style')).toBeNull();

    // Integrated clock after 29 steps of 16 ms = 0.464 s.
    expect(canvas2d.textureContext(mounted.target).lastTexture).toEqual(expectedPillTexture(TONE_COLOR.active, (29 * 16) / 1000, 1));

    const stale = [...mounted.frames.values()][0];
    component.allow(false);
    mounted.flush();
    expect(mounted.frames.size).toBe(0);
    mounted.elapse(3900);
    component.allow(true);
    mounted.flush();
    expect(mounted.frames.size).toBe(1);
    stale(4000);
    expect(mounted.frames.size).toBe(1);
    expect(canvas2d.textureContext(mounted.target).lastTexture).toEqual(expectedPillTexture(TONE_COLOR.active, (29 * 16) / 1000, 1));

    // Reduced motion stops the loop and paints one deterministic still rest pose (3 straight segments, 0 frames).
    component.reduce(true);
    mounted.flush();
    expect(mounted.frames.size).toBe(0);
    expect(canvas2d.textureContext(mounted.target).lastTexture).toEqual(expectedPillTexture(TONE_COLOR.active, null, 1));
    const drawsAfterReduce = canvas2d.shellContext(mounted.target).totalDraws;
    expect(canvas2d.shellContext(mounted.target).draws).toHaveLength(3);
    mounted.frame(4100);
    expect(canvas2d.shellContext(mounted.target).totalDraws).toBe(drawsAfterReduce);

    // Tone change under reduced motion repaints the still rest pose in the new colour with zero frames.
    component.setTone('success', TONE_COLOR.success);
    mounted.flush();
    expect(mounted.frames.size).toBe(0);
    expect(canvas2d.textureContext(mounted.target).lastTexture).toEqual(expectedPillTexture(TONE_COLOR.success, null, 1));

    // Detaching zeroes every canvas backing store and stops frames.
    const firstCanvases = [...canvas2d.createdCanvases];
    component.show(false);
    mounted.flush();
    expect(mounted.frames.size).toBe(0);
    expect(firstCanvases.every((c) => c.width === 0 && c.height === 0)).toBe(true);
    await mounted.unmount();
    expect(mounted.frames.size).toBe(0);
    expect(mounted.listeners.size).toBe(0);
    stale(4800);
    expect(mounted.frames.size).toBe(0);
  } finally {
    canvas2d.restore();
    await mounted.cleanup();
  }
});

// Keep: OutlineParticles keeps only the warning-base SVG; merged painter maps 256-bin landed texture at DPR 1 and 2.
test('OutlineParticles mounts only warning base SVG, and merged painter maps 256-bin texture at DPR 1 and 2', async () => {
  const render = await compileRenderer(`<script>import Outline from '${sourcePath('src/lib/ui/overlay/OutlineParticles.svelte')}';</script><Outline /><Outline warning />`);
  const window = new Window();
  try {
    window.document.body.innerHTML = render();
    const outlines = [...window.document.querySelectorAll('.outline-particles')];
    expect(outlines).toHaveLength(2);
    expect(outlines[0].querySelector('.outline-warning-base')).toBeNull();
    expect(outlines[1].querySelector('.outline-warning-base .outline-line')).not.toBeNull();
    for (const root of outlines) {
      expect(root.querySelector('canvas')).toBeNull();
      expect(root.querySelector('[data-outline-particles]')).toBeNull();
      expect(root.querySelector('.outline-layers')).toBeNull();
      expect(root.querySelector('.outline-static')).toBeNull();
      expect(root.querySelectorAll('filter')).toHaveLength(0);
      expect(root.querySelectorAll('feDropShadow')).toHaveLength(0);
    }
  } finally {
    await window.happyDOM.close();
  }

  const mounted = await clientHarness(`<script>
    import OrbLight from '${sourcePath('src/lib/ui/overlay/OrbLight.svelte')}';
    let shell = $state({ phase: 'landed', generation: 1 });
    export function setShell(next) { shell = next; }
  </script><OrbLight class="echo-threaded-ring" eligible tone="active" pose="halo" colors={Array(6).fill('${TONE_COLOR.active}')} animationSpeed={3} transitionMs={300} {shell} />`);
  const canvas2d = installCanvas2D(mounted.window);
  try {
    Object.defineProperty(mounted.window, 'devicePixelRatio', { configurable: true, writable: true, value: 1 });
    const comp = mounted.mount() as { setShell(next: { phase: string; generation: number }): void };
    const shell = canvas2d.shellContext(mounted.target);
    const tex = canvas2d.textureContext(mounted.target);
    const shellCanvas = shell.canvas;

    // Landed 332x48 pill with 4 px bleed: 340x56 backing and 256x11 texture at DPR 1.
    expect([shellCanvas.width, shellCanvas.height]).toEqual([340, 56]);
    expect(tex.lastTextureSize).toEqual({ width: PILL_BINS, height: 11 });

    // Travel frame at t = 600 ms exercises both straight stretches (51 | 26 | 102 | 26 | 51) and rotated end slices.
    mounted.frame(0);
    mounted.frame(600);
    expect(shell.draws.length).toBeGreaterThan(3);
    expect(shell.draws.length).toBeLessThanOrEqual(55);
    expect(shell.draws.every((d) => d.source === tex.canvas && d.compositeOp === 'source-over' && d.alpha === 1)).toBe(true);
    expect(shell.draws.some((d) => d.sw === PILL_HALF_STRAIGHT_BINS && d.dw === 142 && d.dh === 5)).toBe(true);
    expect(shell.draws.some((d) => d.sw === PILL_BOTTOM_STRAIGHT_BINS && d.dw === 284 && d.dh === 5)).toBe(true);
    expect(shell.draws.some((d) => d.sw === 1 && d.dh === 5)).toBe(true);

    // Steady frames do not resize backing stores; DPR 2 resizes once to 680x112 and texture 256x21.
    const resizesAtDpr1 = canvas2d.resizeCounts.get(shellCanvas)!;
    mounted.frame(616);
    mounted.frame(632);
    expect(canvas2d.resizeCounts.get(shellCanvas)).toBe(resizesAtDpr1);
    (mounted.window as unknown as { devicePixelRatio: number }).devicePixelRatio = 2;
    mounted.frame(648);
    expect([shellCanvas.width, shellCanvas.height]).toEqual([680, 112]);
    expect(tex.lastTextureSize).toEqual({ width: PILL_BINS, height: 21 });
    const resizesAtDpr2 = canvas2d.resizeCounts.get(shellCanvas)!;
    expect(resizesAtDpr2).toBe(resizesAtDpr1 + 1);
    mounted.frame(664);
    expect(canvas2d.resizeCounts.get(shellCanvas)).toBe(resizesAtDpr2);

    // Returning to resting releases the shell canvas backing store.
    comp.setShell({ phase: 'resting', generation: 2 });
    mounted.flush();
    expect([shellCanvas.width, shellCanvas.height]).toEqual([0, 0]);

    await mounted.unmount();
  } finally {
    canvas2d.restore();
    await mounted.cleanup();
  }
});
