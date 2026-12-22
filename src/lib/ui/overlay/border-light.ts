export type Rgb = [number, number, number];
export type TonePair = [Rgb, Rgb];
export type LightShapeKind = 'orb' | 'pill';
export type LightShape = LightShapeKind | number;

export type LightPhase = {
  white: number;
  color: number;
  gap: number;
  stretch: number;
};

export const LIGHT_LENGTH_SCALE = 0.75;
export const LIGHT_THICKNESS_PX = 0.5;
export const LIGHT_GLOW_PX = 2.5;
export const TONE_SPREAD_DEG = 25;
export const TONE_MIN_SATURATION = 0.92;
export const TONE_MAX_LIGHTNESS = 0.62;
export const TONE_RAMP_LOW = 0.35;
export const TONE_RAMP_HIGH = 0.7;

export const PROFILE_HALF_SPAN_PX = 2.5;
export const PROFILE_SPAN_PX = PROFILE_HALF_SPAN_PX * 2;

export const CYCLE_DURATION_S = 5.4;
export const CYCLE_TRAVEL_S = 2.9;
export const CYCLE_REST_END_S = 4.8;
export const CYCLE_PEEL_S = CYCLE_DURATION_S - CYCLE_REST_END_S;
export const CYCLE_ENTRY_S = 0.36;
export const SPIN_LAP_S = 4.17;

export const ORB_BINS = 64;
export const PILL_BINS = 256;
export const PILL_HALF_STRAIGHT_BINS = 51;
export const PILL_END_BINS = 26;
export const PILL_BOTTOM_STRAIGHT_BINS = 102;

export const PILL_VIEW_WIDTH_PX = 332;
export const PILL_VIEW_HEIGHT_PX = 48;
export const PILL_RECT_WIDTH_PX = 330;
export const PILL_RECT_HEIGHT_PX = 46;
export const PILL_RADIUS_PX = 23;
export const PILL_BLEED_PX = 4;
export const PILL_STRAIGHT_PX = PILL_VIEW_WIDTH_PX - PILL_VIEW_HEIGHT_PX;
export const SHELL_WIDTH_PX = PILL_VIEW_WIDTH_PX + PILL_BLEED_PX * 2;
export const SHELL_HEIGHT_PX = PILL_VIEW_HEIGHT_PX + PILL_BLEED_PX * 2;
export const SHELL_CENTER_X_PX = SHELL_WIDTH_PX / 2;
export const SHELL_CENTER_Y_PX = SHELL_HEIGHT_PX / 2;

export const ORB_BOX_PX = 68;
export const ORB_CENTER_PX = ORB_BOX_PX / 2;
export const ORB_DIAMETER_PX = 44;
export const ORB_RADIUS_PX = ORB_DIAMETER_PX / 2 - 1;

/** How long the rest highlight takes to rise and bend onto the orb rim (and drop back to centre). */
export const ORB_RISE_MS = 180;
/** How long the merged top highlight takes to split into the three travelling highlights. */
export const ORB_SPLIT_MS = 240;
/** How long the travelling highlights take to gather and merge at the top before returning to rest. */
export const ORB_GATHER_MS = 240;

export const REST_LINE_WIDTH_PX = 20;
export const REST_LINE_COLOR = '#f7f4ef';
export const WARNING_BASE_COLOR = '#4d1b1e';

const REST_ARC_SPAN = REST_LINE_WIDTH_PX / 2 / (2 * Math.PI * ORB_RADIUS_PX) / LIGHT_LENGTH_SCALE;

const ORB_PRIMARY_LEN = 0.135;
const ORB_COLOR_WIDTH = 0.19;
const PILL_PRIMARY_LEN = 0.118;
const PILL_COLOR_WIDTH = 0.169;

const PILL_HALF_STRAIGHT = (PILL_RECT_WIDTH_PX - PILL_RADIUS_PX * 2) / 2;
const PILL_END_ARC = PILL_RADIUS_PX * Math.PI;
const PILL_PERIMETER = 2 * (PILL_HALF_STRAIGHT * 2 + PILL_END_ARC);

const WHITE: Rgb = [255, 255, 255];
const FALLBACK_TONE: Rgb = [189, 238, 255];
const WHITE_ARC_EXPONENT = 2.7;
const COLOR_ARC_EXPONENT = 1.9;

