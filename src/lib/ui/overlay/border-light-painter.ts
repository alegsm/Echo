import { untrack } from 'svelte';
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
  PILL_END_BINS,
  PILL_HALF_STRAIGHT_BINS,
  PILL_STRAIGHT_PX,
  PILL_VIEW_HEIGHT_PX,
  PILL_VIEW_WIDTH_PX,
  PROFILE_HALF_SPAN_PX,
  PROFILE_SPAN_PX,
  REST_LINE_COLOR,
  REST_LINE_WIDTH_PX,
  SHELL_CENTER_X_PX,
  SHELL_CENTER_Y_PX,
  SHELL_HEIGHT_PX,
  SHELL_WIDTH_PX,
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
  profileRows,
  spinLaps,
  type LightPhase,
  type LightShape,
  type TonePair
} from './border-light';
import { createVoiceGlow, VOICE_BRIGHTNESS } from './voice-glow';
import type { ShellPhase } from './overlay-shell-phase';
import { IDLE_ORB_DIAMETER_PX, createShellSizeModel, ease, type ShellSize } from './shell-motion';
import { restartsOrbCycle, type StatusTone, type TonePose } from './state-tone';

const TAU = Math.PI * 2;
/** The pill's light keeps one tempo in every tone, idle included, as it did on its own page clock. */
const PILL_TONE_SPEED = 3;
/** Frame smoothing between native level updates: quick rise, softer return to the unboosted light. */
const VOICE_ATTACK_MS = 20;
const VOICE_RELEASE_MS = 30;

function smooth(current: number, target: number, dt: number): number {
  const tau = target > current ? VOICE_ATTACK_MS : VOICE_RELEASE_MS;
  const next = current + (target - current) * (1 - Math.exp(-dt / tau));
  return next < 0.001 ? 0 : next;
}

const BIN_ANGLE_STEP = TAU / ORB_BINS;
const ORB_HALF_TAN = Math.tan(BIN_ANGLE_STEP / 2);
// Tangent chord at radius + 1 px (0.1 px wider than at r = 21) closes rotated slice joins without double-brightening glow.
const ORB_SLICE_W = 2 * (ORB_RADIUS_PX + 1) * ORB_HALF_TAN;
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

const PILL_END_ANGLE_STEP = Math.PI / PILL_END_BINS;
// Match the orb's tangent chord at radius + 1 px to close rotated slice joins on the semicircular ends.
const PILL_END_HALF_TAN = Math.tan(PILL_END_ANGLE_STEP / 2);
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
  shell?: ShellPhase;
  eligible: boolean;
  reducedMotion: boolean;
  warning: boolean;
  transitionMs: number;
  readColor: () => string;
  readSpeed: () => number;
  /** Stable across samples and live shape changes, replaced when the controller clears the level. */
  capture?: object;
  /** The current recording level, or null when no voice may show. */
  readLevel: () => number | null;
};

