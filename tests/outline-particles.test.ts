import { expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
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

const overlayShellCss = readFileSync(new URL('../src/lib/ui/overlay/overlay-shell.css', import.meta.url), 'utf8');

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

function expectedPillTexture(color: string, clockMs: number | null, dpr = 1): Uint8ClampedArray {
  const profile = buildProfile(dpr);
  const light = new Float32Array(PILL_BINS * 3);
  const tonePair = pair(color, [
    [0, 0, 0],
    [0, 0, 0]
  ]);
  if (clockMs === null) {
    addHighlights(light, PILL_BINS, STILL_PHASE, tonePair, 'pill');
  } else {
    const phase = { white: 0, color: 0, gap: 0, stretch: 1 };
    evalCyclePhase(clockMs / 1000, phase);
    addHighlights(light, PILL_BINS, phase, tonePair, 'pill');
  }
  const rgba = new Uint8ClampedArray(PILL_BINS * profile.length * 4);
  fillLightTexture(light, profile, PILL_BINS, profile.length, rgba);
  return rgba;
}

// Substitute only the unavailable Canvas 2D context in happy-dom (code-health Tests 8).
function installCanvas2D(
  win: Window,
  isValidColor: (value: string) => boolean = (value) => value.length > 0 && value !== 'none'
) {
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
          if (typeof value === 'string' && isValidColor(value)) {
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
    mainContext(target: Element): RecordedContext {
      const canvas = target.querySelector<HTMLCanvasElement>('[data-outline-particles]')!;
      return contexts.get(canvas)!;
    },
    textureContext(target: Element): RecordedContext {
      const firstDraw = this.mainContext(target).draws[0];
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

// Keep: explicit eligibility, reduced-motion still pose, zero per-frame DOM writes and detach cleanup.
test('one frame loop follows explicit eligibility and motion, writes no DOM per frame and releases on detach', async () => {
  const mounted = await clientHarness(`<script>
    import Outline from '${sourcePath('src/lib/ui/overlay/OutlineParticles.svelte')}';
    let visible = $state(true), eligible = $state(false), reducedMotion = $state(false);
    export function show(value) { visible = value; }
    export function allow(value) { eligible = value; }
    export function reduce(value) { reducedMotion = value; }
  </script>{#if visible}<Outline {eligible} {reducedMotion} />{/if}`);
  const canvas2d = installCanvas2D(mounted.window);
  try {
    Object.defineProperty(mounted.window, 'devicePixelRatio', { configurable: true, writable: true, value: 1 });
    const component = mounted.mount() as { show(value: boolean): void; allow(value: boolean): void; reduce(value: boolean): void };
    const canvas = () => mounted.target.querySelector<HTMLCanvasElement>('[data-outline-particles]')!;
    expect(canvas().tagName).toBe('CANVAS');
    expect(canvas().getAttribute('aria-hidden')).toBe('true');
    expect(canvas().classList.contains('border-light')).toBe(true);
    expect(canvas().style.getPropertyValue('--sweep-head')).toBe('');
    expect(mounted.frames.size).toBe(0);
    expect(canvas2d.mainContext(mounted.target).totalDraws).toBe(0);

    mounted.elapse(600);
    component.allow(true);
    mounted.flush();
    expect(canvas2d.textureContext(mounted.target).lastTexture).toEqual(expectedPillTexture('#bdeeff', 600, 1));
    expect(mounted.frames.size).toBe(1);

    // Zero setAttribute or style writes inside .outline-particles across 30 animated frames.
    const outlineRoot = mounted.target.querySelector('.outline-particles')!;
    // An inline style write also arrives here: the DOM under test stores it with setAttribute('style').
    let outlineDomWrites = 0;
    const origSetAttr = mounted.window.Element.prototype.setAttribute;
    mounted.window.Element.prototype.setAttribute = function (this: Element, name: string, value: string) {
      if (outlineRoot.contains(this)) outlineDomWrites++;
      return origSetAttr.call(this, name, value);
    };
    try {
      for (let i = 1; i <= 30; i++) mounted.frame(600 + i * 16);
    } finally {
      mounted.window.Element.prototype.setAttribute = origSetAttr;
    }
    expect(outlineDomWrites).toBe(0);
    expect(canvas().getAttribute('style')).toBeNull();
    expect(outlineRoot.getAttribute('style')).toBeNull();

    mounted.frame(3600);
    expect(canvas2d.textureContext(mounted.target).lastTexture).toEqual(expectedPillTexture('#bdeeff', 3600, 1));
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
    expect(canvas2d.textureContext(mounted.target).lastTexture).toEqual(expectedPillTexture('#bdeeff', 3900, 1));

    // Reduced motion stops the loop and paints one deterministic still rest pose (3 straight segments, 0 frames).
    component.reduce(true);
    mounted.flush();
    expect(mounted.frames.size).toBe(0);
    expect(canvas2d.textureContext(mounted.target).lastTexture).toEqual(expectedPillTexture('#bdeeff', null, 1));
    const drawsAfterReduce = canvas2d.mainContext(mounted.target).totalDraws;
    expect(canvas2d.mainContext(mounted.target).draws).toHaveLength(3);
    mounted.frame(4100);
    expect(canvas2d.mainContext(mounted.target).totalDraws).toBe(drawsAfterReduce);

    // Resuming normal motion continues on the page clock.
    mounted.elapse(4200);
    component.reduce(false);
    mounted.flush();
    expect(mounted.frames.size).toBe(1);
    expect(canvas2d.textureContext(mounted.target).lastTexture).toEqual(expectedPillTexture('#bdeeff', 4200, 1));

    const firstCanvases = [...canvas2d.createdCanvases];
    component.show(false);
    mounted.flush();
    expect(mounted.frames.size).toBe(0);
    expect(firstCanvases.every((c) => c.width === 0 && c.height === 0)).toBe(true);
    mounted.elapse(4500);
    component.show(true);
    mounted.flush();
    expect(canvas2d.textureContext(mounted.target).lastTexture).toEqual(expectedPillTexture('#bdeeff', 4500, 1));
    expect(mounted.frames.size).toBe(1);
    await mounted.unmount();
    expect(mounted.frames.size).toBe(0);
    expect(mounted.listeners.size).toBe(0);
    expect(canvas2d.createdCanvases.every((c) => c.width === 0 && c.height === 0)).toBe(true);
    stale(4800);
    expect(mounted.frames.size).toBe(0);
  } finally {
    canvas2d.restore();
    await mounted.cleanup();
  }
});

function installResizeObserver(mounted: Awaited<ReturnType<typeof clientHarness>>) {
  const active = new Map<{ callback: () => void }, Set<Element>>();
  mounted.install(
    'ResizeObserver',
    class {
      private entry: { callback: () => void };
      constructor(callback: () => void) {
        this.entry = { callback };
        active.set(this.entry, new Set());
      }
      observe(target: Element) {
        active.get(this.entry)?.add(target);
      }
      disconnect() {
        active.delete(this.entry);
      }
    }
  );
  return {
    get count() {
      return active.size;
    },
    notify(target: Element) {
      for (const [{ callback }, targets] of [...active]) if (targets.has(target)) callback();
    }
  };
}

// Keep: no permanent static outline or SVG filter; warning mounts its own dim-red base; backing/texture match DPR 1 and 2.
test('pill outline drops static SVG filter, keeps warning base, and maps 256-bin texture at DPR 1 and 2', async () => {
  const render = await compileRenderer(`<script>import Outline from '${sourcePath('src/lib/ui/overlay/OutlineParticles.svelte')}';</script><Outline /><Outline warning />`);
  const window = new Window();
  try {
    window.document.body.innerHTML = render();
    const outlines = [...window.document.querySelectorAll('.outline-particles')];
    expect(outlines).toHaveLength(2);
    expect(outlines[0].querySelector('.outline-warning-base')).toBeNull();
    expect(outlines[0].querySelector('.outline-layers')?.classList.contains('warning-light')).toBe(false);
    expect(outlines[1].querySelector('.outline-warning-base .outline-line')).not.toBeNull();
    expect(outlines[1].querySelector('.outline-layers')?.classList.contains('warning-light')).toBe(true);
    for (const root of outlines) {
      const canvas = root.querySelector('[data-outline-particles]')!;
      expect(canvas.tagName).toBe('CANVAS');
      expect(canvas.getAttribute('aria-hidden')).toBe('true');
      expect(canvas.classList.contains('border-light')).toBe(true);
      expect(canvas.classList.contains('outline-light')).toBe(false);
      expect(root.querySelector('.outline-static')).toBeNull();
      expect(root.querySelectorAll('filter')).toHaveLength(0);
      expect(root.querySelectorAll('feDropShadow')).toHaveLength(0);
      expect(root.querySelector('.outline-core')).toBeNull();
      expect(root.querySelector('.outline-head')).toBeNull();
    }
  } finally {
    await window.happyDOM.close();
  }

  const mounted = await clientHarness(`<script>
    import Outline from '${sourcePath('src/lib/ui/overlay/OutlineParticles.svelte')}';
  </script><main data-tone="active"><Outline eligible /></main>`);
  mounted.window.document.head.innerHTML = `<style>${overlayShellCss}</style>`;
  const canvas2d = installCanvas2D(mounted.window);
  const resizeObserver = installResizeObserver(mounted);
  try {
    Object.defineProperty(mounted.window, 'devicePixelRatio', { configurable: true, writable: true, value: 1 });
    mounted.mount();
    const layersHost = mounted.target.querySelector('.outline-layers')!;
    let hostWidth = 332;
    let hostHeight = 48;
    Object.defineProperty(layersHost, 'clientWidth', { configurable: true, get: () => hostWidth });
    Object.defineProperty(layersHost, 'clientHeight', { configurable: true, get: () => hostHeight });
    resizeObserver.notify(layersHost);
    const main = canvas2d.mainContext(mounted.target);
    const tex = canvas2d.textureContext(mounted.target);
    const mainCanvas = main.canvas;

    // Default 332x48 host with 4 px bleed: 340x56 backing and 256x11 texture at DPR 1.
    expect([mainCanvas.width, mainCanvas.height]).toEqual([340, 56]);
    expect(tex.lastTextureSize).toEqual({ width: PILL_BINS, height: 11 });

    // Travel frame at t = 600 ms exercises both straight stretches and rotated end slices, skipping dark bins.
    mounted.frame(600);
    expect(main.draws.length).toBeGreaterThan(3);
    expect(main.draws.length).toBeLessThanOrEqual(55);
    expect(main.draws.every((d) => d.source === tex.canvas && d.compositeOp === 'source-over' && d.alpha === 1)).toBe(true);
    expect(main.draws.some((d) => d.sw === PILL_HALF_STRAIGHT_BINS && d.dw === 142 && d.dh === 5)).toBe(true);
    expect(main.draws.some((d) => d.sw === PILL_BOTTOM_STRAIGHT_BINS && d.dw === 284 && d.dh === 5)).toBe(true);
    expect(main.draws.some((d) => d.sw === 1 && d.dh === 5)).toBe(true);

    // Steady frames do not resize backing stores; DPR 2 resizes once to 680x112 and texture 256x21.
    const resizesAtDpr1 = canvas2d.resizeCounts.get(mainCanvas)!;
    mounted.frame(616);
    mounted.frame(632);
    expect(canvas2d.resizeCounts.get(mainCanvas)).toBe(resizesAtDpr1);
    (mounted.window as unknown as { devicePixelRatio: number }).devicePixelRatio = 2;
    mounted.frame(648);
    expect([mainCanvas.width, mainCanvas.height]).toEqual([680, 112]);
    expect(tex.lastTextureSize).toEqual({ width: PILL_BINS, height: 21 });
    const resizesAtDpr2 = canvas2d.resizeCounts.get(mainCanvas)!;
    expect(resizesAtDpr2).toBe(resizesAtDpr1 + 1);
    mounted.frame(664);
    expect(canvas2d.resizeCounts.get(mainCanvas)).toBe(resizesAtDpr2);

    // Non-uniform morph dimensions scale straight transforms and keep 4*dpr bleed offset.
    hostWidth = 300;
    hostHeight = 40;
    resizeObserver.notify(layersHost);
    expect([mainCanvas.width, mainCanvas.height]).toEqual([616, 96]);
    const topStraight = main.draws.find((d) => d.sw === PILL_HALF_STRAIGHT_BINS)!;
    expect(topStraight.transform[0]).toBeCloseTo(2 * (300 / 332));
    expect(topStraight.transform[3]).toBeCloseTo(2 * (40 / 48));
    expect(topStraight.transform.slice(4)).toEqual([8, 8]);

    await mounted.unmount();
  } finally {
    canvas2d.restore();
    await mounted.cleanup();
  }
});

test('ResizeObserver resizes backing stores and repaints before the next animation frame', async () => {
  const mounted = await clientHarness(`<script>
    import Outline from '${sourcePath('src/lib/ui/overlay/OutlineParticles.svelte')}';
  </script><main data-tone="active"><Outline eligible /></main>`);
  mounted.window.document.head.innerHTML = `<style>${overlayShellCss}</style>`;
  const canvas2d = installCanvas2D(mounted.window);
  const resizeObserver = installResizeObserver(mounted);
  try {
    Object.defineProperty(mounted.window, 'devicePixelRatio', { configurable: true, writable: true, value: 1 });
    mounted.mount();
    expect(resizeObserver.count).toBe(1);
    const layersHost = mounted.target.querySelector('.outline-layers')!;
    let width = 300;
    let height = 40;
    Object.defineProperty(layersHost, 'clientWidth', { configurable: true, get: () => width });
    Object.defineProperty(layersHost, 'clientHeight', { configurable: true, get: () => height });
    resizeObserver.notify(layersHost);
    mounted.frame(100);

    const main = canvas2d.mainContext(mounted.target);
    const tex = canvas2d.textureContext(mounted.target);
    const mainCanvas = main.canvas;
    expect([mainCanvas.width, mainCanvas.height]).toEqual([308, 48]);
    const putsBefore = tex.putCount;
    const resizesBefore = canvas2d.resizeCounts.get(mainCanvas)!;
    const texResizesBefore = canvas2d.resizeCounts.get(tex.canvas)!;
    expect(mounted.frames.size).toBe(1);

    // Changing host size resizes main canvas and repaints inside the ResizeObserver callback without resizing texture.
    width = 260;
    height = 44;
    mounted.elapse(116);
    resizeObserver.notify(layersHost);
    expect([mainCanvas.width, mainCanvas.height]).toEqual([268, 52]);
    expect(canvas2d.resizeCounts.get(mainCanvas)).toBe(resizesBefore + 1);
    expect(canvas2d.resizeCounts.get(tex.canvas)).toBe(texResizesBefore);
    expect(tex.putCount).toBe(putsBefore + 1);
    const topAfterResize = main.draws.find((d) => d.sw === PILL_HALF_STRAIGHT_BINS)!;
    expect(topAfterResize.transform[0]).toBeCloseTo(260 / 332);
    expect(topAfterResize.transform[3]).toBeCloseTo(44 / 48);
    expect(topAfterResize.transform.slice(4)).toEqual([4, 4]);
    expect(tex.lastTexture).toEqual(expectedPillTexture('#bdeeff', 116, 1));
    expect(mounted.frames.size).toBe(1);

    // Duplicate ResizeObserver notification with the same size neither reallocates nor repaints.
    const putsAt260 = tex.putCount;
    const resizesAt260 = canvas2d.resizeCounts.get(mainCanvas)!;
    resizeObserver.notify(layersHost);
    expect(canvas2d.resizeCounts.get(mainCanvas)).toBe(resizesAt260);
    expect(tex.putCount).toBe(putsAt260);

    // Changing host size and DPR while keeping pixel dimensions identical repaints without reallocating main canvas.
    (mounted.window as unknown as { devicePixelRatio: number }).devicePixelRatio = 2;
    width = 126;
    height = 18;
    resizeObserver.notify(layersHost);
    expect([mainCanvas.width, mainCanvas.height]).toEqual([268, 52]);
    expect(canvas2d.resizeCounts.get(mainCanvas)).toBe(resizesAt260);
    expect(tex.lastTextureSize).toEqual({ width: PILL_BINS, height: 21 });
    expect(tex.putCount).toBe(putsAt260 + 1);
    const topAtDpr2 = main.draws.find((d) => d.sw === PILL_HALF_STRAIGHT_BINS)!;
    expect(topAtDpr2.transform[0]).toBeCloseTo(2 * (126 / 332));
    expect(topAtDpr2.transform[3]).toBeCloseTo(2 * (18 / 48));
    expect(topAtDpr2.transform.slice(4)).toEqual([8, 8]);

    await mounted.unmount();
    expect(resizeObserver.count).toBe(0);
  } finally {
    canvas2d.restore();
    await mounted.cleanup();
  }
});

test('tone changes read computed canvas stroke once, encode the tone pair in texture bytes, ignore unrelated mutations and keep last accepted colour', async () => {
  const mounted = await clientHarness(`<script>
    import Outline from '${sourcePath('src/lib/ui/overlay/OutlineParticles.svelte')}';
    let eligible = $state(true), reducedMotion = $state(false), warning = $state(false);
    let tone = $state('active');
    export function setTone(nextTone, nextWarning = false) {
      tone = nextTone; warning = nextWarning;
    }
    export function allow(value) { eligible = value; }
    export function reduce(value) { reducedMotion = value; }
  </script><main data-tone={tone}><Outline {eligible} {reducedMotion} {warning} /></main>`);
  mounted.window.document.head.innerHTML = `<style>${overlayShellCss}</style>`;
  const canvas2d = installCanvas2D(
    mounted.window,
    (value) => value.length > 0 && value !== 'none' && value !== 'not-a-color'
  );
  let styleReads = 0;
  let overrideStroke: string | null = null;
  const styleTargets: Element[] = [];
  const originalGetComputedStyle = mounted.window.getComputedStyle.bind(mounted.window);
  const trackedGetComputedStyle = ((el: Element) => {
    styleReads++;
    styleTargets.push(el);
    if (overrideStroke !== null) {
      const stroke = overrideStroke;
      return {
        stroke,
        getPropertyValue: (name: string) => (name === 'stroke' ? stroke : '')
      } as unknown as ReturnType<typeof originalGetComputedStyle>;
    }
    return originalGetComputedStyle(el);
  }) as typeof mounted.window.getComputedStyle;
  mounted.window.getComputedStyle = trackedGetComputedStyle;
  mounted.install('getComputedStyle', trackedGetComputedStyle);
  try {
    Object.defineProperty(mounted.window, 'devicePixelRatio', { configurable: true, writable: true, value: 1 });
    const component = mounted.mount() as {
      setTone(tone: string, warning?: boolean): void;
      allow(value: boolean): void;
      reduce(value: boolean): void;
    };
    const canvas = mounted.target.querySelector<HTMLCanvasElement>('[data-outline-particles]')!;
    const main = mounted.target.querySelector('main')!;
    const tex = () => canvas2d.textureContext(mounted.target);

    expect(tex().lastTexture).toEqual(expectedPillTexture('#bdeeff', 0, 1));
    expect(styleReads).toBe(1);
    mounted.frame(16);
    mounted.frame(32);
    mounted.frame(48);
    expect(styleReads).toBe(1);

    // Unrelated style and class writes on the tone host do not trigger computed style reads.
    main.classList.add('has-preview');
    main.setAttribute('style', '--unrelated: 1');
    await Promise.resolve();
    expect(styleReads).toBe(1);

    // Transition active -> handsFree at t=100 keeps position and applies the new pair on the next frame with one style read.
    mounted.elapse(100);
    component.setTone('handsFree', false);
    mounted.flush();
    await Promise.resolve();
    expect(styleReads).toBe(2);
    mounted.frame(100);
    expect(tex().lastTexture).toEqual(expectedPillTexture('#ffd18a', 100, 1));
    mounted.frame(180);
    mounted.frame(260);
    expect(tex().lastTexture).toEqual(expectedPillTexture('#ffd18a', 260, 1));
    expect(styleReads).toBe(2);

    // Transition to warning applies raw --outline-core (#ff5b64, no white mix) with one style read.
    mounted.elapse(300);
    component.setTone('warning', true);
    mounted.flush();
    await Promise.resolve();
    expect(styleReads).toBe(3);
    mounted.frame(300);
    expect(tex().lastTexture).toEqual(expectedPillTexture('#ff5b64', 300, 1));

    // Tone change while suppressed paints the new colour immediately on resume with one style read.
    component.allow(false);
    mounted.flush();
    component.setTone('copied', false);
    mounted.flush();
    await Promise.resolve();
    expect(styleReads).toBe(4);
    mounted.elapse(360);
    component.allow(true);
    mounted.flush();
    expect(tex().lastTexture).toEqual(expectedPillTexture('#b26bff', 360, 1));
    expect(styleReads).toBe(4);

    // A stroke string rejected by the Canvas 2D context keeps the last accepted colour.
    overrideStroke = 'not-a-color';
    component.setTone('error', false);
    mounted.flush();
    await Promise.resolve();
    expect(styleReads).toBe(5);
    mounted.frame(400);
    expect(tex().lastTexture).toEqual(expectedPillTexture('#b26bff', 400, 1));

    // Tone change under reduced motion repaints the still rest pose in the new colour with zero frames.
    overrideStroke = null;
    component.reduce(true);
    mounted.flush();
    expect(mounted.frames.size).toBe(0);
    component.setTone('success', false);
    mounted.flush();
    await Promise.resolve();
    expect(styleReads).toBe(6);
    expect(tex().lastTexture).toEqual(expectedPillTexture('#47f08a', null, 1));
    expect(mounted.frames.size).toBe(0);

    expect(styleTargets.every((el) => el === canvas)).toBe(true);
    await mounted.unmount();
  } finally {
    canvas2d.restore();
    await mounted.cleanup();
  }
});