export const STILL_PHASE: Readonly<LightPhase> = Object.freeze({
  white: 0,
  color: 0.03,
  gap: 0.03,
  stretch: 1
});

function clamp(x: number): number {
  return x < 0 ? 0 : x > 1 ? 1 : x;
}

function mod1(x: number): number {
  return x - Math.floor(x);
}

function smoothstep(x: number): number {
  const t = clamp(x);
  return t * t * (3 - 2 * t);
}

function hslChannel(n: number, h30: number, l: number, a: number): number {
  const k = (n + h30) % 12;
  const t = Math.max(-1, Math.min(k - 3, 9 - k, 1));
  return Math.round(255 * (l - a * t));
}

function writeHslToRgb(h: number, s: number, l: number, out: Rgb): void {
  const a = s * (l < 0.5 ? l : 1 - l);
  const h30 = h / 30;
  out[0] = hslChannel(0, h30, l, a);
  out[1] = hslChannel(8, h30, l, a);
  out[2] = hslChannel(4, h30, l, a);
}

function hexNibble(code: number): number {
  if (code >= 48 && code <= 57) return code - 48;
  if (code >= 65 && code <= 70) return code - 55;
  if (code >= 97 && code <= 102) return code - 87;
  return -1;
}

function skipWs(str: string, i: number, end: number): number {
  while (i < end && str.charCodeAt(i) <= 32) i++;
  return i;
}

function parseChannelInto(str: string, i: number, end: number, out: Rgb, slot: 0 | 1 | 2): number {
  let value = 0;
  let sawDigit = false;
  while (i < end) {
    const code = str.charCodeAt(i);
    if (code >= 48 && code <= 57) {
      value = value * 10 + (code - 48);
      sawDigit = true;
      i++;
    } else {
      break;
    }
  }
  if (i < end && str.charCodeAt(i) === 46) {
    i++;
    let scale = 0.1;
    while (i < end) {
      const code = str.charCodeAt(i);
      if (code >= 48 && code <= 57) {
        value += (code - 48) * scale;
        scale *= 0.1;
        sawDigit = true;
        i++;
      } else {
        break;
      }
    }
  }
  if (!sawDigit) return -1;
  const rounded = Math.round(value);
  out[slot] = rounded < 0 ? 0 : rounded > 255 ? 255 : rounded;
  return i;
}

/** Parse a `#rgb`, `#rrggbb`, `rgb(...)` or `rgba(...)` string into `out` without allocating. */
export function parseRgb(color: string, out: Rgb): Rgb | null {
  let end = color.length;
  while (end > 0 && color.charCodeAt(end - 1) <= 32) end--;
  let i = skipWs(color, 0, end);
  if (i >= end) return null;

  if (color.charCodeAt(i) === 35) {
    const hexStart = i + 1;
    const hexLen = end - hexStart;
    if (hexLen === 6) {
      const h0 = hexNibble(color.charCodeAt(hexStart));
      const h1 = hexNibble(color.charCodeAt(hexStart + 1));
      const h2 = hexNibble(color.charCodeAt(hexStart + 2));
      const h3 = hexNibble(color.charCodeAt(hexStart + 3));
      const h4 = hexNibble(color.charCodeAt(hexStart + 4));
      const h5 = hexNibble(color.charCodeAt(hexStart + 5));
      if ((h0 | h1 | h2 | h3 | h4 | h5) < 0) return null;
      out[0] = (h0 << 4) | h1;
      out[1] = (h2 << 4) | h3;
      out[2] = (h4 << 4) | h5;
      return out;
    }
    if (hexLen === 3) {
      const h0 = hexNibble(color.charCodeAt(hexStart));
      const h1 = hexNibble(color.charCodeAt(hexStart + 1));
      const h2 = hexNibble(color.charCodeAt(hexStart + 2));
      if ((h0 | h1 | h2) < 0) return null;
      out[0] = (h0 << 4) | h0;
      out[1] = (h1 << 4) | h1;
      out[2] = (h2 << 4) | h2;
      return out;
    }
    return null;
  }

  if (
    end - i < 4 ||
    (color.charCodeAt(i) | 32) !== 114 ||
    (color.charCodeAt(i + 1) | 32) !== 103 ||
    (color.charCodeAt(i + 2) | 32) !== 98
  ) {
    return null;
  }
  i += 3;
  if (i < end && (color.charCodeAt(i) | 32) === 97) i++;
  if (i >= end || color.charCodeAt(i) !== 40) return null;
  i = skipWs(color, i + 1, end);

  i = parseChannelInto(color, i, end, out, 0);
  if (i < 0) return null;
  i = skipWs(color, i, end);
  if (i >= end || color.charCodeAt(i) !== 44) return null;
  i = skipWs(color, i + 1, end);

  i = parseChannelInto(color, i, end, out, 1);
  if (i < 0) return null;
  i = skipWs(color, i, end);
  if (i >= end || color.charCodeAt(i) !== 44) return null;
  i = skipWs(color, i + 1, end);

  i = parseChannelInto(color, i, end, out, 2);
  if (i < 0) return null;
  return out;
}

