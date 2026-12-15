import {
  ORB_BINS,
  ORB_BOX_PX,
  ORB_CENTER_PX,
  ORB_DRIFT_X_PERIOD_S,
  ORB_DRIFT_X_PX,
  ORB_DRIFT_Y_PERIOD_S,
  ORB_DRIFT_Y_PX,
  ORB_RADIUS_PX,
  PROFILE_HALF_SPAN_PX,
  PROFILE_SPAN_PX,
  REST_LINE_COLOR,
  REST_LINE_HEIGHT_PX,
  REST_LINE_WIDTH_PX,
  STILL_PHASE,
  WARNING_BASE_COLOR,
  addHighlights,
  buildProfile,
  evalCyclePhase,
  evalSpinPhase,
  fillLightTexture,
  pair,
  profileRows,
  type LightPhase,
  type TonePair
} from './border-light';
import type { TonePose } from './state-tone';

const TAU = Math.PI * 2;
const BIN_ANGLE_STEP = TAU / ORB_BINS;
// Tangent chord at radius + 1 px (0.1 px wider than at r = 20) closes rotated slice joins without double-brightening glow.
const ORB_SLICE_W = 2 * (ORB_RADIUS_PX + 1) * Math.tan(BIN_ANGLE_STEP / 2);
const ORB_SLICE_HALF_W = ORB_SLICE_W / 2;

export type OrbPainterUpdate = {
  pose: TonePose;
  eligible: boolean;
  reducedMotion: boolean;
  warning: boolean;
  transitionMs: number;
  readColor: () => string;
  readSpeed: () => number;
};

export type OrbLightPainter = {
  setLightCanvas(canvas: HTMLCanvasElement): void;
  clearLightCanvas(canvas: HTMLCanvasElement): void;
  setBaseCanvas(canvas: HTMLCanvasElement): void;
  clearBaseCanvas(canvas: HTMLCanvasElement): void;
  update(options: OrbPainterUpdate): void;
  dispose(): void;
};

function readBaseColor(canvas: HTMLCanvasElement, ctx: CanvasRenderingContext2D): string {
  const raw = getComputedStyle(canvas).color.trim();
  if (!raw) return WARNING_BASE_COLOR;
  ctx.fillStyle = WARNING_BASE_COLOR;
  ctx.fillStyle = raw;
  return typeof ctx.fillStyle === 'string' && ctx.fillStyle ? ctx.fillStyle : WARNING_BASE_COLOR;
}

