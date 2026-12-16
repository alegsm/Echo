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