/**
 * Compute the two highlight tones flanking a state colour's hue by ±25°,
 * clamped to saturation >= 0.92 and lightness <= 0.62, writing into `out`
 * without allocating. Saturation between 0.35 and 0.70 ramps smoothly from
 * the input colour toward the full pair tone, so idle (#f7f4ef) stays untinted
 * and colour tweens cross into the pair without a one-frame jump.
 */
export function pair(color: string, out: TonePair): TonePair {
  const first = out[0];
  const second = out[1];
  if (!parseRgb(color, first)) {
    first[0] = FALLBACK_TONE[0];
    first[1] = FALLBACK_TONE[1];
    first[2] = FALLBACK_TONE[2];
  }
  const r8 = first[0];
  const g8 = first[1];
  const b8 = first[2];
  const r = r8 / 255;
  const g = g8 / 255;
  const b = b8 / 255;
  const max = r > g ? (r > b ? r : b) : g > b ? g : b;
  const min = r < g ? (r < b ? r : b) : g < b ? g : b;
  const d = max - min;
  const l = (max + min) / 2;
  const s = d ? d / (1 - Math.abs(2 * l - 1)) : 0;
  const k = smoothstep((s - TONE_RAMP_LOW) / (TONE_RAMP_HIGH - TONE_RAMP_LOW));
  if (k <= 0) {
    second[0] = r8;
    second[1] = g8;
    second[2] = b8;
    return out;
  }
  const h = 60 * (max === r ? ((g - b) / d + 6) % 6 : max === g ? (b - r) / d + 2 : (r - g) / d + 4);
  const sat = s > TONE_MIN_SATURATION ? s : TONE_MIN_SATURATION;
  const light = l < TONE_MAX_LIGHTNESS ? l : TONE_MAX_LIGHTNESS;
  writeHslToRgb((h - TONE_SPREAD_DEG + 360) % 360, sat, light, first);
  writeHslToRgb((h + TONE_SPREAD_DEG) % 360, sat, light, second);
  if (k < 1) {
    first[0] = Math.round(r8 + (first[0] - r8) * k);
    first[1] = Math.round(g8 + (first[1] - g8) * k);
    first[2] = Math.round(b8 + (first[2] - b8) * k);
    second[0] = Math.round(r8 + (second[0] - r8) * k);
    second[1] = Math.round(g8 + (second[1] - g8) * k);
    second[2] = Math.round(b8 + (second[2] - b8) * k);
  }
  return out;
}

/** Unwrapped white highlight lap position for the 5.4 s cycle law (two laps per cycle). */
export function cycleLaps(clockSeconds: number): number {
  const cycles = Math.floor(clockSeconds / CYCLE_DURATION_S);
  const tau = clockSeconds - cycles * CYCLE_DURATION_S;
  const u = Math.min(tau / CYCLE_TRAVEL_S, 1);
  return 2 * cycles + 2 * u - Math.sin(4 * Math.PI * u) / (2 * Math.PI);
}

/** Unwrapped white highlight lap position for the steady joined spin law. */
export function spinLaps(clockSeconds: number): number {
  return clockSeconds / SPIN_LAP_S;
}

/**
 * Blend a live highlight phase toward a single merged highlight at `anchor`
 * (an integer lap at the rim top) by `spread` (0 = gathered, 1 = live),
 * writing into `out` without allocating.
 */