export type OrbLightPainter = {
  setLightCanvas(canvas: HTMLCanvasElement): void;
  clearLightCanvas(canvas: HTMLCanvasElement): void;
  setShellCanvas(canvas: HTMLCanvasElement): void;
  clearShellCanvas(canvas: HTMLCanvasElement): void;
  setGlowCanvas(canvas: HTMLCanvasElement): void;
  clearGlowCanvas(canvas: HTMLCanvasElement): void;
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

function timelineNow(doc: Document): number {
  const currentTime = doc.timeline?.currentTime;
  return typeof currentTime === 'number' && Number.isFinite(currentTime) ? currentTime : performance.now();
}

function rangeLit(light: Float32Array, start: number, count: number): boolean {
  if (count <= 0) return false;
  const first = Math.max(0, Math.floor(start));
  const last = Math.min(PILL_BINS, Math.ceil(start + count));
  for (let i = first; i < last; i++) {
    const j = i * 3;
    if (light[j] >= 0.5 || light[j + 1] >= 0.5 || light[j + 2] >= 0.5) {
      return true;
    }
  }
  return false;
}

export function createOrbLightPainter(doc: Document): OrbLightPainter {
  const texCanvas = doc.createElement('canvas');
  const texCtx = texCanvas.getContext('2d');
  const shellTexCanvas = doc.createElement('canvas');
  const shellTexCtx = shellTexCanvas.getContext('2d');

  const lightBuffer = new Float32Array(ORB_BINS * 3);
  const restLightBuffer = new Float32Array(ORB_BINS * 3);
  fillRestLight(restLightBuffer, ORB_BINS);
  const shellLightBuffer = new Float32Array(PILL_BINS * 3);
  const cosDpr = new Float64Array(ORB_BINS);
  const sinDpr = new Float64Array(ORB_BINS);
  const endCosDpr = new Float64Array(PILL_END_BINS);
  const endSinDpr = new Float64Array(PILL_END_BINS);
  const phase: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
  const glassSize: ShellSize = { width: IDLE_ORB_DIAMETER_PX, height: IDLE_ORB_DIAMETER_PX };
  const sizeModel = createShellSizeModel('resting', 'idle');

  let lightCanvas: HTMLCanvasElement | undefined;
  let lightCtx: CanvasRenderingContext2D | null = null;
  let shellCanvas: HTMLCanvasElement | undefined;
  let shellCtx: CanvasRenderingContext2D | null = null;
  let baseCanvas: HTMLCanvasElement | undefined;
  let baseCtx: CanvasRenderingContext2D | null = null;
  let baseColor = WARNING_BASE_COLOR;

  let dpr = 0;
  let pixelSize = 0;
  let shellPixelWidth = 0;
  let shellPixelHeight = 0;
  let texRows = 0;
  let profile: Float32Array = new Float32Array(0);
  let texImageData: ImageData | null = null;
  let restImageData: ImageData | null = null;
  let shellTexImageData: ImageData | null = null;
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
  let shellPhase: ShellPhase['phase'] = 'resting';
  let targetPose: TonePose = 'rest';
  let transitionMs = 300;
  let readColor: () => string = () => REST_LINE_COLOR;
  let readSpeed: () => number = () => 1;
  let readLevel: () => number | null = () => null;
  let capture: object | undefined;
  let core = 0;
  let envelope = 0;
  let glow: ReturnType<typeof createVoiceGlow>;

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
      followVoice(0);
      const now = performance.now();
      paint(now, !eligible || reducedMotion, timelineNow(doc));
    }
  });

  function clearOrbCanvases(): void {
    if (lightCtx && lightCanvas && lightCanvas.width > 0 && lightCanvas.height > 0) {
      lightCtx.setTransform(1, 0, 0, 1, 0, 0);
      lightCtx.globalCompositeOperation = 'source-over';
      lightCtx.globalAlpha = 1;
      lightCtx.clearRect(0, 0, lightCanvas.width, lightCanvas.height);
    }
    if (baseCtx && baseCanvas && baseCanvas.width > 0 && baseCanvas.height > 0) {
      baseCtx.setTransform(1, 0, 0, 1, 0, 0);
      baseCtx.globalCompositeOperation = 'source-over';
      baseCtx.globalAlpha = 1;
      baseCtx.clearRect(0, 0, baseCanvas.width, baseCanvas.height);
    }
  }

  function releaseShellBackingStores(): void {
    if (shellCanvas && (shellCanvas.width !== 0 || shellCanvas.height !== 0)) {
      shellCanvas.width = 0;
      shellCanvas.height = 0;
    }
    if (shellTexCanvas.width !== 0 || shellTexCanvas.height !== 0) {
      shellTexCanvas.width = 0;
      shellTexCanvas.height = 0;
    }
    shellTexImageData = null;
  }

  function clearAndReleaseShell(): void {
    if (shellCtx && shellCanvas && shellCanvas.width > 0 && shellCanvas.height > 0) {
      shellCtx.setTransform(1, 0, 0, 1, 0, 0);
      shellCtx.globalCompositeOperation = 'source-over';
      shellCtx.globalAlpha = 1;
      shellCtx.clearRect(0, 0, shellCanvas.width, shellCanvas.height);
    }
    releaseShellBackingStores();
  }

  function syncBackingStores(): void {
    if (lightCanvas && (lightCanvas.width !== pixelSize || lightCanvas.height !== pixelSize)) {
      lightCanvas.width = pixelSize;
      lightCanvas.height = pixelSize;
    }
    if (baseCanvas && (baseCanvas.width !== pixelSize || baseCanvas.height !== pixelSize)) {
      baseCanvas.width = pixelSize;
      baseCanvas.height = pixelSize;
    }
    if (shellPhase === 'resting') {
      releaseShellBackingStores();
    } else {
      if (shellCanvas && (shellCanvas.width !== shellPixelWidth || shellCanvas.height !== shellPixelHeight)) {
        shellCanvas.width = shellPixelWidth;
        shellCanvas.height = shellPixelHeight;
      }
      if (shellTexCtx && texRows > 0) {
        if (shellTexCanvas.width !== PILL_BINS || shellTexCanvas.height !== texRows || !shellTexImageData) {
          shellTexCanvas.width = PILL_BINS;
          shellTexCanvas.height = texRows;
          shellTexImageData = shellTexCtx.createImageData(PILL_BINS, texRows);
        }
      }
    }
  }

  function syncSize(): boolean {
    const rawDpr = window.devicePixelRatio;
    const nextDpr = Number.isFinite(rawDpr) && rawDpr > 0 ? rawDpr : 1;
    const nextPixelSize = Math.round(ORB_BOX_PX * nextDpr);
    const nextShellWidth = Math.round(SHELL_WIDTH_PX * nextDpr);
    const nextShellHeight = Math.round(SHELL_HEIGHT_PX * nextDpr);
    const nextRows = profileRows(nextDpr);
    const changed =
      nextDpr !== dpr ||
      nextPixelSize !== pixelSize ||
      nextShellWidth !== shellPixelWidth ||
      nextShellHeight !== shellPixelHeight ||
      nextRows !== texRows;

    if (changed) {
      dpr = nextDpr;
      pixelSize = nextPixelSize;
      shellPixelWidth = nextShellWidth;
      shellPixelHeight = nextShellHeight;
      texRows = nextRows;
      profile = buildProfile(dpr);
      for (let i = 0; i < ORB_BINS; i++) {
        cosDpr[i] = dpr * ORB_BIN_COS[i];
        sinDpr[i] = dpr * ORB_BIN_SIN[i];
      }
      for (let k = 0; k < PILL_END_BINS; k++) {
        endCosDpr[k] = dpr * PILL_END_COS[k];
        endSinDpr[k] = dpr * PILL_END_SIN[k];
      }
      if (texCtx) {
        texCanvas.width = ORB_BINS;
        texCanvas.height = texRows;
        texImageData = texCtx.createImageData(ORB_BINS, texRows);
        restImageData = texCtx.createImageData(ORB_BINS, texRows);
        fillLightTexture(restLightBuffer, profile, ORB_BINS, texRows, restImageData.data);
        texHasRest = false;
      }
      shellTexImageData = null;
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

  function resetVoice(): void {
    core = envelope = 0;
    glow?.clear();
  }

  // Between ticks, only discard a pulse. Motion and shape changes keep both envelopes.
  function followVoice(dt: number): void {
    const level = untrack(readLevel);
    if (!level && !core && !envelope) return;
    if (!eligible || reducedMotion || warning || level === null || !Number.isFinite(level)) {
      resetVoice();
    } else if (dt > 0) {
      const x = Math.min(1, Math.max(0, level));
      core = smooth(core, VOICE_BRIGHTNESS * Math.sqrt(x), dt);
      envelope = smooth(envelope, x, dt);
      if (!envelope) glow?.clear();
    }
  }

  function fillBuffer(buf: Float32Array, bins: number, shape: LightShape, perimeter?: number): void {
    buf.fill(0);
    if (reducedMotion) {
      const colorStr = readColor();
      if (colorStr !== cachedColorStr) {
        cachedColorStr = colorStr;
        pair(colorStr, cachedPair);
      }
      addHighlights(buf, bins, STILL_PHASE, cachedPair, shape, 1);
      return;
    }
    if (spread < 1) {
      addRestArc(buf, bins, 1 - spread, perimeter);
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
        addHighlights(buf, bins, phase, cachedPair, shape, curHalo * spread, opposite);
      }
      if (curRing > 0.001) {
        evalSpinPhase(orbClock, phase);
        if (spread < 1) {
          gatherPhase(phase, spinLaps(orbClock), spinAnchor, spread, phase);
        }
        addHighlights(buf, bins, phase, cachedPair, shape, curRing * spread, opposite);
      }
    }
  }

  function paintOrb(): void {
    if (!lightCanvas || !lightCtx || !texCtx || !texImageData || !restImageData) return;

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
      fillBuffer(lightBuffer, ORB_BINS, 'orb');
      const r = lift < 1 ? ORB_RADIUS_PX : glassSize.height / 2 - 1;
      if (envelope) glow?.paint(lightBuffer, envelope, lastTone === 'handsFree', lift, r, 0, 0);
      fillLightTexture(lightBuffer, profile, ORB_BINS, texRows, texImageData.data, 1 + core);
      texCtx.putImageData(texImageData, 0, 0);
      texHasRest = false;

      lightCtx.globalAlpha = 1;
      if (lift >= 1) {
        const sliceW = 2 * (r + 1) * ORB_HALF_TAN;
        const sliceHalfW = sliceW / 2;
        const cx = ORB_CENTER_PX * dpr;
        const cy = ORB_CENTER_PX * dpr;
        const sliceTop = -r - PROFILE_HALF_SPAN_PX;
        for (let i = 0; i < ORB_BINS; i++) {
          const j = i * 3;
          if (lightBuffer[j] < 0.5 && lightBuffer[j + 1] < 0.5 && lightBuffer[j + 2] < 0.5) continue;
          const c = cosDpr[i];
          const s = sinDpr[i];
          lightCtx.setTransform(c, s, -s, c, cx, cy);
          lightCtx.drawImage(texCanvas, i, 0, 1, texRows, -sliceHalfW, sliceTop, sliceW, PROFILE_SPAN_PX);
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

  function paintShell(): void {
    if (!shellCanvas || !shellCtx || !shellTexCtx || !shellTexImageData) return;

    shellCtx.setTransform(1, 0, 0, 1, 0, 0);
    shellCtx.globalCompositeOperation = 'source-over';
    shellCtx.globalAlpha = 1;
    shellCtx.clearRect(0, 0, shellPixelWidth, shellPixelHeight);

    if (lift <= 0 && spread <= 0) {
      if (texCtx && restImageData) {
        if (!texHasRest) {
          texCtx.putImageData(restImageData, 0, 0);
          texHasRest = true;
        }
        shellCtx.setTransform(dpr, 0, 0, dpr, 0, 0);
        shellCtx.drawImage(
          texCanvas,
          0,
          0,
          ORB_BINS,
          texRows,
          SHELL_CENTER_X_PX - REST_LINE_WIDTH_PX / 2,
          SHELL_CENTER_Y_PX - PROFILE_HALF_SPAN_PX,
          REST_LINE_WIDTH_PX,
          PROFILE_SPAN_PX
        );
      }
      return;
    }

    const w = glassSize.width;
    const h = glassSize.height;
    const r = h / 2 - 1;
    const straight = w > h ? w - h : 0;
    const halfStraight = straight / 2;
    const endArc = Math.PI * r;
    const perimeter = 2 * (straight + endArc);
    const sigma = straight >= PILL_STRAIGHT_PX ? 1 : straight / PILL_STRAIGHT_PX;

    const isLanded = Math.abs(w - PILL_VIEW_WIDTH_PX) < 1e-6 && Math.abs(h - PILL_VIEW_HEIGHT_PX) < 1e-6;
    const halfBins = isLanded ? PILL_HALF_STRAIGHT_BINS : PILL_BINS * halfStraight / perimeter;

    fillBuffer(shellLightBuffer, PILL_BINS, sigma, perimeter);
    if (envelope) glow?.paint(shellLightBuffer, envelope, lastTone === 'handsFree', lift, r, halfStraight, halfBins);
    fillLightTexture(shellLightBuffer, profile, PILL_BINS, texRows, shellTexImageData.data, 1 + core);
    shellTexCtx.putImageData(shellTexImageData, 0, 0);

    if (lift < 1) {
      const binW = (perimeter / PILL_BINS) * ((r + 1) / r);
      const halfBinW = binW / 2;
      for (let i = 0; i < PILL_BINS; i++) {
        const j = i * 3;
        if (shellLightBuffer[j] < 0.5 && shellLightBuffer[j + 1] < 0.5 && shellLightBuffer[j + 2] < 0.5) continue;
        const u = (i + 0.5) / PILL_BINS;
        const d = (u > 0.5 ? u - 1 : u) * perimeter;
        const absD = d < 0 ? -d : d;
        const sign = d < 0 ? -1 : 1;
        const x0 = SHELL_CENTER_X_PX + d;
        const y0 = SHELL_CENTER_Y_PX;
        let x1: number;
        let y1: number;
        let phi: number;
        if (absD <= halfStraight) {
          x1 = SHELL_CENTER_X_PX + d;
          y1 = SHELL_CENTER_Y_PX - r;
          phi = 0;
        } else if (absD <= halfStraight + endArc) {
          const alpha = (absD - halfStraight) / r;
          x1 = SHELL_CENTER_X_PX + sign * (halfStraight + r * Math.sin(alpha));
          y1 = SHELL_CENTER_Y_PX - r * Math.cos(alpha);
          phi = sign * alpha;
        } else {
          const rem = absD - halfStraight - endArc;
          x1 = SHELL_CENTER_X_PX + sign * (halfStraight - rem);
          y1 = SHELL_CENTER_Y_PX + r;
          phi = sign * Math.PI;
        }
        const px = x0 + (x1 - x0) * lift;
        const py = y0 + (y1 - y0) * lift;
        const rot = lift * phi;
        const c = dpr * Math.cos(rot);
        const s = dpr * Math.sin(rot);
        shellCtx.setTransform(c, s, -s, c, px * dpr, py * dpr);
        shellCtx.drawImage(
          shellTexCanvas,
          i,
          0,
          1,
          texRows,
          -halfBinW,
          -PROFILE_HALF_SPAN_PX,
          binW,
          PROFILE_SPAN_PX
        );
      }
      return;
    }

    const endBins = PILL_BINS / 2 - 2 * halfBins;
    const bottomBins = 2 * halfBins;
    const rightEndStart = halfBins;
    const bottomStart = halfBins + endBins;
    const leftEndStart = bottomStart + bottomBins;
    const topLeftStart = leftEndStart + endBins;

    if (halfStraight > 0 && halfBins > 0) {
      const topLeftW = topLeftStart + halfBins > PILL_BINS ? PILL_BINS - topLeftStart : halfBins;
      const topLeftLit = rangeLit(shellLightBuffer, topLeftStart, topLeftW);
      const topRightLit = rangeLit(shellLightBuffer, 0, halfBins);
      if (topLeftLit || topRightLit) {
        shellCtx.setTransform(dpr, 0, 0, dpr, 0, 0);
        const topDy = SHELL_CENTER_Y_PX - r - PROFILE_HALF_SPAN_PX;
        if (topLeftLit) {
          shellCtx.drawImage(
            shellTexCanvas,
            topLeftStart,
            0,
            topLeftW,
            texRows,
            SHELL_CENTER_X_PX - halfStraight,
            topDy,
            halfStraight,
            PROFILE_SPAN_PX
          );
        }
        if (topRightLit) {
          shellCtx.drawImage(
            shellTexCanvas,
            0,
            0,
            halfBins,
            texRows,
            SHELL_CENTER_X_PX,
            topDy,
            halfStraight,
            PROFILE_SPAN_PX
          );
        }
      }
      if (rangeLit(shellLightBuffer, bottomStart, bottomBins)) {
        shellCtx.setTransform(
          -dpr,
          0,
          0,
          -dpr,
          (SHELL_CENTER_X_PX + halfStraight) * dpr,
          (SHELL_CENTER_Y_PX + r) * dpr
        );
        shellCtx.drawImage(
          shellTexCanvas,
          bottomStart,
          0,
          bottomBins,
          texRows,
          0,
          -PROFILE_HALF_SPAN_PX,
          straight,
          PROFILE_SPAN_PX
        );
      }
    }

    const endStep = endBins / PILL_END_BINS;
    const sliceW = 2 * (r + 1) * PILL_END_HALF_TAN;
    const sliceHalfW = sliceW / 2;
    const sliceTop = -r - PROFILE_HALF_SPAN_PX;
    const rightCx = (SHELL_CENTER_X_PX + halfStraight) * dpr;
    const leftCx = (SHELL_CENTER_X_PX - halfStraight) * dpr;
    const endCy = SHELL_CENTER_Y_PX * dpr;

    for (let k = 0; k < PILL_END_BINS; k++) {
      const srcX = rightEndStart + k * endStep;
      const srcW = srcX + endStep > PILL_BINS ? PILL_BINS - srcX : endStep;
      if (!rangeLit(shellLightBuffer, srcX, srcW)) continue;
      const c = endCosDpr[k];
      const s = endSinDpr[k];
      shellCtx.setTransform(c, s, -s, c, rightCx, endCy);
      shellCtx.drawImage(
        shellTexCanvas,
        srcX,
        0,
        srcW,
        texRows,
        -sliceHalfW,
        sliceTop,
        sliceW,
        PROFILE_SPAN_PX
      );
    }

    for (let k = 0; k < PILL_END_BINS; k++) {
      const srcX = leftEndStart + k * endStep;
      const srcW = srcX + endStep > PILL_BINS ? PILL_BINS - srcX : endStep;
      if (!rangeLit(shellLightBuffer, srcX, srcW)) continue;
      const c = endCosDpr[k];
      const s = endSinDpr[k];
      shellCtx.setTransform(-c, -s, s, -c, leftCx, endCy);
      shellCtx.drawImage(
        shellTexCanvas,
        srcX,
        0,
        srcW,
        texRows,
        -sliceHalfW,
        sliceTop,
        sliceW,
        PROFILE_SPAN_PX
      );
    }
  }

  function paint(now: number, settle: boolean, sizeNow = now): void {
    const currentDpr = window.devicePixelRatio;
    if (
      (Number.isFinite(currentDpr) && currentDpr > 0 ? currentDpr : 1) !== dpr ||
      !texImageData ||
      !restImageData ||
      (shellPhase !== 'resting' && !shellTexImageData)
    ) {
      syncSize();
    }

    if (settle || reducedMotion) {
      snapToTarget();
    } else if (isTransitioning()) {
      advanceTweens(now);
    }

    sizeModel.sample(sizeNow, glassSize);

    if (shellPhase === 'resting') {
      paintOrb();
    } else {
      paintShell();
    }
  }

  function stopLoop(): void {
    loopGeneration++;
    if (frame !== undefined) {
      cancelAnimationFrame(frame);
      frame = undefined;
    }
    lastFrameTime = undefined;
    resetVoice();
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
      const dt = lastFrameTime !== undefined && now > lastFrameTime ? now - lastFrameTime : 0;
      orbClock += (dt / 1000) * ((shellPhase === 'resting' ? readSpeed() : PILL_TONE_SPEED) / 3);
      followVoice(dt);
      lastFrameTime = now;
      paint(now, false, now);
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

  function setShellCanvas(canvas: HTMLCanvasElement): void {
    if (disposed) return;
    shellCanvas = canvas;
    shellCtx = canvas.getContext('2d');
    syncBackingStores();
  }

  function clearShellCanvas(canvas: HTMLCanvasElement): void {
    canvas.width = 0;
    canvas.height = 0;
    if (shellCanvas === canvas) {
      shellCanvas = undefined;
      shellCtx = null;
    }
  }

  function setGlowCanvas(canvas: HTMLCanvasElement): void {
    if (disposed) return;
    glow?.dispose();
    glow = createVoiceGlow(canvas);
  }

  function clearGlowCanvas(canvas: HTMLCanvasElement): void {
    if (glow?.canvas !== canvas) return;
    glow.dispose();
    glow = undefined;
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
    const sizeNow = timelineNow(doc);
    const prevWarning = warning;
    const prevPose = targetPose;
    const nextShellPhase: ShellPhase['phase'] = next.shell?.phase ?? 'resting';
    const wasResting = shellPhase === 'resting';
    const isResting = nextShellPhase === 'resting';
    // Shells keep the loading spin so release shows motion at once; other poses travel the halo cycle.
    const effectivePose: TonePose = isResting || next.pose === 'ring' ? next.pose : 'halo';

    eligible = next.eligible;
    reducedMotion = next.reducedMotion;
    warning = next.warning;
    transitionMs = next.transitionMs;
    readColor = next.readColor;
    readSpeed = next.readSpeed;
    readLevel = next.readLevel;
    shellPhase = nextShellPhase;
    const hadVoice = core > 0 || envelope > 0;
    if (capture !== next.capture) resetVoice();
    capture = next.capture;
    followVoice(0);
    const retired = hadVoice && !core && !envelope;

    if (!initialized) {
      targetPose = effectivePose;
      lastTone = next.tone;
      sizeModel.update(shellPhase, next.tone, sizeNow, true);
      snapToTarget();
      syncSize();
      if (!isResting) {
        clearOrbCanvases();
      }
      if (!eligible || reducedMotion || targetPose === 'rest') {
        stopLoop();
        paint(now, true, sizeNow);
      } else {
        paint(now, false, sizeNow);
        startLoop();
      }
      initialized = true;
      return;
    }

    if (eligible && !reducedMotion && isTransitioning()) {
      advanceTweens(now);
    }
    const wasMoving = isTransitioning();

    sizeModel.update(shellPhase, next.tone, sizeNow, reducedMotion || !eligible);

    if (wasResting !== isResting) {
      if (wasResting) {
        clearOrbCanvases();
      } else {
        clearAndReleaseShell();
      }
    }

    if (next.tone !== lastTone) {
      // Mid split or gather the showing cycle keeps its place; a cycle that is not showing can restart unseen.
      if ((!(spread > 0 && spread < 1) || curHalo <= 0) && restartsOrbCycle(lastTone, next.tone)) {
        cycleOrigin = orbClock - CYCLE_ENTRY_S;
        cycleAnchor = Math.floor(cycleLaps(CYCLE_ENTRY_S));
      }
      lastTone = next.tone;
    }

    if (effectivePose !== prevPose) {
      targetPose = effectivePose;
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

    if (reducedMotion || (eligible && targetPose === 'rest' && !isTransitioning())) {
      stopLoop();
      syncSize();
      paint(now, true, sizeNow);
      return;
    }

    if (!eligible) {
      stopLoop();
      snapToTarget();
      if (retired || wasMoving || wasResting !== isResting) {
        syncSize();
        paint(now, true, sizeNow);
      }
      return;
    }

    if (frame === undefined) {
      syncSize();
      paint(now, false, sizeNow);
      startLoop();
    } else if (retired || prevWarning !== warning || wasResting !== isResting) {
      syncSize();
      paint(now, false, sizeNow);
    }
  }

  function dispose(): void {
    if (disposed) return;
    disposed = true;
    stopLoop();
    if (glow) clearGlowCanvas(glow.canvas);
    resizeObserver.disconnect();
    if (lightCanvas) {
      lightCanvas.width = 0;
      lightCanvas.height = 0;
      lightCanvas = undefined;
      lightCtx = null;
    }
    if (shellCanvas) {
      shellCanvas.width = 0;
      shellCanvas.height = 0;
      shellCanvas = undefined;
      shellCtx = null;
    }
    if (baseCanvas) {
      baseCanvas.width = 0;
      baseCanvas.height = 0;
      baseCanvas = undefined;
      baseCtx = null;
    }
    texCanvas.width = 0;
    texCanvas.height = 0;
    shellTexCanvas.width = 0;
    shellTexCanvas.height = 0;
    texImageData = null;
    restImageData = null;
    shellTexImageData = null;
    texHasRest = false;
  }

  return {
    setLightCanvas,
    clearLightCanvas,
    setShellCanvas,
    clearShellCanvas,
    setGlowCanvas,
    clearGlowCanvas,
    setBaseCanvas,
    clearBaseCanvas,
    update,
    dispose
  };
}
