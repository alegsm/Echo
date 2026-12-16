import {
  ORB_DIAMETER_PX,
  ORB_GATHER_MS,
  ORB_RISE_MS,
  PILL_VIEW_HEIGHT_PX,
  PILL_VIEW_WIDTH_PX
} from './border-light';
import { MORPH_OUTWARD_MS, MORPH_RETURN_MS, type ShellPhase } from './overlay-shell-phase';
import type { StatusTone } from './state-tone';

/** Diameter of `.orb-shell` in idle resting (`overlay-shell.css`). */
export const IDLE_ORB_DIAMETER_PX = 33;

export type ShellSize = {
  width: number;
  height: number;
};

/**
 * Allocation-free CSS cubic-bezier easing curves matching overlay-shell.css
 * (`ease`, `ease-out`, `ease-in-out`).
 */
export function cubicBezier(x1: number, y1: number, x2: number, y2: number, x: number): number {
  if (x <= 0) return 0;
  if (x >= 1) return 1;

  const cx = 3 * x1;
  const bx = 3 * (x2 - x1) - cx;
  const ax = 1 - cx - bx;

  const cy = 3 * y1;
  const by = 3 * (y2 - y1) - cy;
  const ay = 1 - cy - by;

  let s = x;
  for (let i = 0; i < 6; i++) {
    const err = ((ax * s + bx) * s + cx) * s - x;
    if (err > -1e-7 && err < 1e-7) {
      return ((ay * s + by) * s + cy) * s;
    }
    const slope = (3 * ax * s + 2 * bx) * s + cx;
    if (slope < 1e-6) break;
    s -= err / slope;
    if (s < 0 || s > 1) break;
  }

  let lo = 0;
  let hi = 1;
  s = x;
  for (let i = 0; i < 24; i++) {
    const mid = 0.5 * (lo + hi);
    const val = ((ax * mid + bx) * mid + cx) * mid;
    if (val < x) {
      lo = mid;
    } else {
      hi = mid;
    }
    s = mid;
    if (hi - lo < 1e-7) break;
  }
  return ((ay * s + by) * s + cy) * s;
}

/** CSS `ease` (`cubic-bezier(0.25, 0.1, 0.25, 1)`). */
export function ease(t: number): number {
  return cubicBezier(0.25, 0.1, 0.25, 1, t);
}

/** CSS `ease-out` (`cubic-bezier(0, 0, 0.58, 1)`). */
export function easeOut(t: number): number {
  return cubicBezier(0, 0, 0.58, 1, t);
}

/** CSS `ease-in-out` (`cubic-bezier(0.42, 0, 0.58, 1)`). */
export function easeInOut(t: number): number {
  return cubicBezier(0.42, 0, 0.58, 1, t);
}

type EasingFn = (t: number) => number;

type AxisTransition = {
  start: number;
  adjustedStart: number;
  end: number;
  startTime: number;
  delay: number;
  duration: number;
  curve: EasingFn;
};

function sampleAxis(axis: AxisTransition, now: number): number {
  if (axis.duration <= 0 || axis.start === axis.end) return axis.end;
  if (now >= axis.startTime + axis.delay + axis.duration) return axis.end;
  const elapsed = now - axis.startTime - axis.delay;
  if (elapsed <= 0) return axis.start;
  return axis.start + (axis.end - axis.start) * axis.curve(elapsed / axis.duration);
}

function isAxisRunning(axis: AxisTransition, now: number): boolean {
  return axis.duration > 0 && axis.start !== axis.end && now < axis.startTime + axis.delay + axis.duration;
}