export function gatherPhase(
  source: Readonly<LightPhase>,
  laps: number,
  anchor: number,
  spread: number,
  out: LightPhase
): LightPhase {
  const s = clamp(spread);
  const white = mod1(anchor + (laps - anchor) * s);
  const gap = 0.03 + (source.gap - 0.03) * s;
  out.white = white;
  out.color = mod1(white + gap);
  out.gap = gap;
  out.stretch = 1 + (source.stretch - 1) * s;
  return out;
}

/** Evaluate the 5.4 s travel-rest-peel cycle law into `out` without allocating. */
export function evalCyclePhase(clockSeconds: number, out: LightPhase): LightPhase {
  const tau = ((clockSeconds % CYCLE_DURATION_S) + CYCLE_DURATION_S) % CYCLE_DURATION_S;
  const u = Math.min(tau / CYCLE_TRAVEL_S, 1);
  const white = 2 * u - Math.sin(4 * Math.PI * u) / (2 * Math.PI);
  let gap: number;
  let stretch: number;
  if (tau < CYCLE_TRAVEL_S) {
    const sin2 = Math.sin(2 * Math.PI * u);
    const sinSq = sin2 * sin2;
    gap = 0.03 + 0.25 * (1 - smoothstep(u)) + 0.07 * sinSq;
    // dW/du = 2(1 - cos(4*pi*u)) = 4*sin^2(2*pi*u); peak dW/du = 4.
    stretch = 1 + 0.8 * sinSq;
  } else if (tau < CYCLE_REST_END_S) {
    gap = 0.03;
    stretch = 1;
  } else {
    gap = 0.03 + 0.25 * smoothstep((tau - CYCLE_REST_END_S) / CYCLE_PEEL_S);
    stretch = 1;
  }
  out.white = mod1(white);
  out.color = mod1(white + gap);
  out.gap = gap;
  out.stretch = stretch;
  return out;
}

/** Evaluate the steady joined spin law (loading state) into `out` without allocating. */
export function evalSpinPhase(clockSeconds: number, out: LightPhase): LightPhase {
  const white = mod1(clockSeconds / SPIN_LAP_S);
  out.white = white;
  out.color = mod1(white + 0.03);
  out.gap = 0.03;
  out.stretch = 1;
  return out;
}

/**
 * Piecewise-linear lap-time to arc-length fraction for Echo's 330x46 r23 stadium,
 * clockwise from top centre (0.15 per half-straight, 0.20 per semicircular end).
 */
export function mapPillPosition(position: number): number {
  const q = mod1(position);
  const side = q < 0.5 ? 0 : 1;
  const f = q - side * 0.5;
  let arcLen: number;
  if (f < 0.15) {
    arcLen = (f / 0.15) * PILL_HALF_STRAIGHT;
  } else if (f < 0.35) {
    arcLen = PILL_HALF_STRAIGHT + ((f - 0.15) / 0.2) * PILL_END_ARC;
  } else {
    arcLen = PILL_HALF_STRAIGHT + PILL_END_ARC + ((f - 0.35) / 0.15) * PILL_HALF_STRAIGHT;
  }
  return side * 0.5 + arcLen / PILL_PERIMETER;
}

/**
 * Piecewise-linear lap-time to arc-length fraction for a morphing stadium
 * parameterized by `sigma = clamp((w - h) / 284)` (0 = orb circle, 1 = landed pill).
 * Half-lap time splits `0.15*sigma | 0.5 - 0.3*sigma | 0.15*sigma`: uniform at
 * `sigma = 0` and identical to `mapPillPosition` at `sigma = 1`.
 */
export function mapStadiumPosition(position: number, sigma: number): number {
  const s = clamp(sigma);
  if (s <= 0) return mod1(position);
  if (s >= 1) return mapPillPosition(position);
  const q = mod1(position);
  const side = q < 0.5 ? 0 : 1;
  const f = q - side * 0.5;
  const tStraight = 0.15 * s;
  const tEnd = 0.5 - 0.3 * s;
  const halfStraight = PILL_HALF_STRAIGHT * s;
  const r = ORB_RADIUS_PX + (PILL_RADIUS_PX - ORB_RADIUS_PX) * s;
  const endArc = r * Math.PI;
  const perimeter = 2 * (halfStraight * 2 + endArc);
  let arcLen: number;
  if (f < tStraight) {
    arcLen = (f / tStraight) * halfStraight;
  } else if (f < tStraight + tEnd) {
    arcLen = halfStraight + ((f - tStraight) / tEnd) * endArc;
  } else {
    arcLen = halfStraight + endArc + ((f - tStraight - tEnd) / tStraight) * halfStraight;
  }
  return side * 0.5 + arcLen / perimeter;
}

