import { roundedRectPerimeter, sweepHeadDistance, sweepLightPieces } from './outline-particles';

const SWEEP_VIEW_WIDTH = 332;
const SWEEP_VIEW_HEIGHT = 48;
const SWEEP_RECT_X = 1;
const SWEEP_RECT_Y = 1;
const SWEEP_RECT_WIDTH = 330;
const SWEEP_RECT_HEIGHT = 46;
const SWEEP_RECT_RADIUS = 23;
const SWEEP_BLEED_PX = 4;

const PERIMETER = roundedRectPerimeter(SWEEP_RECT_WIDTH, SWEEP_RECT_HEIGHT, SWEEP_RECT_RADIUS);
const CORE_PIECES = sweepLightPieces(PERIMETER, 128);
const BLOOM_PIECES = sweepLightPieces(PERIMETER, 32);

function deriveSegmentAlphas(pieces: ReadonlyArray<{ opacity: number }>): ReadonlyArray<number> {
  return pieces.map((_, m) => {
    let transmission = 1;
    for (let k = m; k < pieces.length; k++) {
      transmission *= 1 - pieces[k].opacity;
    }
    return 1 - transmission;
  });
}

const CORE_STEP = CORE_PIECES[0].length;
const BLOOM_STEP = BLOOM_PIECES[0].length;
const CORE_DASH = [CORE_STEP, PERIMETER - CORE_STEP];
const BLOOM_DASH = [BLOOM_STEP, PERIMETER - BLOOM_STEP];
const CORE_ALPHAS = deriveSegmentAlphas(CORE_PIECES);
const BLOOM_ALPHAS = deriveSegmentAlphas(BLOOM_PIECES);

export type SweepPainterOptions = {
  eligible: boolean;
  reducedMotion: boolean;
  warning: boolean;
};

export type SweepPainter = {
  update(options: SweepPainterOptions): void;
  dispose(): void;
};

type SweepLayer = {
  canvas: HTMLCanvasElement;
  ctx: CanvasRenderingContext2D;
  lineWidth: number;
  groupOpacity: number;
  pieces: ReadonlyArray<{ length: number; opacity: number }>;
  dash: number[];
  alphas: ReadonlyArray<number>;
};

const NOOP_PAINTER: SweepPainter = {
  update() {},
  dispose() {}
};

/**
 * Trace the closed stadium path clockwise from the SVG rect top-left tangent
 * without Canvas roundRect (unavailable on Chrome 111 / Safari 16.4 / WebKitGTK).
 */
function traceRoundedRect(ctx: CanvasRenderingContext2D): void {
  const left = SWEEP_RECT_X + SWEEP_RECT_RADIUS;
  const right = SWEEP_RECT_X + SWEEP_RECT_WIDTH - SWEEP_RECT_RADIUS;
  const top = SWEEP_RECT_Y;
  const bottom = SWEEP_RECT_Y + SWEEP_RECT_HEIGHT;
  const midY = SWEEP_RECT_Y + SWEEP_RECT_RADIUS;
  ctx.beginPath();
  ctx.moveTo(left, top);
  ctx.lineTo(right, top);
  ctx.arc(right, midY, SWEEP_RECT_RADIUS, -Math.PI / 2, Math.PI / 2, false);
  ctx.lineTo(left, bottom);
  ctx.arc(left, midY, SWEEP_RECT_RADIUS, Math.PI / 2, Math.PI * 1.5, false);
  ctx.closePath();
}

