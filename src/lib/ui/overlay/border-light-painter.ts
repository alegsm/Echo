import {
  CYCLE_ENTRY_S,
  ORB_BINS,
  ORB_BOX_PX,
  ORB_CENTER_PX,
  ORB_GATHER_MS,
  ORB_RADIUS_PX,
  ORB_RISE_MS,
  ORB_SPLIT_MS,
  PILL_BINS,
  PILL_BLEED_PX,
  PILL_BOTTOM_STRAIGHT_BINS,
  PILL_END_BINS,
  PILL_HALF_STRAIGHT_BINS,
  PILL_RADIUS_PX,
  PILL_RECT_HEIGHT_PX,
  PILL_RECT_WIDTH_PX,
  PILL_RECT_X_PX,
  PILL_RECT_Y_PX,
  PILL_VIEW_HEIGHT_PX,
  PILL_VIEW_WIDTH_PX,
  PROFILE_HALF_SPAN_PX,
  PROFILE_SPAN_PX,
  REST_LINE_COLOR,
  REST_LINE_WIDTH_PX,
  STILL_PHASE,
  WARNING_BASE_COLOR,
  addHighlights,
  addRestArc,
  buildProfile,
  cycleLaps,
  evalCyclePhase,
  evalSpinPhase,
  fillLightTexture,
  fillRestLight,
  gatherPhase,
  pair,
  parseRgb,
  profileRows,
  spinLaps,
  type LightPhase,
  type Rgb,
  type TonePair
} from './border-light';
import { ease } from './shell-motion';
import { restartsOrbCycle, type StatusTone, type TonePose } from './state-tone';

const TAU = Math.PI * 2;
const BIN_ANGLE_STEP = TAU / ORB_BINS;
// Tangent chord at radius + 1 px (0.1 px wider than at r = 21) closes rotated slice joins without double-brightening glow.
const ORB_SLICE_W = 2 * (ORB_RADIUS_PX + 1) * Math.tan(BIN_ANGLE_STEP / 2);
const ORB_SLICE_HALF_W = ORB_SLICE_W / 2;
const ORB_BIN_PHI = new Float64Array(ORB_BINS);
const ORB_BIN_COS = new Float64Array(ORB_BINS);
const ORB_BIN_SIN = new Float64Array(ORB_BINS);
for (let i = 0; i < ORB_BINS; i++) {
  const angle = (i + 0.5) * BIN_ANGLE_STEP;
  ORB_BIN_PHI[i] = angle > Math.PI ? angle - TAU : angle;
  ORB_BIN_COS[i] = Math.cos(angle);
  ORB_BIN_SIN[i] = Math.sin(angle);
}

type RestRimStage = 'idle' | 'rise' | 'split' | 'live' | 'gather' | 'drop';

const PILL_DEFAULT_COLOR = '#bdeeff';
const PILL_RIGHT_END_START = PILL_HALF_STRAIGHT_BINS;
const PILL_BOTTOM_START = PILL_RIGHT_END_START + PILL_END_BINS;
const PILL_LEFT_END_START = PILL_BOTTOM_START + PILL_BOTTOM_STRAIGHT_BINS;
const PILL_TOP_LEFT_START = PILL_LEFT_END_START + PILL_END_BINS;

const PILL_LEFT_CENTER_X = PILL_RECT_X_PX + PILL_RADIUS_PX;
const PILL_RIGHT_CENTER_X = PILL_RECT_X_PX + PILL_RECT_WIDTH_PX - PILL_RADIUS_PX;
const PILL_MID_X = PILL_RECT_X_PX + PILL_RECT_WIDTH_PX / 2;
const PILL_TOP_Y = PILL_RECT_Y_PX;
const PILL_BOTTOM_Y = PILL_RECT_Y_PX + PILL_RECT_HEIGHT_PX;
const PILL_MID_Y = PILL_RECT_Y_PX + PILL_RADIUS_PX;
const PILL_STRAIGHT_PX = PILL_RECT_WIDTH_PX - PILL_RADIUS_PX * 2;
const PILL_HALF_STRAIGHT_PX = PILL_STRAIGHT_PX / 2;