export function profileRows(dpr: number): number {
  const safeDpr = Number.isFinite(dpr) && dpr > 0 ? dpr : 1;
  return Math.round(5 * safeDpr) * 2 + 1;
}

/** Build the symmetric cross-section profile across +-2.5 px for a given DPR. */
export function buildProfile(dpr: number): Float32Array {
  const safeDpr = Number.isFinite(dpr) && dpr > 0 ? dpr : 1;
  const rows = profileRows(safeDpr);
  const out = new Float32Array(rows);
  const denom = rows - 1;
  const halfThickness = LIGHT_THICKNESS_PX / 2;
  const glowDenom = LIGHT_GLOW_PX * LIGHT_GLOW_PX;
  const tightDenom = 0.38 + LIGHT_THICKNESS_PX * 0.33;
  for (let r = 0; r < rows; r++) {
    const d = Math.abs((r / denom - 0.5) * PROFILE_SPAN_PX);
    const line = clamp((halfThickness - d) * safeDpr + 0.5);
    const halo =
      0.46 * Math.exp((-3.3 * d * d) / glowDenom) +
      0.17 * Math.exp((-d * d) / tightDenom);
    out[r] = Math.min(1, line + halo);
  }
  return out;
}

function softArc(
  out: Float32Array,
  bins: number,
  center: number,
  span: number,
  c1: Rgb,
  c2: Rgb,
  level: number,
  whiteArc: boolean
): void {
  const width = Math.min(0.49, span * LIGHT_LENGTH_SCALE) * bins;
  if (width <= 0 || level <= 0) return;
  const p = center * bins - 0.5;
  const exp = whiteArc ? WHITE_ARC_EXPONENT : COLOR_ARC_EXPONENT;
  const mask = bins - 1;
  const r1 = c1[0];
  const g1 = c1[1];
  const b1 = c1[2];
  const dr = c2[0] - r1;
  const dg = c2[1] - g1;
  const db = c2[2] - b1;
  const start = Math.ceil(p - width);
  const end = Math.floor(p + width);
  for (let i = start; i <= end; i++) {
    const u = (i - p) / width;
    const v = Math.abs(u);
    const cos = Math.cos((v * Math.PI) / 2);
    if (cos <= 0) continue;
    const f = level * Math.pow(cos, exp);
    const t = clamp(0.73 + u * 1.55);
    const idx = (i & mask) * 3;
    out[idx] += f * (r1 + dr * t);
    out[idx + 1] += f * (g1 + dg * t);
    out[idx + 2] += f * (b1 + db * t);
  }
}

/** Accumulate the three approved highlights into `out` (length = bins * 3) without allocating. */
export function addHighlights(
  out: Float32Array,
  bins: number,
  phase: Readonly<LightPhase>,
  tonePair: TonePair,
  shape: LightShape,
  weight = 1,
  opposite = 0.5
): void {
  if (weight <= 0) return;
  const sigma = shape === 'orb' ? 0 : shape === 'pill' ? 1 : clamp(shape);
  const x =
    sigma <= 0
      ? mod1(phase.white)
      : sigma >= 1
        ? mapPillPosition(phase.white)
        : mapStadiumPosition(phase.white, sigma);
  const y =
    sigma <= 0
      ? mod1(phase.color)
      : sigma >= 1
        ? mapPillPosition(phase.color)
        : mapStadiumPosition(phase.color, sigma);
  const b = tonePair[0];
  const m = tonePair[1];
  const gap = phase.gap;
  const joined = clamp(1 - gap / 0.15);
  const len = (ORB_PRIMARY_LEN + (PILL_PRIMARY_LEN - ORB_PRIMARY_LEN) * sigma) * phase.stretch;

  softArc(out, bins, x, len * 1.57, b, b, 0.35 * weight, true);
  softArc(out, bins, x, len, WHITE, WHITE, 1.24 * weight, true);

  const width = (ORB_COLOR_WIDTH + (PILL_COLOR_WIDTH - ORB_COLOR_WIDTH) * sigma) * (1 - 0.31 * joined);
  const split = clamp((gap - 0.037) / 0.093);
  if (split > 0) {
    softArc(out, bins, y, width, b, m, 1.05 * split * weight, false);
    softArc(out, bins, y - 0.053, width * 0.76, b, b, 0.54 * split * weight, true);
  }
  if (split < 1) {
    const restWeight = (1 - split) * weight;
    const flankM = len * 0.46;
    const flankB = len * 0.68;
    const spanM = len * 0.63;
    const spanB = len * 0.46;
    softArc(out, bins, x - flankM, spanM, m, m, 0.64 * restWeight, true);
    softArc(out, bins, x - flankB, spanB, b, b, 0.58 * restWeight, true);
    softArc(out, bins, x + flankM, spanM, m, m, 0.64 * restWeight, true);
    softArc(out, bins, x + flankB, spanB, b, b, 0.58 * restWeight, true);
  }

  softArc(out, bins, x - opposite, len, WHITE, WHITE, 1.2 * weight, true);
}

