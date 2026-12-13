import { expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { Window, type Element, type HTMLCanvasElement } from 'happy-dom';
import { clientHarness } from './helpers/mount-svelte';
import { compileRenderer, sourcePath } from './helpers/render-svelte';
import * as outline from '../src/lib/ui/overlay/outline-particles';

const overlayShellCss = readFileSync(new URL('../src/lib/ui/overlay/overlay-shell.css', import.meta.url), 'utf8');

const perimeter = outline.roundedRectPerimeter(330, 46, 23);
const tailLength = 80 + perimeter * 400 / 2400;
function tailOpacity(behind: number, perimeter: number): number {
  return Math.max(0, 1 - behind / (80 + perimeter * 400 / 2400));
}

type PathOp =
  | { type: 'beginPath' }
  | { type: 'moveTo'; x: number; y: number }
  | { type: 'lineTo'; x: number; y: number }
  | { type: 'arc'; x: number; y: number; r: number; start: number; end: number; ccw: boolean }
  | { type: 'closePath' };

type StrokeCall = {
  dash: number[];
  offset: number;
  lineWidth: number;
  lineCap: string;
  lineJoin: string;
  alpha: number;
  compositeOp: string;
  strokeStyle: string;
  transform: number[];
};

type CompositeCall = {
  source: HTMLCanvasElement;
  dx: number;
  dy: number;
  alpha: number;
  compositeOp: string;
  transform: number[];
};

type RecordedContext = {
  canvas: HTMLCanvasElement;
  path: PathOp[];
  strokes: StrokeCall[];
  composites: CompositeCall[];
  totalComposites: number;
  globalCompositeOperation: string;
};

// Substitute only the unavailable Canvas 2D context in happy-dom (code-health Tests 8).
function installCanvas2D(
  win: Window,
  isValidStroke: (value: string) => boolean = (value) => value.length > 0 && value !== 'none'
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
  proto.getContext = function (
    this: HTMLCanvasElement,
    kind: string
  ) {
    if (kind !== '2d') return null;
    trackCanvas(this);
    let record = contexts.get(this);
    if (!record) {
      let currentDash: number[] = [];
      let currentTransform = [1, 0, 0, 1, 0, 0];
      let currentStrokeStyle = '#000000';
      const state: RecordedContext & Record<string, unknown> = {
        canvas: this,
        path: [],
        strokes: [],
        composites: [],
        totalComposites: 0,
        lineWidth: 1,
        lineCap: 'butt',
        lineJoin: 'miter',
        lineDashOffset: 0,
        globalAlpha: 1,
        globalCompositeOperation: 'source-over',
        get strokeStyle() {
          return currentStrokeStyle;
        },
        set strokeStyle(value: string) {
          if (typeof value === 'string' && isValidStroke(value)) {
            currentStrokeStyle = value;
          }
        },
        setTransform(a: number, b: number, c: number, d: number, e: number, f: number) {
          currentTransform = [a, b, c, d, e, f];
        },
        clearRect() {
          state.path = [];
          state.strokes = [];
          state.composites = [];
        },
        beginPath() {
          state.path = [{ type: 'beginPath' }];
        },
        moveTo(x: number, y: number) {
          state.path.push({ type: 'moveTo', x, y });
        },
        lineTo(x: number, y: number) {
          state.path.push({ type: 'lineTo', x, y });
        },
        arc(x: number, y: number, r: number, start: number, end: number, ccw = false) {
          state.path.push({ type: 'arc', x, y, r, start, end, ccw });
        },
        closePath() {
          state.path.push({ type: 'closePath' });
        },
        roundRect() {
          throw new Error('roundRect is unavailable on required Chrome 111 / Safari 16.4 / WebKitGTK targets');
        },
        setLineDash(segments: number[]) {
          currentDash = [...segments];
        },
        stroke() {
          state.strokes.push({
            dash: [...currentDash],
            offset: state.lineDashOffset as number,
            lineWidth: state.lineWidth as number,
            lineCap: state.lineCap as string,
            lineJoin: state.lineJoin as string,
            alpha: state.globalAlpha as number,
            compositeOp: state.globalCompositeOperation,
            strokeStyle: state.strokeStyle as string,
            transform: [...currentTransform]
          });
        },
        drawImage(source: HTMLCanvasElement, dx: number, dy: number) {
          state.totalComposites++;
          state.composites.push({
            source,
            dx,
            dy,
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
    restore() { proto.getContext = originalGetContext; },
    mainContext(target: Element): RecordedContext {
      const canvas = target.querySelector<HTMLCanvasElement>('[data-outline-particles]')!;
      return contexts.get(canvas)!;
    },
    layerContexts(target: Element): RecordedContext[] {
      return this.mainContext(target).composites.map((composite) => contexts.get(composite.source)!);
    },
    readHead(target: Element): number {
      const core = this.layerContexts(target)[2];
      const firstStroke = core.strokes[0];
      return firstStroke.dash[0] - firstStroke.offset;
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

// Keep: explicit eligibility and remounts paint the current lap and own one cancellable loop.
test('one frame loop follows explicit eligibility and motion and releases on detach', async () => {
  const mounted = await clientHarness(`<script>
    import Outline from '${sourcePath('src/lib/ui/overlay/OutlineParticles.svelte')}';
    let visible = $state(true), eligible = $state(false), reducedMotion = $state(false);
    export function show(value) { visible = value; }
    export function allow(value) { eligible = value; }
    export function reduce(value) { reducedMotion = value; }
  </script>{#if visible}<Outline {eligible} {reducedMotion} />{/if}`);
  const canvas2d = installCanvas2D(mounted.window);
  try {
    const component = mounted.mount() as { show(value: boolean): void; allow(value: boolean): void; reduce(value: boolean): void };
    const canvas = () => mounted.target.querySelector<HTMLCanvasElement>('[data-outline-particles]')!;
    expect(canvas().tagName).toBe('CANVAS');
    expect(canvas().getAttribute('aria-hidden')).toBe('true');
    expect(canvas().style.getPropertyValue('--sweep-head')).toBe('');
    expect(mounted.frames.size).toBe(0);
    mounted.elapse(600); component.allow(true); mounted.flush();
    expect(canvas2d.readHead(mounted.target)).toBeCloseTo(outline.sweepHeadDistance(600, perimeter));
    expect(mounted.frames.size).toBe(1);
    mounted.frame(3600); expect(canvas2d.readHead(mounted.target)).toBeCloseTo(perimeter / 2);
    const stale = [...mounted.frames.values()][0];
    component.allow(false); mounted.flush(); expect(mounted.frames.size).toBe(0);
    mounted.elapse(3900);
    component.allow(true); mounted.flush(); expect(mounted.frames.size).toBe(1);
    stale(4000); expect(mounted.frames.size).toBe(1);
    expect(canvas2d.readHead(mounted.target)).toBeCloseTo(outline.sweepHeadDistance(3900, perimeter));
    const compositesBeforeReduce = canvas2d.mainContext(mounted.target).totalComposites;
    component.reduce(true); mounted.flush(); expect(mounted.frames.size).toBe(0);
    expect(canvas2d.mainContext(mounted.target).totalComposites).toBe(compositesBeforeReduce);
    expect(canvas2d.mainContext(mounted.target).composites).toHaveLength(0);
    mounted.elapse(4200);
    component.reduce(false); mounted.flush(); expect(mounted.frames.size).toBe(1);
    expect(canvas2d.readHead(mounted.target)).toBeCloseTo(outline.sweepHeadDistance(4200, perimeter));
    const firstCanvases = [...canvas2d.createdCanvases];
    component.show(false); mounted.flush(); expect(mounted.frames.size).toBe(0);
    expect(firstCanvases.every((c) => c.width === 0 && c.height === 0)).toBe(true);
    mounted.elapse(4500);
    component.show(true); mounted.flush();
    expect(canvas2d.readHead(mounted.target)).toBeCloseTo(outline.sweepHeadDistance(4500, perimeter));
    expect(mounted.frames.size).toBe(1);
    await mounted.unmount();
    expect(mounted.frames.size).toBe(0); expect(mounted.listeners.size).toBe(0);
    expect(canvas2d.createdCanvases.every((c) => c.width === 0 && c.height === 0)).toBe(true);
    stale(4800); expect(mounted.frames.size).toBe(0);
  } finally { canvas2d.restore(); await mounted.cleanup(); }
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

// Keep: unfiltered canvas bloom and core share the same tapered sweep, isolated from the static glow and warning base.
test('static outline glow is isolated from the tapered bloom and clean sweep head', async () => {
  const render = await compileRenderer(`<script>import Outline from '${sourcePath('src/lib/ui/overlay/OutlineParticles.svelte')}';</script><Outline /><Outline warning />`);
  const window = new Window();
  try {
    window.document.body.innerHTML = render();
    const outlines = [...window.document.querySelectorAll('.outline-particles')];
    expect(outlines).toHaveLength(2);
    const ids = outlines.flatMap(root => [...root.querySelectorAll('filter')].map(filter => filter.id));
    expect(ids).toHaveLength(2);
    expect(new Set(ids).size).toBe(ids.length);
    expect(outlines[0].querySelector('.outline-warning-base')).toBeNull();
    expect(outlines[1].querySelector('.outline-warning-base .outline-line')).not.toBeNull();
    expect(outlines[1].querySelector('.outline-layers')?.classList.contains('warning-light')).toBe(true);
    for (const root of outlines) {
      const sweep = root.querySelector('[data-outline-particles]')!;
      expect(sweep.tagName).toBe('CANVAS');
      expect(sweep.getAttribute('aria-hidden')).toBe('true');
      expect(root.querySelector('.outline-tail-core')).toBeNull();
      expect(root.querySelector('.outline-tail-bloom')).toBeNull();
      for (let node: Element | null = sweep; node; node = node.parentElement) {
        expect(node.hasAttribute('filter')).toBe(false);
      }
      const line = root.querySelector('.outline-static .outline-line')!;
      expect(line.hasAttribute('filter')).toBe(true);
      expect(line.closest('svg')).not.toBeNull();
      expect(root.querySelectorAll('feDropShadow')).toHaveLength(1);
      expect(root.querySelector('.outline-core')).toBeNull();
      expect(root.querySelector('.outline-head')).toBeNull();
      const local = [...root.querySelectorAll('filter')].map(filter => `url(#${filter.id})`);
      const references = [...root.querySelectorAll('[filter]')].map(node => node.getAttribute('filter'));
      expect(references).toHaveLength(1);
      expect(references.every(reference => local.includes(reference!))).toBe(true);
    }
  } finally { await window.happyDOM.close(); }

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
    Object.defineProperty(layersHost, 'clientWidth', { configurable: true, get: () => 300 });
    Object.defineProperty(layersHost, 'clientHeight', { configurable: true, get: () => 40 });
    resizeObserver.notify(layersHost);
    mounted.frame(600);
    const head = outline.sweepHeadDistance(600, perimeter);
    const main = canvas2d.mainContext(mounted.target);
    expect(main.composites).toHaveLength(3);
    expect(main.composites.map((c) => c.alpha)).toEqual([0.08, 0.24, 1]);
    expect(main.composites.every((c) => c.compositeOp === 'source-over')).toBe(true);
    expect(new Set(main.composites.map((c) => c.source)).size).toBe(3);
    expect(main.composites.every((c) => c.dx === 0 && c.dy === 0 && c.transform.join(',') === '1,0,0,1,0,0')).toBe(true);

    const corePieces = outline.sweepLightPieces(perimeter, 128);
    const bloomPieces = outline.sweepLightPieces(perimeter, 32);
    const expectedLayers = [
      { lineWidth: 8, pieces: bloomPieces },
      { lineWidth: 4, pieces: bloomPieces },
      { lineWidth: 2, pieces: corePieces }
    ];
    const layers = canvas2d.layerContexts(mounted.target);
    for (let index = 0; index < expectedLayers.length; index++) {
      const layer = layers[index];
      const expected = expectedLayers[index];
      const count = expected.pieces.length;
      const step = expected.pieces[0].length;
      expect(layer.path).toEqual([
        { type: 'beginPath' },
        { type: 'moveTo', x: 24, y: 1 },
        { type: 'lineTo', x: 308, y: 1 },
        { type: 'arc', x: 308, y: 24, r: 23, start: -Math.PI / 2, end: Math.PI / 2, ccw: false },
        { type: 'lineTo', x: 24, y: 47 },
        { type: 'arc', x: 24, y: 24, r: 23, start: Math.PI / 2, end: Math.PI * 1.5, ccw: false },
        { type: 'closePath' }
      ]);
      expect(layer.strokes).toHaveLength(count);
      expect(Math.abs(layer.strokes[0].alpha - 1)).toBeLessThanOrEqual(1e-9);
      expect(Math.abs(layer.strokes[count - 1].alpha - 1 / count)).toBeLessThanOrEqual(1e-9);
      for (let i = 0; i < count; i++) {
        const stroke = layer.strokes[i];
        const piece = expected.pieces[i];
        const derivedAlpha =
          1 - expected.pieces.slice(i).reduce((transmission, item) => transmission * (1 - item.opacity), 1);
        expect(stroke.lineWidth).toBe(expected.lineWidth);
        expect(stroke.lineCap).toBe('butt');
        expect(stroke.lineJoin).toBe('miter');
        expect(stroke.compositeOp).toBe('lighter');
        expect(stroke.dash).toHaveLength(2);
        expect(stroke.dash[0]).toBeCloseTo(step);
        expect(stroke.dash[1]).toBeCloseTo(perimeter - step);
        expect(stroke.offset).toBeCloseTo(piece.length - head);
        expect(stroke.alpha).toBeCloseTo(derivedAlpha, 12);
        expect(stroke.strokeStyle).toBe('color-mix(in srgb, #bdeeff, #fff 70%)');
        expect(stroke.transform[0]).toBeCloseTo(300 / 332);
        expect(stroke.transform[3]).toBeCloseTo(40 / 48);
        expect(stroke.transform.slice(4)).toEqual([4, 4]);
      }
    }

    // Steady frames do not resize backing stores; DPR change resizes main and offscreen buffers once.
    const mainCanvas = main.canvas;
    expect([mainCanvas.width, mainCanvas.height]).toEqual([308, 48]);
    expect(layers.every((layer) => layer.canvas.width === 308 && layer.canvas.height === 48)).toBe(true);
    const resizesAtDpr1 = canvas2d.resizeCounts.get(mainCanvas)!;
    mounted.frame(616);
    mounted.frame(632);
    expect(canvas2d.resizeCounts.get(mainCanvas)).toBe(resizesAtDpr1);
    (mounted.window as unknown as { devicePixelRatio: number }).devicePixelRatio = 2;
    mounted.frame(648);
    expect([mainCanvas.width, mainCanvas.height]).toEqual([616, 96]);
    expect(layers.every((layer) => layer.canvas.width === 616 && layer.canvas.height === 96)).toBe(true);
    expect(layers[2].strokes[0].transform[0]).toBeCloseTo(2 * (300 / 332));
    expect(layers[2].strokes[0].transform[3]).toBeCloseTo(2 * (40 / 48));
    expect(layers[2].strokes[0].transform.slice(4)).toEqual([8, 8]);
    const resizesAtDpr2 = canvas2d.resizeCounts.get(mainCanvas)!;
    expect(resizesAtDpr2).toBe(resizesAtDpr1 + 1);
    mounted.frame(664);
    expect(canvas2d.resizeCounts.get(mainCanvas)).toBe(resizesAtDpr2);
    await mounted.unmount();
  } finally { canvas2d.restore(); await mounted.cleanup(); }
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
    const mainCanvas = main.canvas;
    const layers = canvas2d.layerContexts(mounted.target);
    expect([mainCanvas.width, mainCanvas.height]).toEqual([308, 48]);
    const compositesBefore = main.totalComposites;
    const resizesBefore = canvas2d.resizeCounts.get(mainCanvas)!;
    expect(mounted.frames.size).toBe(1);

    // Changing host size resizes and repaints inside the ResizeObserver callback before the next rAF.
    width = 260;
    height = 44;
    mounted.elapse(116);
    resizeObserver.notify(layersHost);
    expect([mainCanvas.width, mainCanvas.height]).toEqual([268, 52]);
    expect(layers.every((layer) => layer.canvas.width === 268 && layer.canvas.height === 52)).toBe(true);
    expect(canvas2d.resizeCounts.get(mainCanvas)).toBe(resizesBefore + 1);
    expect(main.totalComposites).toBe(compositesBefore + 3);
    expect(layers[2].strokes[0].transform[0]).toBeCloseTo(260 / 332);
    expect(layers[2].strokes[0].transform[3]).toBeCloseTo(44 / 48);
    expect(layers[2].strokes[0].transform.slice(4)).toEqual([4, 4]);
    expect(canvas2d.readHead(mounted.target)).toBeCloseTo(outline.sweepHeadDistance(116, perimeter));
    expect(mounted.frames.size).toBe(1);

    // Duplicate ResizeObserver notification with the same size neither reallocates nor repaints.
    const compositesAt260 = main.totalComposites;
    const resizesAt260 = canvas2d.resizeCounts.get(mainCanvas)!;
    resizeObserver.notify(layersHost);
    expect(canvas2d.resizeCounts.get(mainCanvas)).toBe(resizesAt260);
    expect(main.totalComposites).toBe(compositesAt260);

    // Changing host size and DPR while keeping pixel dimensions identical repaints without reallocating.
    (mounted.window as unknown as { devicePixelRatio: number }).devicePixelRatio = 2;
    width = 126;
    height = 18;
    resizeObserver.notify(layersHost);
    expect([mainCanvas.width, mainCanvas.height]).toEqual([268, 52]);
    expect(canvas2d.resizeCounts.get(mainCanvas)).toBe(resizesAt260);
    expect(main.totalComposites).toBe(compositesAt260 + 3);
    expect(layers[2].strokes[0].transform[0]).toBeCloseTo(2 * (126 / 332));
    expect(layers[2].strokes[0].transform[3]).toBeCloseTo(2 * (18 / 48));
    expect(layers[2].strokes[0].transform.slice(4)).toEqual([8, 8]);

    await mounted.unmount();
    expect(resizeObserver.count).toBe(0);
  } finally { canvas2d.restore(); await mounted.cleanup(); }
});

test('tone changes read computed canvas stroke once, apply in the same frame, ignore unrelated mutations and keep last accepted colour', async () => {
  const mounted = await clientHarness(`<script>
    import Outline from '${sourcePath('src/lib/ui/overlay/OutlineParticles.svelte')}';
    let eligible = $state(true), warning = $state(false);
    let tone = $state('active');
    export function setTone(nextTone, nextWarning = false) {
      tone = nextTone; warning = nextWarning;
    }
    export function allow(value) { eligible = value; }
  </script><main data-tone={tone}><Outline {eligible} reducedMotion={false} {warning} /></main>`);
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
    const component = mounted.mount() as {
      setTone(tone: string, warning?: boolean): void;
      allow(value: boolean): void;
    };
    const canvas = mounted.target.querySelector<HTMLCanvasElement>('[data-outline-particles]')!;
    const main = mounted.target.querySelector('main')!;
    const coreColor = () => canvas2d.layerContexts(mounted.target)[2].strokes[0].strokeStyle;

    expect(coreColor()).toBe('color-mix(in srgb, #bdeeff, #fff 70%)');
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

    // Transition active -> handsFree at t=100 applies the new stroke in the same frame with one style read.
    mounted.elapse(100);
    component.setTone('handsFree', false);
    mounted.flush();
    await Promise.resolve();
    expect(styleReads).toBe(2);
    mounted.frame(100);
    expect(coreColor()).toBe('color-mix(in srgb, #ffd18a, #fff 70%)');
    mounted.frame(180);
    mounted.frame(260);
    expect(coreColor()).toBe('color-mix(in srgb, #ffd18a, #fff 70%)');
    expect(styleReads).toBe(2);

    // Transition to warning applies the 20% warning rule in the same frame with one style read.
    mounted.elapse(300);
    component.setTone('warning', true);
    mounted.flush();
    await Promise.resolve();
    expect(styleReads).toBe(3);
    mounted.frame(300);
    expect(coreColor()).toBe('color-mix(in srgb, #ff5b64, #fff 20%)');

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
    expect(coreColor()).toBe('color-mix(in srgb, #b26bff, #fff 70%)');
    expect(styleReads).toBe(4);

    // Warning prop change alone still re-reads computed stroke.
    component.setTone('copied', true);
    mounted.flush();
    await Promise.resolve();
    expect(styleReads).toBe(5);

    // A stroke string rejected by the Canvas 2D context keeps the last accepted colour.
    overrideStroke = 'not-a-color';
    component.setTone('error', false);
    mounted.flush();
    await Promise.resolve();
    expect(styleReads).toBe(6);
    mounted.frame(400);
    expect(coreColor()).toBe('color-mix(in srgb, #b26bff, #fff 70%)');
    expect(styleTargets.every((el) => el === canvas)).toBe(true);
    await mounted.unmount();
  } finally { canvas2d.restore(); await mounted.cleanup(); }
});