function setAxisTarget(
  axis: AxisTransition,
  target: number,
  duration: number,
  delay: number,
  curve: EasingFn,
  now: number,
  snap: boolean
): void {
  if (snap) {
    axis.start = target;
    axis.adjustedStart = target;
    axis.end = target;
    axis.startTime = now;
    axis.delay = 0;
    axis.duration = 0;
    axis.curve = curve;
    return;
  }
  if (axis.end === target) return;

  const current = sampleAxis(axis, now);
  if (current === target || duration <= 0) {
    axis.start = target;
    axis.adjustedStart = target;
    axis.end = target;
    axis.startTime = now;
    axis.delay = 0;
    axis.duration = 0;
    axis.curve = curve;
    return;
  }

  let nextDuration = duration;
  let nextAdjustedStart = current;
  if (isAxisRunning(axis, now) && target === axis.adjustedStart) {
    const span = Math.abs(axis.end - axis.adjustedStart);
    if (span > 0) {
      const factor = Math.min(1, Math.abs(current - target) / span);
      nextDuration = duration * factor;
    }
    nextAdjustedStart = axis.end;
  }

  axis.start = current;
  axis.adjustedStart = nextAdjustedStart;
  axis.end = target;
  axis.startTime = now;
  axis.delay = delay > 0 ? delay : 0;
  axis.duration = nextDuration;
  axis.curve = curve;
}

export type ShellSizeModel = {
  update(phase: ShellPhase['phase'], tone: StatusTone, now: number, snap: boolean): void;
  sample(now: number, out: ShellSize): ShellSize;
};

/**
 * Allocation-free model of `.orb-shell`'s CSS width and height transitions
 * (`overlay-shell.css`), mirroring CSS reversing shortening and delays.
 */
export function createShellSizeModel(
  initialPhase: ShellPhase['phase'] = 'resting',
  initialTone: StatusTone = 'idle'
): ShellSizeModel {
  const initialW =
    initialPhase === 'outward' || initialPhase === 'landed'
      ? PILL_VIEW_WIDTH_PX
      : initialPhase === 'resting' && initialTone === 'idle'
        ? IDLE_ORB_DIAMETER_PX
        : ORB_DIAMETER_PX;
  const initialH =
    initialPhase === 'outward' || initialPhase === 'landed'
      ? PILL_VIEW_HEIGHT_PX
      : initialPhase === 'resting' && initialTone === 'idle'
        ? IDLE_ORB_DIAMETER_PX
        : ORB_DIAMETER_PX;

  const w: AxisTransition = {
    start: initialW,
    adjustedStart: initialW,
    end: initialW,
    startTime: 0,
    delay: 0,
    duration: 0,
    curve: ease
  };
  const h: AxisTransition = {
    start: initialH,
    adjustedStart: initialH,
    end: initialH,
    startTime: 0,
    delay: 0,
    duration: 0,
    curve: ease
  };

  function update(phase: ShellPhase['phase'], tone: StatusTone, now: number, snap: boolean): void {
    if (phase === 'outward' || phase === 'landed') {
      setAxisTarget(w, PILL_VIEW_WIDTH_PX, MORPH_OUTWARD_MS, 0, easeOut, now, snap);
      setAxisTarget(h, PILL_VIEW_HEIGHT_PX, MORPH_OUTWARD_MS, 0, easeOut, now, snap);
    } else if (phase === 'returning') {
      setAxisTarget(w, ORB_DIAMETER_PX, MORPH_RETURN_MS, 0, easeOut, now, snap);
      setAxisTarget(h, ORB_DIAMETER_PX, MORPH_RETURN_MS, 0, easeInOut, now, snap);
    } else if (tone === 'idle') {
      setAxisTarget(w, IDLE_ORB_DIAMETER_PX, ORB_RISE_MS, ORB_GATHER_MS, ease, now, snap);
      setAxisTarget(h, IDLE_ORB_DIAMETER_PX, ORB_RISE_MS, ORB_GATHER_MS, ease, now, snap);
    } else {
      setAxisTarget(w, ORB_DIAMETER_PX, ORB_RISE_MS, 0, ease, now, snap);
      setAxisTarget(h, ORB_DIAMETER_PX, ORB_RISE_MS, 0, ease, now, snap);
    }
  }

  function sample(now: number, out: ShellSize): ShellSize {
    out.width = sampleAxis(w, now);
    out.height = sampleAxis(h, now);
    return out;
  }

  return { update, sample };
}