export function createSweepPainter(canvas: HTMLCanvasElement): SweepPainter {
  const ctx2d = canvas.getContext('2d');
  if (!ctx2d) return NOOP_PAINTER;
  const mainCtx: CanvasRenderingContext2D = ctx2d;

  const doc = canvas.ownerDocument;
  const host = canvas.parentElement!;
  const layerConfigs = [
    { lineWidth: 8, groupOpacity: 0.08, pieces: BLOOM_PIECES, dash: BLOOM_DASH, alphas: BLOOM_ALPHAS },
    { lineWidth: 4, groupOpacity: 0.24, pieces: BLOOM_PIECES, dash: BLOOM_DASH, alphas: BLOOM_ALPHAS },
    { lineWidth: 2, groupOpacity: 1, pieces: CORE_PIECES, dash: CORE_DASH, alphas: CORE_ALPHAS }
  ] as const;

  const layers: SweepLayer[] = layerConfigs.map((config) => {
    const offscreen = doc.createElement('canvas');
    return { canvas: offscreen, ctx: offscreen.getContext('2d')!, ...config };
  });

  const toneHost = canvas.closest('[data-tone]');

  let eligible = false;
  let reducedMotion = false;
  let warning = false;
  let initialized = false;
  let frame: number | undefined;
  let loopGeneration = 0;

  let dpr = 0;
  let hostWidth = 0;
  let hostHeight = 0;
  let pixelWidth = 0;
  let pixelHeight = 0;

  let strokeColor = '#ffffff';
  let lastTone = toneHost?.getAttribute('data-tone') ?? null;

  function readToneColor(): void {
    lastTone = toneHost?.getAttribute('data-tone') ?? null;
    const raw = getComputedStyle(canvas).stroke.trim();
    if (!raw) return;
    mainCtx.strokeStyle = strokeColor;
    mainCtx.strokeStyle = raw;
    strokeColor = mainCtx.strokeStyle as string;
  }

  function syncSize(): boolean {
    const nextDpr = window.devicePixelRatio;
    const nextHostWidth = host.clientWidth || SWEEP_VIEW_WIDTH;
    const nextHostHeight = host.clientHeight || SWEEP_VIEW_HEIGHT;
    if (nextDpr === dpr && nextHostWidth === hostWidth && nextHostHeight === hostHeight) {
      return false;
    }

    dpr = nextDpr;
    hostWidth = nextHostWidth;
    hostHeight = nextHostHeight;

    const nextPixelWidth = Math.round((nextHostWidth + SWEEP_BLEED_PX * 2) * nextDpr);
    const nextPixelHeight = Math.round((nextHostHeight + SWEEP_BLEED_PX * 2) * nextDpr);
    if (nextPixelWidth !== pixelWidth || nextPixelHeight !== pixelHeight) {
      pixelWidth = nextPixelWidth;
      pixelHeight = nextPixelHeight;
      canvas.width = pixelWidth;
      canvas.height = pixelHeight;
      for (let i = 0; i < layers.length; i++) {
        layers[i].canvas.width = pixelWidth;
        layers[i].canvas.height = pixelHeight;
      }
    }
    return true;
  }

  function paint(now: number): void {
    if (window.devicePixelRatio !== dpr) {
      syncSize();
    }
    if (reducedMotion) {
      mainCtx.setTransform(1, 0, 0, 1, 0, 0);
      mainCtx.clearRect(0, 0, canvas.width, canvas.height);
      return;
    }

    const head = sweepHeadDistance(now, PERIMETER);
    const scaleX = hostWidth / SWEEP_VIEW_WIDTH;
    const scaleY = hostHeight / SWEEP_VIEW_HEIGHT;
    const offsetX = dpr * SWEEP_BLEED_PX;
    const offsetY = dpr * SWEEP_BLEED_PX;

    for (let l = 0; l < layers.length; l++) {
      const layer = layers[l];
      const ctx = layer.ctx;
      ctx.setTransform(1, 0, 0, 1, 0, 0);
      ctx.clearRect(0, 0, layer.canvas.width, layer.canvas.height);
      ctx.setTransform(dpr * scaleX, 0, 0, dpr * scaleY, offsetX, offsetY);
      ctx.globalCompositeOperation = 'lighter';
      ctx.strokeStyle = strokeColor;
      ctx.lineWidth = layer.lineWidth;
      ctx.lineCap = 'butt';
      ctx.lineJoin = 'miter';
      ctx.setLineDash(layer.dash);
      traceRoundedRect(ctx);
      const pieces = layer.pieces;
      const alphas = layer.alphas;
      for (let m = 0; m < pieces.length; m++) {
        ctx.globalAlpha = alphas[m];
        ctx.lineDashOffset = pieces[m].length - head;
        ctx.stroke();
      }
    }

    mainCtx.setTransform(1, 0, 0, 1, 0, 0);
    mainCtx.clearRect(0, 0, canvas.width, canvas.height);
    for (let l = 0; l < layers.length; l++) {
      const layer = layers[l];
      mainCtx.globalAlpha = layer.groupOpacity;
      mainCtx.drawImage(layer.canvas, 0, 0);
    }
  }

  function stopLoop(): void {
    loopGeneration++;
    if (frame !== undefined) {
      cancelAnimationFrame(frame);
      frame = undefined;
    }
  }

  function startLoop(): void {
    const generation = ++loopGeneration;
    const tick = (now: number) => {
      if (generation !== loopGeneration) return;
      frame = undefined;
      paint(now);
      frame = requestAnimationFrame(tick);
    };
    frame = requestAnimationFrame(tick);
  }

  function update(next: SweepPainterOptions): void {
    const prevCanAnimate = initialized && eligible && !reducedMotion;
    const prevWarning = warning;
    const prevReduced = reducedMotion;
    eligible = next.eligible;
    reducedMotion = next.reducedMotion;
    warning = next.warning;
    const canAnimate = eligible && !reducedMotion;
    const now = performance.now();

    if (!initialized || prevWarning !== warning || (toneHost?.getAttribute('data-tone') ?? null) !== lastTone) {
      readToneColor();
    }

    if (!canAnimate) {
      stopLoop();
      if (!initialized || (reducedMotion && !prevReduced)) {
        paint(now);
      }
      initialized = true;
      return;
    }

    if (!initialized || !prevCanAnimate) {
      syncSize();
      paint(now);
      initialized = true;
      startLoop();
    }
  }

  const resizeObserver = new ResizeObserver(() => {
    if (eligible && !reducedMotion && syncSize()) {
      paint(performance.now());
    }
  });
  resizeObserver.observe(host);

  let toneObserver: MutationObserver | undefined;
  if (toneHost) {
    toneObserver = new MutationObserver(() => {
      if (toneHost.getAttribute('data-tone') === lastTone) return;
      readToneColor();
    });
    toneObserver.observe(toneHost, { attributes: true, attributeFilter: ['data-tone'] });
  }

  function dispose(): void {
    stopLoop();
    resizeObserver.disconnect();
    toneObserver?.disconnect();
    canvas.width = 0;
    canvas.height = 0;
    for (let i = 0; i < layers.length; i++) {
      layers[i].canvas.width = 0;
      layers[i].canvas.height = 0;
    }
  }

  return { update, dispose };
}