export function createOrbLightPainter(doc: Document): OrbLightPainter {
  const texCanvas = doc.createElement('canvas');
  const texCtx = texCanvas.getContext('2d');

  const lightBuffer = new Float32Array(ORB_BINS * 3);
  const cosDpr = new Float64Array(ORB_BINS);
  const sinDpr = new Float64Array(ORB_BINS);
  const phase: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };

  let lightCanvas: HTMLCanvasElement | undefined;
  let lightCtx: CanvasRenderingContext2D | null = null;
  let baseCanvas: HTMLCanvasElement | undefined;
  let baseCtx: CanvasRenderingContext2D | null = null;
  let baseColor = WARNING_BASE_COLOR;

  let dpr = 0;
  let pixelSize = 0;
  let texRows = 0;
  let profile: Float32Array = new Float32Array(0);
  let texImageData: ImageData | null = null;

  let cachedColorStr = '';
  const cachedPair: TonePair = pair('#bdeeff', [
    [0, 0, 0],
    [0, 0, 0]
  ]);

  let eligible = false;
  let reducedMotion = false;
  let warning = false;
  let targetPose: TonePose = 'rest';
  let transitionMs = 300;
  let readColor: () => string = () => REST_LINE_COLOR;
  let readSpeed: () => number = () => 1;

  let fromRest = 1;
  let fromHalo = 0;
  let fromRing = 0;
  let curRest = 1;
  let curHalo = 0;
  let curRing = 0;
  let tweenStart = 0;
  let tweenDuration = 0;
  let transitioning = false;

  let orbClock = 0;
  let lastFrameTime: number | undefined;
  let frame: number | undefined;
  let loopGeneration = 0;
  let initialized = false;
  let disposed = false;

  const resizeObserver = new ResizeObserver(() => {
    if (disposed || !lightCanvas) return;
    if (syncSize() && (eligible || reducedMotion)) {
      paint(performance.now(), !eligible || reducedMotion);
    }
  });

  function syncBackingStores(): void {
    if (lightCanvas && (lightCanvas.width !== pixelSize || lightCanvas.height !== pixelSize)) {
      lightCanvas.width = pixelSize;
      lightCanvas.height = pixelSize;
    }
    if (baseCanvas && (baseCanvas.width !== pixelSize || baseCanvas.height !== pixelSize)) {
      baseCanvas.width = pixelSize;
      baseCanvas.height = pixelSize;
    }
  }

  function syncSize(): boolean {
    const rawDpr = window.devicePixelRatio;
    const nextDpr = Number.isFinite(rawDpr) && rawDpr > 0 ? rawDpr : 1;
    const nextPixelSize = Math.round(ORB_BOX_PX * nextDpr);
    const nextRows = profileRows(nextDpr);
    const changed = nextDpr !== dpr || nextPixelSize !== pixelSize || nextRows !== texRows;

    if (changed) {
      dpr = nextDpr;
      pixelSize = nextPixelSize;
      texRows = nextRows;
      profile = buildProfile(dpr);
      for (let i = 0; i < ORB_BINS; i++) {
        const angle = (i + 0.5) * BIN_ANGLE_STEP;
        cosDpr[i] = dpr * Math.cos(angle);
        sinDpr[i] = dpr * Math.sin(angle);
      }
      if (texCtx) {
        texCanvas.width = ORB_BINS;
        texCanvas.height = texRows;
        texImageData = texCtx.createImageData(ORB_BINS, texRows);
      }
    }

    syncBackingStores();
    return changed;
  }

  function snapWeights(pose: TonePose): void {
    curRest = pose === 'rest' ? 1 : 0;
    curHalo = pose === 'halo' ? 1 : 0;
    curRing = pose === 'ring' ? 1 : 0;
    fromRest = curRest;
    fromHalo = curHalo;
    fromRing = curRing;
    transitioning = false;
  }

  function paint(now: number, settle: boolean): void {
    if (!lightCanvas || !lightCtx || !texCtx) return;
    const currentDpr = window.devicePixelRatio;
    if ((Number.isFinite(currentDpr) && currentDpr > 0 ? currentDpr : 1) !== dpr || !texImageData) {
      syncSize();
    }
    if (!texImageData) return;

    if (settle || reducedMotion || !transitioning) {
      snapWeights(targetPose);
    } else {
      const raw = tweenDuration > 0 ? (now - tweenStart) / tweenDuration : 1;
      const progress = raw < 0 ? 0 : raw > 1 ? 1 : raw;
      const inv = 1 - progress;
      const eased = 1 - inv * inv * inv;
      const goalRest = targetPose === 'rest' ? 1 : 0;
      const goalHalo = targetPose === 'halo' ? 1 : 0;
      const goalRing = targetPose === 'ring' ? 1 : 0;
      curRest = fromRest + (goalRest - fromRest) * eased;
      curHalo = fromHalo + (goalHalo - fromHalo) * eased;
      curRing = fromRing + (goalRing - fromRing) * eased;
      if (progress >= 1) {
        snapWeights(targetPose);
      }
    }

    lightCtx.setTransform(1, 0, 0, 1, 0, 0);
    lightCtx.globalCompositeOperation = 'source-over';
    lightCtx.globalAlpha = 1;
    lightCtx.clearRect(0, 0, pixelSize, pixelSize);

    if (curRest > 0.001) {
      lightCtx.setTransform(dpr, 0, 0, dpr, 0, 0);
      lightCtx.globalAlpha = curRest;
      lightCtx.fillStyle = REST_LINE_COLOR;
      lightCtx.fillRect(
        ORB_CENTER_PX - REST_LINE_WIDTH_PX / 2,
        ORB_CENTER_PX - REST_LINE_HEIGHT_PX / 2,
        REST_LINE_WIDTH_PX,
        REST_LINE_HEIGHT_PX
      );
    }

    const lightAlpha = curHalo + curRing;
    if (lightAlpha > 0.001) {
      const colorStr = readColor();
      if (colorStr !== cachedColorStr) {
        cachedColorStr = colorStr;
        pair(colorStr, cachedPair);
      }

      lightBuffer.fill(0);
      if (reducedMotion) {
        addHighlights(lightBuffer, ORB_BINS, STILL_PHASE, cachedPair, 'orb', 1);
      } else {
        if (curHalo > 0.001) {
          evalCyclePhase(orbClock, phase);
          addHighlights(lightBuffer, ORB_BINS, phase, cachedPair, 'orb', curHalo / lightAlpha);
        }
        if (curRing > 0.001) {
          evalSpinPhase(orbClock, phase);
          addHighlights(lightBuffer, ORB_BINS, phase, cachedPair, 'orb', curRing / lightAlpha);
        }
      }

      fillLightTexture(lightBuffer, profile, ORB_BINS, texRows, texImageData.data);
      texCtx.putImageData(texImageData, 0, 0);

      const pageSec = now / 1000;
      const ox = reducedMotion ? 0 : ORB_DRIFT_X_PX * Math.sin((TAU * pageSec) / ORB_DRIFT_X_PERIOD_S);
      const oy = reducedMotion ? 0 : ORB_DRIFT_Y_PX * Math.cos((TAU * pageSec) / ORB_DRIFT_Y_PERIOD_S);
      const cx = (ORB_CENTER_PX + ox) * dpr;
      const cy = (ORB_CENTER_PX + oy) * dpr;

      lightCtx.globalAlpha = lightAlpha;
      const sliceTop = -ORB_RADIUS_PX - PROFILE_HALF_SPAN_PX;
      for (let i = 0; i < ORB_BINS; i++) {
        const j = i * 3;
        if (lightBuffer[j] < 0.5 && lightBuffer[j + 1] < 0.5 && lightBuffer[j + 2] < 0.5) continue;
        const c = cosDpr[i];
        const s = sinDpr[i];
        lightCtx.setTransform(c, s, -s, c, cx, cy);
        lightCtx.drawImage(texCanvas, i, 0, 1, texRows, -ORB_SLICE_HALF_W, sliceTop, ORB_SLICE_W, PROFILE_SPAN_PX);
      }
    }

    if (warning && baseCanvas && baseCtx) {
      baseCtx.setTransform(1, 0, 0, 1, 0, 0);
      baseCtx.globalCompositeOperation = 'source-over';
      baseCtx.globalAlpha = 1;
      baseCtx.clearRect(0, 0, pixelSize, pixelSize);
      baseCtx.drawImage(lightCanvas, 0, 0);
      baseCtx.globalCompositeOperation = 'source-in';
      baseCtx.fillStyle = baseColor;
      baseCtx.fillRect(0, 0, pixelSize, pixelSize);
    }
  }

  function stopLoop(): void {
    loopGeneration++;
    if (frame !== undefined) {
      cancelAnimationFrame(frame);
      frame = undefined;
    }
    lastFrameTime = undefined;
  }

  function startLoop(): void {
    const generation = ++loopGeneration;
    const tick = (now: number) => {
      if (disposed || generation !== loopGeneration) return;
      frame = undefined;
      if (!eligible || reducedMotion) {
        lastFrameTime = undefined;
        return;
      }
      if (lastFrameTime !== undefined && now > lastFrameTime) {
        orbClock += ((now - lastFrameTime) / 1000) * (readSpeed() / 3);
      }
      lastFrameTime = now;
      paint(now, false);
      if (targetPose !== 'rest' || transitioning) {
        frame = requestAnimationFrame(tick);
      } else {
        lastFrameTime = undefined;
      }
    };
    frame = requestAnimationFrame(tick);
  }

  function setLightCanvas(canvas: HTMLCanvasElement): void {
    if (disposed) return;
    if (lightCanvas && lightCanvas !== canvas) {
      resizeObserver.disconnect();
    }
    lightCanvas = canvas;
    lightCtx = canvas.getContext('2d');
    resizeObserver.observe(canvas);
    syncSize();
  }

  function clearLightCanvas(canvas: HTMLCanvasElement): void {
    canvas.width = 0;
    canvas.height = 0;
    if (lightCanvas === canvas) {
      resizeObserver.disconnect();
      lightCanvas = undefined;
      lightCtx = null;
    }
  }

  function setBaseCanvas(canvas: HTMLCanvasElement): void {
    if (disposed) return;
    baseCanvas = canvas;
    baseCtx = canvas.getContext('2d');
    if (baseCtx) {
      baseColor = readBaseColor(canvas, baseCtx);
    }
    syncBackingStores();
  }

  function clearBaseCanvas(canvas: HTMLCanvasElement): void {
    canvas.width = 0;
    canvas.height = 0;
    if (baseCanvas === canvas) {
      baseCanvas = undefined;
      baseCtx = null;
    }
  }

  function update(next: OrbPainterUpdate): void {
    if (disposed) return;
    const now = performance.now();
    const prevWarning = warning;
    const prevPose = targetPose;
    eligible = next.eligible;
    reducedMotion = next.reducedMotion;
    warning = next.warning;
    transitionMs = next.transitionMs;
    readColor = next.readColor;
    readSpeed = next.readSpeed;

    if (!initialized) {
      targetPose = next.pose;
      snapWeights(targetPose);
      syncSize();
      if (!eligible || reducedMotion || targetPose === 'rest') {
        stopLoop();
        paint(now, true);
      } else {
        paint(now, false);
        startLoop();
      }
      initialized = true;
      return;
    }

    if (next.pose !== prevPose) {
      targetPose = next.pose;
      if (reducedMotion || !eligible || transitionMs <= 0) {
        snapWeights(targetPose);
      } else {
        fromRest = curRest;
        fromHalo = curHalo;
        fromRing = curRing;
        tweenStart = now;
        tweenDuration = transitionMs;
        transitioning = true;
      }
    }

    if (reducedMotion) {
      stopLoop();
      syncSize();
      paint(now, true);
      return;
    }

    if (!eligible) {
      stopLoop();
      snapWeights(targetPose);
      return;
    }

    if (targetPose === 'rest' && !transitioning) {
      stopLoop();
      syncSize();
      paint(now, true);
      return;
    }

    if (frame === undefined) {
      syncSize();
      paint(now, false);
      startLoop();
    } else if (prevWarning !== warning) {
      syncSize();
      paint(now, false);
    }
  }

  function dispose(): void {
    if (disposed) return;
    disposed = true;
    stopLoop();
    resizeObserver.disconnect();
    if (lightCanvas) {
      lightCanvas.width = 0;
      lightCanvas.height = 0;
      lightCanvas = undefined;
      lightCtx = null;
    }
    if (baseCanvas) {
      baseCanvas.width = 0;
      baseCanvas.height = 0;
      baseCanvas = undefined;
      baseCtx = null;
    }
    texCanvas.width = 0;
    texCanvas.height = 0;
    texImageData = null;
  }

  return { setLightCanvas, clearLightCanvas, setBaseCanvas, clearBaseCanvas, update, dispose };
}