const PILL_END_ANGLE_STEP = Math.PI / PILL_END_BINS;
// Match the orb's tangent chord at radius + 1 px to close rotated slice joins on the semicircular ends.
const PILL_SLICE_W = 2 * (PILL_RADIUS_PX + 1) * Math.tan(PILL_END_ANGLE_STEP / 2);
const PILL_SLICE_HALF_W = PILL_SLICE_W / 2;
const PILL_END_COS = new Float64Array(PILL_END_BINS);
const PILL_END_SIN = new Float64Array(PILL_END_BINS);
for (let k = 0; k < PILL_END_BINS; k++) {
  const angle = (k + 0.5) * PILL_END_ANGLE_STEP;
  PILL_END_COS[k] = Math.cos(angle);
  PILL_END_SIN[k] = Math.sin(angle);
}

export type OrbPainterUpdate = {
  tone: StatusTone;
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
  const restLightBuffer = new Float32Array(ORB_BINS * 3);
  fillRestLight(restLightBuffer, ORB_BINS);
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
  let restImageData: ImageData | null = null;
  let texHasRest = false;

  let cachedColorStr = '';
  const cachedPair: TonePair = pair('#bdeeff', [
    [0, 0, 0],
    [0, 0, 0]
  ]);

  let eligible = false;
  let reducedMotion = false;
  let warning = false;
  let lastTone: StatusTone = 'idle';
  let targetPose: TonePose = 'rest';
  let transitionMs = 300;
  let readColor: () => string = () => REST_LINE_COLOR;
  let readSpeed: () => number = () => 1;

  let fromHalo = 1;
  let fromRing = 0;
  let curHalo = 1;
  let curRing = 0;
  let poseTweenStart = 0;
  let poseTweenDuration = 0;
  let poseTransitioning = false;

  let lift = 0;
  let spread = 0;
  let stage: RestRimStage = 'idle';
  let stageFrom = 0;
  let stageStart = 0;
  let stageDuration = 0;
  let cycleAnchor = 0;
  let spinAnchor = 0;

  let orbClock = 0;
  let cycleOrigin = 0;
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
        cosDpr[i] = dpr * ORB_BIN_COS[i];
        sinDpr[i] = dpr * ORB_BIN_SIN[i];
      }
      if (texCtx) {
        texCanvas.width = ORB_BINS;
        texCanvas.height = texRows;
        texImageData = texCtx.createImageData(ORB_BINS, texRows);
        restImageData = texCtx.createImageData(ORB_BINS, texRows);
        fillLightTexture(restLightBuffer, profile, ORB_BINS, texRows, restImageData.data);
        texHasRest = false;
      }
    }

    syncBackingStores();
    return changed;
  }

  function isTransitioning(): boolean {
    return poseTransitioning || (stage !== 'idle' && stage !== 'live');
  }

  function snapPoseWeights(pose: 'halo' | 'ring'): void {
    curHalo = pose === 'halo' ? 1 : 0;
    curRing = pose === 'ring' ? 1 : 0;
    fromHalo = curHalo;
    fromRing = curRing;
    poseTransitioning = false;
  }

  function snapToTarget(): void {
    if (targetPose === 'rest') {
      lift = 0;
      spread = 0;
      stage = 'idle';
      poseTransitioning = false;
    } else {
      lift = 1;
      spread = 1;
      stage = 'live';
      snapPoseWeights(targetPose);
    }
    stageFrom = 0;
    stageDuration = 0;
  }

  function captureAnchors(mode: 'split' | 'gather'): void {
    const cLaps = cycleLaps(orbClock - cycleOrigin);
    const sLaps = spinLaps(orbClock);
    if (mode === 'split') {
      cycleAnchor = Math.floor(cLaps);
      spinAnchor = Math.floor(sLaps);
    } else {
      cycleAnchor = Math.ceil(cLaps);
      spinAnchor = Math.ceil(sLaps);
    }
  }

  function advanceTweens(now: number): void {
    if (poseTransitioning && targetPose !== 'rest') {
      const raw = poseTweenDuration > 0 ? (now - poseTweenStart) / poseTweenDuration : 1;
      const progress = raw < 0 ? 0 : raw > 1 ? 1 : raw;
      const inv = 1 - progress;
      const eased = 1 - inv * inv * inv;
      const goalHalo = targetPose === 'halo' ? 1 : 0;
      const goalRing = targetPose === 'ring' ? 1 : 0;
      curHalo = fromHalo + (goalHalo - fromHalo) * eased;
      curRing = fromRing + (goalRing - fromRing) * eased;
      if (progress >= 1) {
        snapPoseWeights(targetPose);
      }
    }

    if (stage === 'rise') {
      const raw = stageDuration > 0 ? (now - stageStart) / stageDuration : 1;
      if (raw >= 1) {
        lift = 1;
        stage = 'split';
        stageFrom = 0;
        stageStart = stageStart + stageDuration;
        stageDuration = ORB_SPLIT_MS;
        captureAnchors('split');
      } else {
        const progress = raw < 0 ? 0 : raw;
        lift = stageFrom + (1 - stageFrom) * ease(progress);
        spread = 0;
      }
    }

    if (stage === 'split') {
      lift = 1;
      const raw = stageDuration > 0 ? (now - stageStart) / stageDuration : 1;
      if (raw >= 1) {
        spread = 1;
        stage = 'live';
      } else {
        const progress = raw < 0 ? 0 : raw;
        const eased = progress * progress * (3 - 2 * progress);
        spread = stageFrom + (1 - stageFrom) * eased;
      }
    }

    if (stage === 'gather') {
      lift = 1;
      const raw = stageDuration > 0 ? (now - stageStart) / stageDuration : 1;
      if (raw >= 1) {
        spread = 0;
        stage = 'drop';
        stageFrom = 1;
        stageStart = stageStart + stageDuration;
        stageDuration = ORB_RISE_MS;
      } else {
        const progress = raw < 0 ? 0 : raw;
        const eased = progress * progress * (3 - 2 * progress);
        spread = stageFrom * (1 - eased);
      }
    }

    if (stage === 'drop') {
      spread = 0;
      const raw = stageDuration > 0 ? (now - stageStart) / stageDuration : 1;
      if (raw >= 1) {
        lift = 0;
        stage = 'idle';
        poseTransitioning = false;
      } else {
        const progress = raw < 0 ? 0 : raw;
        lift = stageFrom * (1 - ease(progress));
      }
    }
  }

  function paint(now: number, settle: boolean): void {
    if (!lightCanvas || !lightCtx || !texCtx) return;
    const currentDpr = window.devicePixelRatio;
    if ((Number.isFinite(currentDpr) && currentDpr > 0 ? currentDpr : 1) !== dpr || !texImageData || !restImageData) {
      syncSize();
    }
    if (!texImageData || !restImageData) return;

    if (settle || reducedMotion) {
      snapToTarget();
    } else if (isTransitioning()) {
      advanceTweens(now);
    }

    lightCtx.setTransform(1, 0, 0, 1, 0, 0);
    lightCtx.globalCompositeOperation = 'source-over';
    lightCtx.globalAlpha = 1;
    lightCtx.clearRect(0, 0, pixelSize, pixelSize);

    if (lift <= 0 && spread <= 0) {
      if (!texHasRest) {
        texCtx.putImageData(restImageData, 0, 0);
        texHasRest = true;
      }
      lightCtx.setTransform(dpr, 0, 0, dpr, 0, 0);
      lightCtx.globalAlpha = 1;
      lightCtx.drawImage(
        texCanvas,
        0,
        0,
        ORB_BINS,
        texRows,
        ORB_CENTER_PX - REST_LINE_WIDTH_PX / 2,
        ORB_CENTER_PX - PROFILE_HALF_SPAN_PX,
        REST_LINE_WIDTH_PX,
        PROFILE_SPAN_PX
      );
    } else {
      lightBuffer.fill(0);
      if (reducedMotion) {
        const colorStr = readColor();
        if (colorStr !== cachedColorStr) {
          cachedColorStr = colorStr;
          pair(colorStr, cachedPair);
        }
        addHighlights(lightBuffer, ORB_BINS, STILL_PHASE, cachedPair, 'orb', 1);
      } else {
        if (spread < 1) {
          addRestArc(lightBuffer, ORB_BINS, 1 - spread);
        }
        if (spread > 0) {
          const colorStr = readColor();
          if (colorStr !== cachedColorStr) {
            cachedColorStr = colorStr;
            pair(colorStr, cachedPair);
          }
          const opposite = 0.5 * spread;
          if (curHalo > 0.001) {
            const cycleT = orbClock - cycleOrigin;
            evalCyclePhase(cycleT, phase);
            if (spread < 1) {
              gatherPhase(phase, cycleLaps(cycleT), cycleAnchor, spread, phase);
            }
            addHighlights(lightBuffer, ORB_BINS, phase, cachedPair, 'orb', curHalo * spread, opposite);
          }
          if (curRing > 0.001) {
            evalSpinPhase(orbClock, phase);
            if (spread < 1) {
              gatherPhase(phase, spinLaps(orbClock), spinAnchor, spread, phase);
            }
            addHighlights(lightBuffer, ORB_BINS, phase, cachedPair, 'orb', curRing * spread, opposite);
          }
        }
      }

      fillLightTexture(lightBuffer, profile, ORB_BINS, texRows, texImageData.data);
      texCtx.putImageData(texImageData, 0, 0);
      texHasRest = false;

      lightCtx.globalAlpha = 1;
      if (lift >= 1) {
        const cx = ORB_CENTER_PX * dpr;
        const cy = ORB_CENTER_PX * dpr;
        const sliceTop = -ORB_RADIUS_PX - PROFILE_HALF_SPAN_PX;
        for (let i = 0; i < ORB_BINS; i++) {
          const j = i * 3;
          if (lightBuffer[j] < 0.5 && lightBuffer[j + 1] < 0.5 && lightBuffer[j + 2] < 0.5) continue;
          const c = cosDpr[i];
          const s = sinDpr[i];
          lightCtx.setTransform(c, s, -s, c, cx, cy);
          lightCtx.drawImage(texCanvas, i, 0, 1, texRows, -ORB_SLICE_HALF_W, sliceTop, ORB_SLICE_W, PROFILE_SPAN_PX);
        }
      } else {
        for (let i = 0; i < ORB_BINS; i++) {
          const j = i * 3;
          if (lightBuffer[j] < 0.5 && lightBuffer[j + 1] < 0.5 && lightBuffer[j + 2] < 0.5) continue;
          const phi = ORB_BIN_PHI[i];
          const x0 = ORB_CENTER_PX + ORB_RADIUS_PX * phi;
          const y0 = ORB_CENTER_PX;
          const x1 = ORB_CENTER_PX + ORB_RADIUS_PX * ORB_BIN_SIN[i];
          const y1 = ORB_CENTER_PX - ORB_RADIUS_PX * ORB_BIN_COS[i];
          const px = x0 + (x1 - x0) * lift;
          const py = y0 + (y1 - y0) * lift;
          const rot = lift * phi;
          const c = dpr * Math.cos(rot);
          const s = dpr * Math.sin(rot);
          lightCtx.setTransform(c, s, -s, c, px * dpr, py * dpr);
          lightCtx.drawImage(
            texCanvas,
            i,
            0,
            1,
            texRows,
            -ORB_SLICE_HALF_W,
            -PROFILE_HALF_SPAN_PX,
            ORB_SLICE_W,
            PROFILE_SPAN_PX
          );
        }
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
      if (targetPose !== 'rest' || isTransitioning()) {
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
      lastTone = next.tone;
      snapToTarget();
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

    if (eligible && !reducedMotion && isTransitioning()) {
      advanceTweens(now);
    }
    const wasMoving = isTransitioning();

    if (next.tone !== lastTone) {
      // Mid split or gather the showing cycle keeps its place; a cycle that is not showing can restart unseen.
      if ((!(spread > 0 && spread < 1) || curHalo <= 0) && restartsOrbCycle(lastTone, next.tone)) {
        cycleOrigin = orbClock - CYCLE_ENTRY_S;
        cycleAnchor = Math.floor(cycleLaps(CYCLE_ENTRY_S));
      }
      lastTone = next.tone;
    }

    if (next.pose !== prevPose) {
      targetPose = next.pose;
      if (reducedMotion || !eligible || transitionMs <= 0) {
        snapToTarget();
      } else if (targetPose === 'rest') {
        if (stage === 'live') {
          captureAnchors('gather');
          stage = 'gather';
          stageFrom = 1;
          stageStart = now;
          stageDuration = ORB_GATHER_MS;
        } else if (stage === 'split') {
          stage = 'gather';
          stageFrom = spread;
          stageStart = now;
          stageDuration = ORB_GATHER_MS * spread;
        } else if (stage === 'rise') {
          stage = 'drop';
          stageFrom = lift;
          stageStart = now;
          stageDuration = ORB_RISE_MS * lift;
        }
      } else if (stage === 'idle') {
        snapPoseWeights(targetPose);
        stage = 'rise';
        stageFrom = 0;
        stageStart = now;
        stageDuration = ORB_RISE_MS;
      } else if (stage === 'drop') {
        snapPoseWeights(targetPose);
        stage = 'rise';
        stageFrom = lift;
        stageStart = now;
        stageDuration = ORB_RISE_MS * (1 - lift);
      } else if (stage === 'gather') {
        if ((targetPose === 'halo' && curHalo < 1) || (targetPose === 'ring' && curRing < 1)) {
          fromHalo = curHalo;
          fromRing = curRing;
          poseTweenStart = now;
          poseTweenDuration = transitionMs;
          poseTransitioning = true;
        }
        stage = 'split';
        stageFrom = spread;
        stageStart = now;
        stageDuration = ORB_SPLIT_MS * (1 - spread);
      } else if (spread <= 0) {
        snapPoseWeights(targetPose);
      } else {
        fromHalo = curHalo;
        fromRing = curRing;
        poseTweenStart = now;
        poseTweenDuration = transitionMs;
        poseTransitioning = true;
      }
    }

    if (reducedMotion) {
      stopLoop();
      snapToTarget();
      syncSize();
      paint(now, true);
      return;
    }

    if (!eligible) {
      stopLoop();
      snapToTarget();
      if (wasMoving) {
        syncSize();
        paint(now, true);
      }
      return;
    }

    if (targetPose === 'rest' && !isTransitioning()) {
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
    restImageData = null;
    texHasRest = false;
  }

  return { setLightCanvas, clearLightCanvas, setBaseCanvas, clearBaseCanvas, update, dispose };
}

export type PillPainterUpdate = {
  eligible: boolean;
  reducedMotion: boolean;
  warning: boolean;
};

export type PillLightPainter = {
  update(options: PillPainterUpdate): void;
  dispose(): void;
};

const NOOP_PILL_PAINTER: PillLightPainter = {
  update() {},
  dispose() {}
};

function rangeLit(light: Float32Array, start: number, count: number): boolean {
  const end = (start + count) * 3;
  for (let j = start * 3; j < end; j += 3) {
    if (light[j] >= 0.5 || light[j + 1] >= 0.5 || light[j + 2] >= 0.5) {
      return true;
    }
  }
  return false;
}

export function createPillLightPainter(canvas: HTMLCanvasElement): PillLightPainter {
  const ctx2d = canvas.getContext('2d');
  if (!ctx2d) return NOOP_PILL_PAINTER;
  const mainCtx: CanvasRenderingContext2D = ctx2d;

  const doc = canvas.ownerDocument;
  const texCanvas = doc.createElement('canvas');
  const tex2d = texCanvas.getContext('2d');
  if (!tex2d) return NOOP_PILL_PAINTER;
  const texCtx: CanvasRenderingContext2D = tex2d;

  const host = canvas.parentElement ?? canvas;
  const toneHost = canvas.closest('[data-tone]');

  const lightBuffer = new Float32Array(PILL_BINS * 3);
  const endA = new Float64Array(PILL_END_BINS);
  const endB = new Float64Array(PILL_END_BINS);
  const endC = new Float64Array(PILL_END_BINS);
  const endD = new Float64Array(PILL_END_BINS);
  const phase: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
  const probeRgb: Rgb = [0, 0, 0];

  let dpr = 0;
  let hostWidth = 0;
  let hostHeight = 0;
  let pixelWidth = 0;
  let pixelHeight = 0;
  let texRows = 0;
  let profile: Float32Array = new Float32Array(0);
  let texImageData: ImageData | null = null;
  let sx = 1;
  let sy = 1;
  let offsetX = PILL_BLEED_PX;
  let offsetY = PILL_BLEED_PX;

  let toneColor = PILL_DEFAULT_COLOR;
  let lastTone = toneHost?.getAttribute('data-tone') ?? null;
  const cachedPair: TonePair = pair(toneColor, [
    [0, 0, 0],
    [0, 0, 0]
  ]);

  let eligible = false;
  let reducedMotion = false;
  let initialized = false;
  let disposed = false;
  let frame: number | undefined;
  let loopGeneration = 0;

  function readToneColor(): void {
    lastTone = toneHost?.getAttribute('data-tone') ?? null;
    const raw = getComputedStyle(canvas).stroke.trim();
    if (!raw) return;
    mainCtx.fillStyle = toneColor;
    mainCtx.fillStyle = raw;
    const normalized = typeof mainCtx.fillStyle === 'string' ? mainCtx.fillStyle : '';
    if (!normalized || !parseRgb(normalized, probeRgb)) return;
    toneColor = normalized;
    pair(toneColor, cachedPair);
  }

  function syncSize(): boolean {
    const rawDpr = window.devicePixelRatio;
    const nextDpr = Number.isFinite(rawDpr) && rawDpr > 0 ? rawDpr : 1;
    const nextHostWidth = host.clientWidth || PILL_VIEW_WIDTH_PX;
    const nextHostHeight = host.clientHeight || PILL_VIEW_HEIGHT_PX;
    if (nextDpr === dpr && nextHostWidth === hostWidth && nextHostHeight === hostHeight) {
      return false;
    }

    const dprChanged = nextDpr !== dpr;
    dpr = nextDpr;
    hostWidth = nextHostWidth;
    hostHeight = nextHostHeight;

    const nextPixelWidth = Math.round((nextHostWidth + PILL_BLEED_PX * 2) * nextDpr);
    const nextPixelHeight = Math.round((nextHostHeight + PILL_BLEED_PX * 2) * nextDpr);
    if (nextPixelWidth !== pixelWidth || nextPixelHeight !== pixelHeight) {
      pixelWidth = nextPixelWidth;
      pixelHeight = nextPixelHeight;
      canvas.width = pixelWidth;
      canvas.height = pixelHeight;
    }

    const nextRows = profileRows(nextDpr);
    if (dprChanged || nextRows !== texRows || !texImageData) {
      texRows = nextRows;
      profile = buildProfile(nextDpr);
      texCanvas.width = PILL_BINS;
      texCanvas.height = texRows;
      texImageData = texCtx.createImageData(PILL_BINS, texRows);
    }

    sx = dpr * (hostWidth / PILL_VIEW_WIDTH_PX);
    sy = dpr * (hostHeight / PILL_VIEW_HEIGHT_PX);
    offsetX = dpr * PILL_BLEED_PX;
    offsetY = dpr * PILL_BLEED_PX;
    for (let k = 0; k < PILL_END_BINS; k++) {
      const cos = PILL_END_COS[k];
      const sin = PILL_END_SIN[k];
      endA[k] = sx * cos;
      endB[k] = sy * sin;
      endC[k] = -sx * sin;
      endD[k] = sy * cos;
    }
    return true;
  }

  function paint(now: number): void {
    if (disposed) return;
    const rawDpr = window.devicePixelRatio;
    const currentDpr = Number.isFinite(rawDpr) && rawDpr > 0 ? rawDpr : 1;
    if (currentDpr !== dpr || !texImageData) {
      syncSize();
    }
    if (!texImageData) return;

    lightBuffer.fill(0);
    if (reducedMotion) {
      addHighlights(lightBuffer, PILL_BINS, STILL_PHASE, cachedPair, 'pill', 1);
    } else {
      evalCyclePhase(now / 1000, phase);
      addHighlights(lightBuffer, PILL_BINS, phase, cachedPair, 'pill', 1);
    }

    fillLightTexture(lightBuffer, profile, PILL_BINS, texRows, texImageData.data);
    texCtx.putImageData(texImageData, 0, 0);

    mainCtx.setTransform(1, 0, 0, 1, 0, 0);
    mainCtx.globalCompositeOperation = 'source-over';
    mainCtx.globalAlpha = 1;
    mainCtx.clearRect(0, 0, pixelWidth, pixelHeight);

    const topLeftLit = rangeLit(lightBuffer, PILL_TOP_LEFT_START, PILL_HALF_STRAIGHT_BINS);
    const topRightLit = rangeLit(lightBuffer, 0, PILL_HALF_STRAIGHT_BINS);
    if (topLeftLit || topRightLit) {
      mainCtx.setTransform(sx, 0, 0, sy, offsetX, offsetY);
      if (topLeftLit) {
        mainCtx.drawImage(
          texCanvas,
          PILL_TOP_LEFT_START,
          0,
          PILL_HALF_STRAIGHT_BINS,
          texRows,
          PILL_LEFT_CENTER_X,
          PILL_TOP_Y - PROFILE_HALF_SPAN_PX,
          PILL_HALF_STRAIGHT_PX,
          PROFILE_SPAN_PX
        );
      }
      if (topRightLit) {
        mainCtx.drawImage(
          texCanvas,
          0,
          0,
          PILL_HALF_STRAIGHT_BINS,
          texRows,
          PILL_MID_X,
          PILL_TOP_Y - PROFILE_HALF_SPAN_PX,
          PILL_HALF_STRAIGHT_PX,
          PROFILE_SPAN_PX
        );
      }
    }

    if (rangeLit(lightBuffer, PILL_BOTTOM_START, PILL_BOTTOM_STRAIGHT_BINS)) {
      mainCtx.setTransform(
        -sx,
        0,
        0,
        -sy,
        offsetX + PILL_RIGHT_CENTER_X * sx,
        offsetY + PILL_BOTTOM_Y * sy
      );
      mainCtx.drawImage(
        texCanvas,
        PILL_BOTTOM_START,
        0,
        PILL_BOTTOM_STRAIGHT_BINS,
        texRows,
        0,
        -PROFILE_HALF_SPAN_PX,
        PILL_STRAIGHT_PX,
        PROFILE_SPAN_PX
      );
    }

    const sliceTop = -PILL_RADIUS_PX - PROFILE_HALF_SPAN_PX;
    const rightCx = offsetX + PILL_RIGHT_CENTER_X * sx;
    const rightCy = offsetY + PILL_MID_Y * sy;
    for (let k = 0; k < PILL_END_BINS; k++) {
      const bin = PILL_RIGHT_END_START + k;
      const j = bin * 3;
      if (lightBuffer[j] < 0.5 && lightBuffer[j + 1] < 0.5 && lightBuffer[j + 2] < 0.5) continue;
      mainCtx.setTransform(endA[k], endB[k], endC[k], endD[k], rightCx, rightCy);
      mainCtx.drawImage(
        texCanvas,
        bin,
        0,
        1,
        texRows,
        -PILL_SLICE_HALF_W,
        sliceTop,
        PILL_SLICE_W,
        PROFILE_SPAN_PX
      );
    }

    const leftCx = offsetX + PILL_LEFT_CENTER_X * sx;
    const leftCy = offsetY + PILL_MID_Y * sy;
    for (let k = 0; k < PILL_END_BINS; k++) {
      const bin = PILL_LEFT_END_START + k;
      const j = bin * 3;
      if (lightBuffer[j] < 0.5 && lightBuffer[j + 1] < 0.5 && lightBuffer[j + 2] < 0.5) continue;
      mainCtx.setTransform(-endA[k], -endB[k], -endC[k], -endD[k], leftCx, leftCy);
      mainCtx.drawImage(
        texCanvas,
        bin,
        0,
        1,
        texRows,
        -PILL_SLICE_HALF_W,
        sliceTop,
        PILL_SLICE_W,
        PROFILE_SPAN_PX
      );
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
      if (disposed || generation !== loopGeneration) return;
      frame = undefined;
      if (!eligible || reducedMotion) return;
      paint(now);
      frame = requestAnimationFrame(tick);
    };
    frame = requestAnimationFrame(tick);
  }

  function update(next: PillPainterUpdate): void {
    if (disposed) return;
    const prevCanAnimate = initialized && eligible && !reducedMotion;
    const prevReduced = reducedMotion;
    eligible = next.eligible;
    reducedMotion = next.reducedMotion;
    const canAnimate = eligible && !reducedMotion;
    const now = performance.now();

    const toneChanged = (toneHost?.getAttribute('data-tone') ?? null) !== lastTone;
    if (!initialized || toneChanged) {
      readToneColor();
    }

    if (!canAnimate) {
      stopLoop();
      if (reducedMotion && (!initialized || !prevReduced || toneChanged)) {
        syncSize();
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
    if (disposed) return;
    if ((eligible || reducedMotion) && syncSize()) {
      paint(performance.now());
    }
  });
  resizeObserver.observe(host);

  let toneObserver: MutationObserver | undefined;
  if (toneHost) {
    toneObserver = new MutationObserver(() => {
      if (disposed || toneHost.getAttribute('data-tone') === lastTone) return;
      readToneColor();
      if (reducedMotion) {
        syncSize();
        paint(performance.now());
      }
    });
    toneObserver.observe(toneHost, { attributes: true, attributeFilter: ['data-tone'] });
  }

  function dispose(): void {
    if (disposed) return;
    disposed = true;
    stopLoop();
    resizeObserver.disconnect();
    toneObserver?.disconnect();
    canvas.width = 0;
    canvas.height = 0;
    texCanvas.width = 0;
    texCanvas.height = 0;
    texImageData = null;
  }

  return { update, dispose };
}