const REST_LINE_RGB: Rgb = [0, 0, 0];
parseRgb(REST_LINE_COLOR, REST_LINE_RGB);

/**
 * Accumulate the 20 px tapered rest highlight in `REST_LINE_COLOR` centred at
 * the rim top (position 0) into `out`, without allocating.
 */
export function addRestArc(out: Float32Array, bins: number, weight = 1, perimeter?: number): void {
  if (weight <= 0) return;
  const span =
    perimeter !== undefined && perimeter > 0
      ? REST_LINE_WIDTH_PX / 2 / perimeter / LIGHT_LENGTH_SCALE
      : REST_ARC_SPAN;
  softArc(out, bins, 0, span, REST_LINE_RGB, REST_LINE_RGB, weight, true);
}

/**
 * Fill a straight-strip RGB buffer with one rest highlight: brightest at the
 * middle (peak level 1.0) and tapering to zero at both ends with the white
 * highlight's `softArc` profile, in `REST_LINE_COLOR`, without allocating.
 */
export function fillRestLight(out: Float32Array, bins: number): void {
  const r = REST_LINE_RGB[0];
  const g = REST_LINE_RGB[1];
  const b = REST_LINE_RGB[2];
  for (let i = 0; i < bins; i++) {
    const u = ((i + 0.5) / bins) * 2 - 1;
    const f = Math.pow(Math.cos((Math.abs(u) * Math.PI) / 2), WHITE_ARC_EXPONENT);
    const j = i * 3;
    out[j] = f * r;
    out[j + 1] = f * g;
    out[j + 2] = f * b;
  }
}

/**
 * Expand binned RGB light and the radial cross-section into an unpremultiplied
 * RGBA texture buffer (alpha = max channel), matching the lab `rim()` encoding.
 * Speech (gain 1..2) lifts each channel by the same fraction of its headroom,
 * preserving hue even at full alpha. Raise the softer rows more than the core
 * with a smooth curve that keeps zero transparent and full coverage opaque.
 */
export function fillLightTexture(
  light: Float32Array,
  profile: Float32Array,
  bins: number,
  rows: number,
  out: Uint8ClampedArray,
  gain = 1
): void {
  const pulse = smoothstep(gain - 1);
  const lift = 0.46 * pulse;
  const width = 3.5 * pulse;
  for (let r = 0; r < rows; r++) {
    const f = profile[r];
    const rowOffset = r * bins * 4;
    for (let i = 0; i < bins; i++) {
      const j = i * 3;
      const k = rowOffset + i * 4;
      const rr = f * light[j];
      const gg = f * light[j + 1];
      const bb = f * light[j + 2];
      const cr = rr > 255 ? 255 : rr;
      const cg = gg > 255 ? 255 : gg;
      const cb = bb > 255 ? 255 : bb;
      const alpha = cr > cg ? (cr > cb ? cr : cb) : (cg > cb ? cg : cb);
      if (alpha < 0.5) {
        out[k] = 0;
        out[k + 1] = 0;
        out[k + 2] = 0;
        out[k + 3] = 0;
      } else {
        const unit = (255 / alpha) * (1 - lift);
        out[k] = cr * unit + 255 * lift;
        out[k + 1] = cg * unit + 255 * lift;
        out[k + 2] = cb * unit + 255 * lift;
        out[k + 3] = alpha * (1 + width) / (1 + width * alpha / 255);
      }
    }
  }
}
