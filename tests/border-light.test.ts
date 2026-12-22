import { expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import type { HTMLCanvasElement, Window } from 'happy-dom';
import {
  CYCLE_DURATION_S,
  CYCLE_ENTRY_S,
  LIGHT_GLOW_PX,
  ORB_BINS,
  ORB_CENTER_PX,
  ORB_DIAMETER_PX,
  ORB_GATHER_MS,
  ORB_RADIUS_PX,
  ORB_RISE_MS,
  ORB_SPLIT_MS,
  PILL_BINS,
  PILL_BOTTOM_STRAIGHT_BINS,
  PILL_END_BINS,
  PILL_HALF_STRAIGHT_BINS,
  PILL_VIEW_HEIGHT_PX,
  PILL_VIEW_WIDTH_PX,
  PROFILE_HALF_SPAN_PX,
  PROFILE_SPAN_PX,
  REST_LINE_COLOR,
  REST_LINE_WIDTH_PX,
  SHELL_HEIGHT_PX,
  SHELL_WIDTH_PX,
  STILL_PHASE,
  addHighlights,
  addRestArc,
  buildProfile,
  cycleLaps,
  evalCyclePhase,
  evalSpinPhase,
  fillLightTexture,
  fillRestLight,
  gatherPhase,
  mapPillPosition,
  mapStadiumPosition,
  pair,
  parseRgb,
  profileRows,
  spinLaps,
  type LightPhase,
  type Rgb,
  type TonePair
} from '../src/lib/ui/overlay/border-light';
import { MORPH_OUTWARD_MS, MORPH_RETURN_MS } from '../src/lib/ui/overlay/overlay-shell-phase';
import {
  IDLE_ORB_DIAMETER_PX,
  createShellSizeModel,
  ease,
  easeInOut,
  easeOut
} from '../src/lib/ui/overlay/shell-motion';
import { TONE_COLOR, TONE_SPEED, restartsOrbCycle, type StatusTone } from '../src/lib/ui/overlay/state-tone';
import { clientHarness } from './helpers/mount-svelte';
import { sourcePath } from './helpers/render-svelte';

function rgbToHsl([r8, g8, b8]: Rgb): { h: number; s: number; l: number } {
  const r = r8 / 255;
  const g = g8 / 255;
  const b = b8 / 255;
  const max = Math.max(r, g, b);
  const min = Math.min(r, g, b);
  const d = max - min;
  const l = (max + min) / 2;
  const h = d
    ? 60 * (max === r ? ((g - b) / d + 6) % 6 : max === g ? (b - r) / d + 2 : (r - g) / d + 4)
    : 0;
  const s = d ? d / (1 - Math.abs(2 * l - 1)) : 0;
  return { h: (h + 360) % 360, s, l };
}

function signedHueDelta(a: number, b: number): number {
  return ((a - b + 540) % 360) - 180;
}

function circularDelta(a: number, b: number): number {
  const diff = Math.abs(a - b) % 1;
  return Math.min(diff, 1 - diff);
}

const ACTIVE_TONES: readonly Exclude<StatusTone, 'idle'>[] = [
  'active',
  'handsFree',
  'warning',
  'loading',
  'success',
  'error',
  'copied'
];

test('pair() computes ±25° flanking tones with saturation >= 0.92 and lightness <= 0.62 for all 7 tones', () => {
  const baseRgb: Rgb = [0, 0, 0];
  const out: TonePair = [
    [0, 0, 0],
    [0, 0, 0]
  ];
  for (const tone of ACTIVE_TONES) {
    const hex = TONE_COLOR[tone];
    expect(parseRgb(hex, baseRgb)).toBe(baseRgb);
    const baseHsl = rgbToHsl(baseRgb);
    const returned = pair(hex, out);
    expect(returned).toBe(out);
    const firstHsl = rgbToHsl(out[0]);
    const secondHsl = rgbToHsl(out[1]);

    // Allow tiny 8-bit integer rounding tolerance (~0.01 on S/L, ~1.5° on hue).
    expect(firstHsl.s).toBeGreaterThanOrEqual(0.91);
    expect(secondHsl.s).toBeGreaterThanOrEqual(0.91);
    expect(firstHsl.l).toBeLessThanOrEqual(0.625);
    expect(secondHsl.l).toBeLessThanOrEqual(0.625);
    expect(signedHueDelta(firstHsl.h, baseHsl.h)).toBeCloseTo(-25, 0);
    expect(signedHueDelta(secondHsl.h, baseHsl.h)).toBeCloseTo(25, 0);
  }
});

test('pair() ramps smoothly across saturation 0.35..0.70, keeps #f7f4ef untinted and leaves the 7 state pairs unchanged', () => {
  const out: TonePair = [
    [0, 0, 0],
    [0, 0, 0]
  ];
  expect(pair(REST_LINE_COLOR, out)).toEqual([
    [247, 244, 239],
    [247, 244, 239]
  ]);

  const expectedStatePairs: Record<Exclude<StatusTone, 'idle'>, TonePair> = {
    active: [[61, 255, 224], [61, 124, 255]],
    handsFree: [[255, 98, 61], [250, 255, 61]],
    warning: [[255, 61, 153], [255, 131, 61]],
    loading: [[61, 96, 255], [188, 61, 255]],
    success: [[68, 247, 64], [64, 247, 213]],
    error: [[255, 45, 87], [255, 178, 45]],
    copied: [[73, 61, 255], [235, 61, 255]]
  };
  for (const tone of ACTIVE_TONES) {
    expect(pair(TONE_COLOR[tone], out)).toEqual(expectedStatePairs[tone]);
  }

  // Mid-ramp saturation (s = 0.6 -> k = smoothstep((0.6 - 0.35) / 0.35)) mixes channel-by-channel
  // from the input RGB toward the full pair tone at the same hue (180°) and lightness (0.5).
  const midInput: Rgb = [51, 204, 204];
  const t = (0.6 - 0.35) / (0.7 - 0.35);
  const k = t * t * (3 - 2 * t);
  // rgb(25, 230, 230) has exact h = 180°, l = 0.5, s = 205/255 ≈ 0.804 (k = 1, sat clamped to 0.92).
  const fullPair = pair('rgb(25, 230, 230)', [
    [0, 0, 0],
    [0, 0, 0]
  ]);
  const midPair = pair('rgb(51, 204, 204)', [
    [0, 0, 0],
    [0, 0, 0]
  ]);
  for (let side = 0; side < 2; side++) {
    for (let ch = 0; ch < 3; ch++) {
      expect(midPair[side][ch]).toBe(Math.round(midInput[ch] + (fullPair[side][ch] - midInput[ch]) * k));
    }
  }

  // Sweeping across saturation 0.30..0.80 produces continuous steps with no single-frame jump at s = 0.5.
  let prev: TonePair | null = null;
  let maxChannelJump = 0;
  for (let step = 0; step <= 50; step++) {
    const s = 0.3 + (step / 50) * 0.5;
    // Construct a cyan-ish RGB with l = 0.5 and exact saturation s (h = 195°).
    const r = Math.round(255 * (0.5 - 0.5 * s));
    const g = Math.round(255 * (0.5 + 0.25 * s));
    const b = Math.round(255 * (0.5 + 0.5 * s));
    const curr = pair(`rgb(${r}, ${g}, ${b})`, [
      [0, 0, 0],
      [0, 0, 0]
    ]);
    if (prev) {
      for (let side = 0; side < 2; side++) {
        for (let ch = 0; ch < 3; ch++) {
          maxChannelJump = Math.max(maxChannelJump, Math.abs(curr[side][ch] - prev[side][ch]));
        }
      }
    }
    prev = [
      [curr[0][0], curr[0][1], curr[0][2]],
      [curr[1][0], curr[1][1], curr[1][2]]
    ];
  }
  expect(maxChannelJump).toBeLessThan(12);
});

test('cycle and spin laws satisfy lap timing, gap schedule, wrap continuity and stretch bounds', () => {
  const p0: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
  evalCyclePhase(0, p0);
  expect(p0.white).toBeCloseTo(0, 9);
  expect(p0.gap).toBeCloseTo(0.28, 9);
  expect(p0.stretch).toBeCloseTo(1, 9);

  // First half-lap peaks at 0.725 s (stretch = 1.8), completes one lap at 1.45 s.
  const mid: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
  evalCyclePhase(0.725, mid);
  expect(mid.white).toBeCloseTo(0.5, 9);
  expect(mid.stretch).toBeCloseTo(1.8, 9);

  const lap1: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
  evalCyclePhase(1.45, lap1);
  expect(circularDelta(lap1.white, 0)).toBeLessThan(1e-9);
  expect(lap1.stretch).toBeCloseTo(1, 9);

  // Rest window from 2.9 s to 4.8 s holds gap <= 0.04 and stretch = 1.
  const probe: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
  for (let t = 2.9; t <= 4.8 + 1e-9; t += 0.1) {
    evalCyclePhase(t, probe);
    expect(probe.gap).toBeLessThanOrEqual(0.04);
    expect(probe.stretch).toBeCloseTo(1, 9);
  }

  // Bounded step per 16 ms across the full 5.4 s cycle including the wrap.
  const prev: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
  const curr: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
  evalCyclePhase(0, prev);
  let maxWhiteStep = 0;
  let maxColorStep = 0;
  let maxGapStep = 0;
  let minStretch = Infinity;
  let maxStretch = -Infinity;
  for (let ms = 16; ms <= CYCLE_DURATION_S * 1000 + 32; ms += 16) {
    evalCyclePhase(ms / 1000, curr);
    maxWhiteStep = Math.max(maxWhiteStep, circularDelta(curr.white, prev.white));
    maxColorStep = Math.max(maxColorStep, circularDelta(curr.color, prev.color));
    maxGapStep = Math.max(maxGapStep, Math.abs(curr.gap - prev.gap));
    minStretch = Math.min(minStretch, curr.stretch);
    maxStretch = Math.max(maxStretch, curr.stretch);
    prev.white = curr.white;
    prev.color = curr.color;
    prev.gap = curr.gap;
    prev.stretch = curr.stretch;
  }
  expect(maxWhiteStep).toBeLessThan(0.05);
  expect(maxColorStep).toBeLessThan(0.05);
  expect(maxGapStep).toBeLessThan(0.02);
  expect(minStretch).toBeGreaterThanOrEqual(1);
  expect(maxStretch).toBeLessThanOrEqual(1.8 + 1e-9);

  // Spin law: steady lap in 4.17 s, g = 0.03, stretch = 1.
  const spin: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
  evalSpinPhase(4.17 / 4, spin);
  expect(spin.white).toBeCloseTo(0.25, 9);
  expect(spin.color).toBeCloseTo(0.28, 9);
  expect(spin.gap).toBeCloseTo(0.03, 9);
  expect(spin.stretch).toBe(1);

  // Unwrapped laps are continuous across cycle and spin wraps; gatherPhase hits STILL_PHASE at spread 0,
  // live phase at spread 1, and keeps 16 ms steps bounded across a laps wrap.
  expect(cycleLaps(0)).toBeCloseTo(0, 9);
  expect(cycleLaps(1.45)).toBeCloseTo(1, 9);
  expect(cycleLaps(2.9)).toBeCloseTo(2, 9);
  expect(cycleLaps(CYCLE_DURATION_S)).toBeCloseTo(2, 9);
  expect(cycleLaps(CYCLE_DURATION_S - 1e-6)).toBeCloseTo(2, 5);
  expect(spinLaps(0)).toBe(0);
  expect(spinLaps(4.17)).toBeCloseTo(1, 9);

  const gathered: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
  const sampleLive: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
  evalCyclePhase(0.725, sampleLive);
  gatherPhase(sampleLive, cycleLaps(0.725), 1, 0, gathered);
  expect(gathered).toEqual(STILL_PHASE);
  gatherPhase(sampleLive, cycleLaps(0.725), 1, 1, gathered);
  expect(gathered.white).toBeCloseTo(sampleLive.white, 9);
  expect(gathered.color).toBeCloseTo(sampleLive.color, 9);
  expect(gathered.gap).toBeCloseTo(sampleLive.gap, 9);
  expect(gathered.stretch).toBeCloseTo(sampleLive.stretch, 9);

  // Sweep across the cycle laps=1 wrap (1.45 s), cycle laps=2 wrap (5.4 s), and spin laps=1 wrap (4.17 s).
  for (const [startMs, endMs, anchor, lapsFn, evalFn] of [
    [1300, 1600, 1, cycleLaps, evalCyclePhase],
    [5250, 5550, 2, cycleLaps, evalCyclePhase],
    [4000, 4340, 1, spinLaps, evalSpinPhase]
  ] as const) {
    const prevG: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
    const currG: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
    const src: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
    evalFn(startMs / 1000, src);
    gatherPhase(src, lapsFn(startMs / 1000), anchor, 0.5, prevG);
    for (let ms = startMs + 16; ms <= endMs; ms += 16) {
      evalFn(ms / 1000, src);
      gatherPhase(src, lapsFn(ms / 1000), anchor, 0.5, currG);
      expect(circularDelta(currG.white, prevG.white)).toBeLessThan(0.05);
      expect(circularDelta(currG.color, prevG.color)).toBeLessThan(0.05);
      prevG.white = currG.white;
      prevG.color = currG.color;
    }
  }

  // CSS cubic-bezier curves in shell-motion.ts hit endpoints, stay monotonic, and match CSS reference midpoints.
  for (const curve of [ease, easeOut, easeInOut]) {
    expect(curve(-0.5)).toBe(0);
    expect(curve(0)).toBe(0);
    expect(curve(1)).toBe(1);
    expect(curve(1.5)).toBe(1);
    let last = 0;
    for (let i = 1; i <= 20; i++) {
      const v = curve(i / 20);
      expect(v).toBeGreaterThanOrEqual(last);
      last = v;
    }
  }
  expect(ease(0.5)).toBeCloseTo(0.8024, 3);
  expect(easeOut(0.5)).toBeCloseTo(0.6845, 3);
  expect(easeInOut(0.5)).toBeCloseTo(0.5, 5);
  expect(easeInOut(0.25) + easeInOut(0.75)).toBeCloseTo(1, 5);
});

test.each(['orb', 'pill'] as const)('speech brightens and widens the same coloured %s highlights at 2×', shape => {
  const bins = shape === 'orb' ? ORB_BINS : PILL_BINS;
  const light = new Float32Array(bins * 3);
  const profile = buildProfile(2);
  const phase = evalCyclePhase(0.8, { ...STILL_PHASE });
  addHighlights(light, bins, phase, pair(TONE_COLOR.active, [[0, 0, 0], [0, 0, 0]]), shape);
  const render = (gain?: number) => {
    const out = new Uint8ClampedArray(bins * profile.length * 4);
    fillLightTexture(light, profile, bins, profile.length, out, gain);
    return out;
  };
  const quiet = render();
  expect(render(1)).toEqual(quiet);
  // Composite over black. Select once so a wider halo cannot dilute the bright sample.
  const peaks: number[] = [];
  for (let k = 0; k < quiet.length; k += 4) {
    const alpha = quiet[k + 3] / 255;
    if ((quiet[k + 2] - quiet[k]) * alpha >= 50 && Math.max(quiet[k + 1], quiet[k + 2]) * alpha >= 165) peaks.push(k);
  }
  expect(peaks.length).toBeGreaterThan(0);
  const columns = new Set(peaks.map(k => k / 4 % bins));
  const samples = [quiet, render(1.35), render(1.75), render(2)].map(texture => {
    let luma = 0, coverage = 0;
    for (const k of peaks) {
      luma += (0.2126 * texture[k] + 0.7152 * texture[k + 1] + 0.0722 * texture[k + 2]) * texture[k + 3] / 255;
      const hue = (t: Uint8ClampedArray) => rgbToHsl([t[k], t[k + 1], t[k + 2]]).h;
      expect(Math.abs(signedHueDelta(hue(texture), hue(quiet)))).toBeLessThan(2);
    }
    for (const bin of columns) for (let row = 0; row < profile.length; row++) {
      if (texture[(row * bins + bin) * 4 + 3] >= 128) coverage++;
    }
    return { luma: luma / peaks.length, coverage };
  });
  for (let i = 1; i < samples.length; i++) {
    expect(samples[i].luma).toBeGreaterThan(samples[i - 1].luma);
    expect(samples[i].coverage).toBeGreaterThanOrEqual(samples[i - 1].coverage);
  }
  expect(samples[2].luma - samples[1].luma).toBeGreaterThanOrEqual(12);
  expect(samples[2].coverage - samples[1].coverage).toBeGreaterThanOrEqual(columns.size);
});

test('still pose is deterministic, places white at top and bottom centre flanked by tones, and encodes unpremultiplied texture', () => {
  const tonePair = pair(TONE_COLOR.active, [
    [0, 0, 0],
    [0, 0, 0]
  ]);
  const a = new Float32Array(ORB_BINS * 3);
  const b = new Float32Array(ORB_BINS * 3);
  addHighlights(a, ORB_BINS, STILL_PHASE, tonePair, 'orb');
  addHighlights(b, ORB_BINS, STILL_PHASE, tonePair, 'orb');
  expect(Array.from(a)).toEqual(Array.from(b));

  // Top centre (bin 0 / 63) and bottom centre (bin 31 / 32) are bright white.
  for (const bin of [0, 63, 31, 32]) {
    expect(a[bin * 3]).toBeGreaterThan(200);
    expect(a[bin * 3 + 1]).toBeGreaterThan(200);
    expect(a[bin * 3 + 2]).toBeGreaterThan(200);
  }
  // Flanking bins carry coloured light from the tone pair (not neutral white) and sides (bin 16 / 48) are dark.
  expect(a[16 * 3] + a[16 * 3 + 1] + a[16 * 3 + 2]).toBe(0);
  expect(a[48 * 3] + a[48 * 3 + 1] + a[48 * 3 + 2]).toBe(0);
  // With opposite = 0 the third highlight sits at white instead of the opposite side (bins 31 / 32 stay dark).
  const mergedThird = new Float32Array(ORB_BINS * 3);
  addHighlights(mergedThird, ORB_BINS, STILL_PHASE, tonePair, 'orb', 1, 0);
  expect(mergedThird[31 * 3] + mergedThird[32 * 3]).toBe(0);
  // addRestArc places a symmetric ~20 px (<= 10 lit bins) #f7f4ef arc at the rim top.
  const restArc = new Float32Array(ORB_BINS * 3);
  addRestArc(restArc, ORB_BINS, 1);
  let litRestArcBins = 0;
  for (let i = 0; i < ORB_BINS; i++) {
    if (restArc[i * 3] >= 0.5 || restArc[i * 3 + 1] >= 0.5 || restArc[i * 3 + 2] >= 0.5) litRestArcBins++;
    expect(restArc[i * 3]).toBeLessThanOrEqual(247);
    expect(restArc[i * 3 + 1]).toBeLessThanOrEqual(244);
    expect(restArc[i * 3 + 2]).toBeLessThanOrEqual(239);
  }
  expect(litRestArcBins).toBeGreaterThan(0);
  expect(litRestArcBins).toBeLessThanOrEqual(10);
  expect(restArc[0]).toBeCloseTo(restArc[63 * 3], 5);
  expect(restArc[31 * 3] + restArc[32 * 3]).toBe(0);
  const flank = 5;
  expect(Math.max(a[flank * 3], a[flank * 3 + 1], a[flank * 3 + 2])).toBeGreaterThan(20);
  expect(a[flank * 3]).not.toBeCloseTo(a[flank * 3 + 2], 0);

  // Profile rows (2.5 px glow across +-2.5 px keeps last row < 2% of peak) and unpremultiplied texture encoding.
  expect(LIGHT_GLOW_PX).toBe(2.5);
  expect(profileRows(1)).toBe(11);
  expect(profileRows(2)).toBe(21);
  const profile = buildProfile(2);
  expect(profile).toHaveLength(21);
  expect(profile[10]).toBeCloseTo(1, 5);
  expect(profile[5]).toBeGreaterThan(0.2);
  expect(profile[0]).toBeLessThan(0.02);

  // Rest highlight uses the white taper in #f7f4ef at peak level 1.0: symmetric, no channel exceeding #f7f4ef,
  // zero at both ends, with glow rows and no white-clamping or hue shift.
  const restLight = new Float32Array(ORB_BINS * 3);
  fillRestLight(restLight, ORB_BINS);
  for (let i = 0; i < ORB_BINS; i++) {
    expect(restLight[i * 3]).toBeLessThanOrEqual(247);
    expect(restLight[i * 3 + 1]).toBeLessThanOrEqual(244);
    expect(restLight[i * 3 + 2]).toBeLessThanOrEqual(239);
  }
  for (let i = 0; i < ORB_BINS / 2; i++) {
    const mirror = ORB_BINS - 1 - i;
    expect(restLight[i * 3]).toBeCloseTo(restLight[mirror * 3], 5);
    expect(restLight[i * 3 + 1]).toBeCloseTo(restLight[mirror * 3 + 1], 5);
    expect(restLight[i * 3 + 2]).toBeCloseTo(restLight[mirror * 3 + 2], 5);
  }
  const restRgba = new Uint8ClampedArray(ORB_BINS * 21 * 4);
  fillLightTexture(restLight, profile, ORB_BINS, 21, restRgba);
  const restMid = (10 * ORB_BINS + ORB_BINS / 2) * 4;
  const restLeftEnd = (10 * ORB_BINS + 0) * 4;
  const restRightEnd = (10 * ORB_BINS + ORB_BINS - 1) * 4;
  const restGlow = (5 * ORB_BINS + ORB_BINS / 2) * 4;
  // Unpremultiplied encoding sets alpha = max channel (247 at core centre) and scales RGB by 255 / alpha;
  // premultiplied (composited) RGB at the core centre is exact #f7f4ef (247, 244, 239) and never exceeds it anywhere.
  expect([restRgba[restMid], restRgba[restMid + 1], restRgba[restMid + 2], restRgba[restMid + 3]]).toEqual([255, 252, 247, 247]);
  expect([
    Math.round((restRgba[restMid] * restRgba[restMid + 3]) / 255),
    Math.round((restRgba[restMid + 1] * restRgba[restMid + 3]) / 255),
    Math.round((restRgba[restMid + 2] * restRgba[restMid + 3]) / 255)
  ]).toEqual([247, 244, 239]);
  for (let k = 0; k < restRgba.length; k += 4) {
    const a = restRgba[k + 3];
    expect(a).toBeLessThanOrEqual(247);
    if (a > 0) {
      expect([restRgba[k], restRgba[k + 1], restRgba[k + 2]]).toEqual([255, 252, 247]);
      expect(Math.round((restRgba[k] * a) / 255)).toBeLessThanOrEqual(247);
      expect(Math.round((restRgba[k + 1] * a) / 255)).toBeLessThanOrEqual(244);
      expect(Math.round((restRgba[k + 2] * a) / 255)).toBeLessThanOrEqual(239);
    }
  }
  expect([restRgba[restLeftEnd], restRgba[restLeftEnd + 1], restRgba[restLeftEnd + 2], restRgba[restLeftEnd + 3]]).toEqual([0, 0, 0, 0]);
  expect([restRgba[restRightEnd], restRgba[restRightEnd + 1], restRgba[restRightEnd + 2], restRgba[restRightEnd + 3]]).toEqual([0, 0, 0, 0]);
  expect(restRgba[restGlow + 3]).toBeGreaterThan(0);
  expect(restRgba[restGlow + 3]).toBeLessThan(247);
  expect(restRgba[restGlow]).toBeGreaterThan(restRgba[restGlow + 1]);
  expect(restRgba[restGlow + 1]).toBeGreaterThan(restRgba[restGlow + 2]);

  const rgba = new Uint8ClampedArray(ORB_BINS * 21 * 4);
  fillLightTexture(a, profile, ORB_BINS, 21, rgba);
  const centerTop = (10 * ORB_BINS + 0) * 4;
  expect([rgba[centerTop], rgba[centerTop + 1], rgba[centerTop + 2], rgba[centerTop + 3]]).toEqual([255, 255, 255, 255]);
  // A semi-transparent glow row unpremultiplies its brightest channel to 255.
  const glowFlank = (5 * ORB_BINS + flank) * 4;
  expect(rgba[glowFlank + 3]).toBeGreaterThan(0);
  expect(rgba[glowFlank + 3]).toBeLessThan(255);
  expect(Math.max(rgba[glowFlank], rgba[glowFlank + 1], rgba[glowFlank + 2])).toBe(255);

  // Pill track mapping and 51 | 26 | 102 | 26 | 51 bin partitioning align with segment boundaries.
  expect(PILL_HALF_STRAIGHT_BINS * 2 + PILL_END_BINS * 2 + PILL_BOTTOM_STRAIGHT_BINS).toBe(PILL_BINS);
  expect(mapPillPosition(0)).toBeCloseTo(0, 9);
  expect(mapPillPosition(0.5)).toBeCloseTo(0.5, 9);
  const perimeter = 2 * (284 + 23 * Math.PI);
  expect(mapPillPosition(0.15)).toBeCloseTo(142 / perimeter, 9);
  expect(mapPillPosition(0.35)).toBeCloseTo((142 + 23 * Math.PI) / perimeter, 9);
  expect(Math.round(mapPillPosition(0.15) * PILL_BINS)).toBe(PILL_HALF_STRAIGHT_BINS);
  expect(Math.round(mapPillPosition(0.35) * PILL_BINS)).toBe(PILL_HALF_STRAIGHT_BINS + PILL_END_BINS);

  // Stadium mapping is uniform at sigma = 0, equals mapPillPosition at sigma = 1, and blends smoothly in between.
  for (const pos of [0, 0.075, 0.15, 0.25, 0.35, 0.5, 0.65, 0.85]) {
    expect(mapStadiumPosition(pos, 0)).toBeCloseTo(pos, 9);
    expect(mapStadiumPosition(pos, 1)).toBeCloseTo(mapPillPosition(pos), 9);
    const mid = mapStadiumPosition(pos, 0.5);
    expect(mid).toBeGreaterThanOrEqual(0);
    expect(mid).toBeLessThan(1);
  }
  const orbBuf = new Float32Array(PILL_BINS * 3);
  const sigma0Buf = new Float32Array(PILL_BINS * 3);
  const pillBuf = new Float32Array(PILL_BINS * 3);
  const sigma1Buf = new Float32Array(PILL_BINS * 3);
  const sigmaMidBuf = new Float32Array(PILL_BINS * 3);
  const samplePhase: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
  evalCyclePhase(0.725, samplePhase);
  addHighlights(orbBuf, PILL_BINS, samplePhase, tonePair, 'orb');
  addHighlights(sigma0Buf, PILL_BINS, samplePhase, tonePair, 0);
  addHighlights(pillBuf, PILL_BINS, samplePhase, tonePair, 'pill');
  addHighlights(sigma1Buf, PILL_BINS, samplePhase, tonePair, 1);
  addHighlights(sigmaMidBuf, PILL_BINS, samplePhase, tonePair, 0.5);
  expect(Array.from(sigma0Buf)).toEqual(Array.from(orbBuf));
  expect(Array.from(sigma1Buf)).toEqual(Array.from(pillBuf));
  expect(Array.from(sigmaMidBuf)).not.toEqual(Array.from(orbBuf));
  expect(Array.from(sigmaMidBuf)).not.toEqual(Array.from(pillBuf));
});

test('shell-motion size model tracks CSS legs, reversing shortening, idle gather delay and snap', () => {
  const model = createShellSizeModel('resting', 'active');
  const size = { width: 0, height: 0 };

  // Outward leg: 44x44 -> 332x48 over MORPH_OUTWARD_MS (200 ms) ease-out for both axes.
  model.update('outward', 'active', 0, false);
  expect(model.sample(0, size)).toEqual({ width: ORB_DIAMETER_PX, height: ORB_DIAMETER_PX });
  model.sample(100, size);
  expect(size.width).toBeCloseTo(ORB_DIAMETER_PX + (PILL_VIEW_WIDTH_PX - ORB_DIAMETER_PX) * easeOut(0.5), 6);
  expect(size.height).toBeCloseTo(ORB_DIAMETER_PX + (PILL_VIEW_HEIGHT_PX - ORB_DIAMETER_PX) * easeOut(0.5), 6);
  expect(size.width).toBeGreaterThanOrEqual(size.height);
  model.sample(MORPH_OUTWARD_MS - 16, size);
  expect(size.width).toBeLessThan(PILL_VIEW_WIDTH_PX);
  expect(model.sample(MORPH_OUTWARD_MS, size)).toEqual({ width: PILL_VIEW_WIDTH_PX, height: PILL_VIEW_HEIGHT_PX });

  // Landed keeps 332x48 without restarting; returning leg takes MORPH_RETURN_MS (320 ms) with ease-out width and ease-in-out height.
  model.update('landed', 'active', 200, false);
  expect(model.sample(250, size)).toEqual({ width: PILL_VIEW_WIDTH_PX, height: PILL_VIEW_HEIGHT_PX });
  model.update('returning', 'active', 400, false);
  expect(model.sample(400, size)).toEqual({ width: PILL_VIEW_WIDTH_PX, height: PILL_VIEW_HEIGHT_PX });
  model.sample(560, size);
  expect(size.width).toBeCloseTo(PILL_VIEW_WIDTH_PX - (PILL_VIEW_WIDTH_PX - ORB_DIAMETER_PX) * easeOut(0.5), 6);
  expect(size.height).toBeCloseTo(PILL_VIEW_HEIGHT_PX - (PILL_VIEW_HEIGHT_PX - ORB_DIAMETER_PX) * easeInOut(0.5), 6);
  expect(size.width).toBeGreaterThanOrEqual(size.height);
  model.sample(400 + MORPH_RETURN_MS - 16, size);
  expect(size.width).toBeGreaterThan(ORB_DIAMETER_PX);
  expect(model.sample(400 + MORPH_RETURN_MS, size)).toEqual({ width: ORB_DIAMETER_PX, height: ORB_DIAMETER_PX });

  // Reversal at +100 ms mid-outward (200 ms) into returning (320 ms) stays continuous and ends at 100 + 320 * easeOut(100 / 200).
  model.update('resting', 'active', 1000, true);
  model.update('outward', 'active', 1000, false);
  const pOut100 = easeOut(100 / MORPH_OUTWARD_MS);
  const shortenedReturn = MORPH_RETURN_MS * pOut100;
  model.sample(1100, size);
  const wAt100 = size.width;
  const hAt100 = size.height;
  model.update('returning', 'active', 1100, false);
  model.sample(1100, size);
  expect(size.width).toBeCloseTo(wAt100, 6);
  expect(size.height).toBeCloseTo(hAt100, 6);
  model.sample(1100 + shortenedReturn - 16, size);
  expect(size.width).toBeGreaterThan(ORB_DIAMETER_PX);
  expect(model.sample(1100 + shortenedReturn, size)).toEqual({ width: ORB_DIAMETER_PX, height: ORB_DIAMETER_PX });

  // Reversal at +160 ms mid-return (320 ms) back into outward (200 ms) stays continuous and shortens each axis against 200 ms.
  model.update('landed', 'active', 1500, true);
  model.update('returning', 'active', 1500, false);
  const pRetW = easeOut(160 / MORPH_RETURN_MS);
  const pRetH = easeInOut(160 / MORPH_RETURN_MS);
  const shortenedOutW = MORPH_OUTWARD_MS * pRetW;
  const shortenedOutH = MORPH_OUTWARD_MS * pRetH;
  model.sample(1660, size);
  const wAtRetMid = size.width;
  const hAtRetMid = size.height;
  model.update('outward', 'active', 1660, false);
  model.sample(1660, size);
  expect(size.width).toBeCloseTo(wAtRetMid, 6);
  expect(size.height).toBeCloseTo(hAtRetMid, 6);
  model.sample(1660 + shortenedOutH - 16, size);
  expect(size.height).toBeLessThan(PILL_VIEW_HEIGHT_PX);
  model.sample(1660 + shortenedOutH, size);
  expect(size.height).toBe(PILL_VIEW_HEIGHT_PX);
  expect(size.width).toBeLessThan(PILL_VIEW_WIDTH_PX);
  model.sample(1660 + shortenedOutW - 16, size);
  expect(size.width).toBeLessThan(PILL_VIEW_WIDTH_PX);
  expect(model.sample(1660 + shortenedOutW, size)).toEqual({ width: PILL_VIEW_WIDTH_PX, height: PILL_VIEW_HEIGHT_PX });

  // Idle resting holds 44 px through ORB_GATHER_MS (240 ms), then shrinks to 33 px over ORB_RISE_MS (180 ms) on ease.
  model.update('resting', 'active', 2000, true);
  model.update('resting', 'idle', 2000, false);
  expect(model.sample(2000, size)).toEqual({ width: ORB_DIAMETER_PX, height: ORB_DIAMETER_PX });
  expect(model.sample(2000 + ORB_GATHER_MS, size)).toEqual({ width: ORB_DIAMETER_PX, height: ORB_DIAMETER_PX });
  model.sample(2000 + ORB_GATHER_MS + ORB_RISE_MS / 2, size);
  const expectedMidIdle = ORB_DIAMETER_PX + (IDLE_ORB_DIAMETER_PX - ORB_DIAMETER_PX) * ease(0.5);
  expect(size.width).toBeCloseTo(expectedMidIdle, 6);
  expect(size.height).toBeCloseTo(expectedMidIdle, 6);
  expect(model.sample(2000 + ORB_GATHER_MS + ORB_RISE_MS, size)).toEqual({
    width: IDLE_ORB_DIAMETER_PX,
    height: IDLE_ORB_DIAMETER_PX
  });

  // Positive delay is preserved on reversal back to idle mid-rise.
  model.update('resting', 'active', 3000, false);
  const riseMid = ease(90 / ORB_RISE_MS);
  model.sample(3090, size);
  const wAtRiseMid = size.width;
  model.update('resting', 'idle', 3090, false);
  model.sample(3090 + ORB_GATHER_MS, size);
  expect(size.width).toBeCloseTo(wAtRiseMid, 6);
  model.sample(3090 + ORB_GATHER_MS + ORB_RISE_MS * riseMid - 16, size);
  expect(size.width).toBeGreaterThan(IDLE_ORB_DIAMETER_PX);
  expect(model.sample(3090 + ORB_GATHER_MS + ORB_RISE_MS * riseMid, size)).toEqual({
    width: IDLE_ORB_DIAMETER_PX,
    height: IDLE_ORB_DIAMETER_PX
  });

  // Snap settles an active transition immediately.
  model.update('outward', 'active', 4000, false);
  model.sample(4080, size);
  expect(size.width).toBeLessThan(PILL_VIEW_WIDTH_PX);
  model.update('outward', 'active', 4080, true);
  expect(model.sample(4080, size)).toEqual({ width: PILL_VIEW_WIDTH_PX, height: PILL_VIEW_HEIGHT_PX });
});

function installDetailedCanvas2D(win: Window) {
  const created: HTMLCanvasElement[] = [];
  const lastImageData = new Map<HTMLCanvasElement, Uint8ClampedArray>();
  const textureSizes = new Map<HTMLCanvasElement, { width: number; height: number }>();
  const fillRects = new Map<HTMLCanvasElement, { fillStyle: string; op: string; width: number; height: number }[]>();
  const drawImages = new Map<
    HTMLCanvasElement,
    {
      source: HTMLCanvasElement;
      dx: number | undefined;
      dy: number | undefined;
      dw: number | undefined;
      dh: number | undefined;
      alpha: number;
      e: number;
      f: number;
    }[]
  >();
  const contexts = new Map<HTMLCanvasElement, Record<string, unknown>>();
  const proto = win.HTMLCanvasElement.prototype as unknown as { getContext: (kind: string) => unknown };
  const original = proto.getContext;
  proto.getContext = function (this: HTMLCanvasElement, kind: string) {
    if (kind !== '2d') return null;
    let ctx = contexts.get(this);
    if (!ctx) {
      created.push(this);
      fillRects.set(this, []);
      drawImages.set(this, []);
      let tx = 0;
      let ty = 0;
      const state: Record<string, unknown> = {
        canvas: this,
        globalAlpha: 1,
        globalCompositeOperation: 'source-over',
        fillStyle: '#000000',
        setTransform(_a: number, _b: number, _c: number, _d: number, e: number, f: number) {
          tx = e;
          ty = f;
        },
        clearRect() {},
        createImageData(w: number, h: number) {
          return { width: w, height: h, data: new Uint8ClampedArray(w * h * 4) };
        },
        putImageData: (image: { width: number; height: number; data: Uint8ClampedArray }) => {
          textureSizes.set(this, { width: image.width, height: image.height });
          lastImageData.set(this, image.data.slice());
        },
        drawImage: (
          source: HTMLCanvasElement,
          _a?: number,
          _b?: number,
          _c?: number,
          _d?: number,
          dx?: number,
          dy?: number,
          dw?: number,
          dh?: number
        ) => {
          drawImages.get(this)!.push({ source, dx, dy, dw, dh, alpha: Number(state.globalAlpha), e: tx, f: ty });
        },
        fillRect: (_x: number, _y: number, width: number, height: number) => {
          fillRects.get(this)!.push({
            fillStyle: String(state.fillStyle),
            op: String(state.globalCompositeOperation),
            width,
            height
          });
        }
      };
      ctx = state;
      contexts.set(this, ctx);
    }
    return ctx;
  };
  return {
    created,
    lastImageData,
    textureSizes,
    fillRects,
    drawImages,
    restore() {
      proto.getContext = original;
    }
  };
}

test('OrbLight sizes backing and texture stores at DPR 1 and 2, crossfades poses, and paints warning base with one style read', async () => {
  const h = await clientHarness(`<script>
    import OrbLight from '${sourcePath('src/lib/ui/overlay/OrbLight.svelte')}';
    let { initial } = $props();
    let props = $state(initial);
    export function update(patch) { Object.assign(props, patch); }
  </script><OrbLight {...props} />`);
  const canvas2d = installDetailedCanvas2D(h.window);
  let baseStyleReads = 0;
  const origGetComputedStyle = globalThis.getComputedStyle;
  h.install('getComputedStyle', (el: Element) => {
    if (el.classList?.contains('warning-base')) baseStyleReads++;
    const style = origGetComputedStyle(el);
    return el.classList?.contains('warning-base') ? { ...style, color: 'rgb(77, 27, 30)' } : style;
  });

  const expectedCrossfadeTexture = (
    hex: string,
    cycleClockSeconds: number,
    spinClockSeconds: number,
    haloWeight: number,
    dpr: number
  ) => {
    const light = new Float32Array(ORB_BINS * 3);
    const phase: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
    const tonePair = pair(hex, [[0, 0, 0], [0, 0, 0]]);
    if (haloWeight > 0) {
      evalCyclePhase(cycleClockSeconds, phase);
      addHighlights(light, ORB_BINS, phase, tonePair, 'orb', haloWeight);
    }
    if (haloWeight < 1) {
      evalSpinPhase(spinClockSeconds, phase);
      addHighlights(light, ORB_BINS, phase, tonePair, 'orb', 1 - haloWeight);
    }
    const profile = buildProfile(dpr);
    const out = new Uint8ClampedArray(ORB_BINS * profile.length * 4);
    fillLightTexture(light, profile, ORB_BINS, profile.length, out);
    return out;
  };
  const expectedOrbTexture = (hex: string, clockSeconds: number, dpr: number) =>
    expectedCrossfadeTexture(hex, clockSeconds, 0, 1, dpr);
  const expectedRestTexture = (dpr: number) => {
    const light = new Float32Array(ORB_BINS * 3);
    fillRestLight(light, ORB_BINS);
    const profile = buildProfile(dpr);
    const out = new Uint8ClampedArray(ORB_BINS * profile.length * 4);
    fillLightTexture(light, profile, ORB_BINS, profile.length, out);
    return out;
  };
  const expectedRestArcTexture = (dpr: number, weight = 1) => {
    const light = new Float32Array(ORB_BINS * 3);
    addRestArc(light, ORB_BINS, weight);
    const profile = buildProfile(dpr);
    const out = new Uint8ClampedArray(ORB_BINS * profile.length * 4);
    fillLightTexture(light, profile, ORB_BINS, profile.length, out);
    return out;
  };
  const expectedSplitTexture = (hex: string, clockSeconds: number, anchor: number, spread: number, dpr: number) => {
    const light = new Float32Array(ORB_BINS * 3);
    const phase: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
    const tonePair = pair(hex, [[0, 0, 0], [0, 0, 0]]);
    addRestArc(light, ORB_BINS, 1 - spread);
    evalCyclePhase(clockSeconds, phase);
    gatherPhase(phase, cycleLaps(clockSeconds), anchor, spread, phase);
    addHighlights(light, ORB_BINS, phase, tonePair, 'orb', spread, 0.5 * spread);
    const profile = buildProfile(dpr);
    const out = new Uint8ClampedArray(ORB_BINS * profile.length * 4);
    fillLightTexture(light, profile, ORB_BINS, profile.length, out);
    return out;
  };

  try {
    Object.defineProperty(h.window, 'devicePixelRatio', { configurable: true, value: 1 });
    const comp = h.mount({
      initial: {
        class: 'echo-threaded-ring',
        tone: 'idle',
        pose: 'rest',
        colors: Array(6).fill(REST_LINE_COLOR),
        animationSpeed: 1,
        transitionMs: 300,
        eligible: true,
        reducedMotion: false,
        warning: false
      }
    }) as { update(patch: object): void };

    // Idle paints the tapered rest highlight once from the shared texture and schedules zero frames.
    const lightAt1x = h.target.querySelector<HTMLCanvasElement>('.echo-threaded-ring')!;
    expect(lightAt1x.width).toBe(68);
    expect(lightAt1x.height).toBe(68);
    expect(h.frames.size).toBe(0);
    expect(canvas2d.fillRects.get(lightAt1x)).toEqual([]);
    const texCanvas = canvas2d.created.find((c) => canvas2d.textureSizes.has(c))!;
    expect(canvas2d.textureSizes.get(texCanvas)).toEqual({ width: ORB_BINS, height: 11 });
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(expectedRestTexture(1));
    expect(canvas2d.drawImages.get(lightAt1x)).toEqual([
      {
        source: texCanvas,
        dx: ORB_CENTER_PX - REST_LINE_WIDTH_PX / 2,
        dy: ORB_CENTER_PX - PROFILE_HALF_SPAN_PX,
        dw: REST_LINE_WIDTH_PX,
        dh: PROFILE_SPAN_PX,
        alpha: 1,
        e: 0,
        f: 0
      }
    ]);

    // Switch to active at DPR 1: rest arc rises 0->1 over ORB_RISE_MS (180), then splits 0->1 over ORB_SPLIT_MS (240).
    comp.update({ tone: 'active', pose: 'halo', colors: Array(6).fill(TONE_COLOR.active), animationSpeed: 3 });
    h.flush();
    // First frame (+16 ms) lifts off centre immediately.
    canvas2d.drawImages.get(lightAt1x)!.length = 0;
    h.frame(16);
    expect(h.frames.size).toBe(1);
    const slicesAt16 = canvas2d.drawImages.get(lightAt1x)!;
    expect(slicesAt16.length).toBeGreaterThan(0);
    expect(slicesAt16.length).toBeLessThanOrEqual(10);
    expect(slicesAt16.every((d) => d.dw !== REST_LINE_WIDTH_PX && d.f < ORB_CENTER_PX && d.f > ORB_CENTER_PX - ORB_RADIUS_PX)).toBe(true);

    // At +90 ms every lit slice sits between y 34 and 13 (x dpr) and the rest strip is not drawn.
    canvas2d.drawImages.get(lightAt1x)!.length = 0;
    h.frame(90);
    expect(canvas2d.textureSizes.get(texCanvas)).toEqual({ width: 64, height: 11 });
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(expectedRestArcTexture(1));
    const slicesAt90 = canvas2d.drawImages.get(lightAt1x)!;
    expect(slicesAt90.length).toBeGreaterThan(0);
    expect(slicesAt90.every((d) => d.dw !== REST_LINE_WIDTH_PX && d.f < ORB_CENTER_PX && d.f > ORB_CENTER_PX - ORB_RADIUS_PX)).toBe(true);

    // At +180 ms the slices lie on r = 21 about (34, 34).
    canvas2d.drawImages.get(lightAt1x)!.length = 0;
    h.frame(180);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(expectedRestArcTexture(1));
    const slicesAt180 = canvas2d.drawImages.get(lightAt1x)!;
    expect(slicesAt180.length).toBeGreaterThan(0);
    expect(
      slicesAt180.every((d) => d.e === ORB_CENTER_PX && d.f === ORB_CENTER_PX && d.dy === -(ORB_RADIUS_PX + PROFILE_HALF_SPAN_PX))
    ).toBe(true);
    expect([ORB_CENTER_PX, ORB_RADIUS_PX, -(ORB_RADIUS_PX + PROFILE_HALF_SPAN_PX)]).toEqual([34, 21, -23.5]);

    // At +300 ms (120 ms into split -> smoothstep(0.5) = 0.5) the texture equals a composition from the pure functions.
    h.frame(300);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(
      expectedSplitTexture(TONE_COLOR.active, CYCLE_ENTRY_S + (300 - 16) / 1000, 0, 0.5, 1)
    );

    // At +436 ms (past 180 + 240 = 420 ms) the texture equals the plain cycle.
    canvas2d.drawImages.get(lightAt1x)!.length = 0;
    h.frame(436);
    expect(h.frames.size).toBe(1);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(
      expectedOrbTexture(TONE_COLOR.active, CYCLE_ENTRY_S + (436 - 16) / 1000, 1)
    );
    const slicesAt436 = canvas2d.drawImages.get(lightAt1x)!;
    expect(slicesAt436.length).toBeGreaterThan(0);
    expect(
      slicesAt436.every((d) => d.e === ORB_CENTER_PX && d.f === ORB_CENTER_PX && d.dy === -(ORB_RADIUS_PX + PROFILE_HALF_SPAN_PX))
    ).toBe(true);

    // DPR 2 -> backing 136x136, texture 64x21.
    Object.defineProperty(h.window, 'devicePixelRatio', { configurable: true, value: 2 });
    h.frame(452);
    expect(lightAt1x.width).toBe(136);
    expect(lightAt1x.height).toBe(136);
    expect(canvas2d.textureSizes.get(texCanvas)).toEqual({ width: 64, height: 21 });

    // Warning mounts base canvas matching 136x136, reads computed color once across 10 frames, fills source-in,
    // and keeps the integrated clock moving from where it was instead of resetting to 0.
    const textureAt452 = canvas2d.lastImageData.get(texCanvas)!.slice();
    comp.update({ tone: 'warning', warning: true, colors: Array(6).fill(TONE_COLOR.warning) });
    h.flush();
    for (let t = 468; t <= 628; t += 16) h.frame(t);
    const baseCanvas = h.target.querySelector<HTMLCanvasElement>('.warning-base')!;
    const warningLightCanvas = h.target.querySelector<HTMLCanvasElement>('.warning-light .echo-threaded-ring')!;
    expect(baseStyleReads).toBe(1);
    expect(baseCanvas.width).toBe(136);
    expect(baseCanvas.height).toBe(136);
    expect(warningLightCanvas.width).toBe(136);
    expect(warningLightCanvas.height).toBe(136);
    expect(canvas2d.drawImages.get(baseCanvas)!.at(-1)?.source).toBe(warningLightCanvas);
    expect(canvas2d.fillRects.get(baseCanvas)!.at(-1)).toEqual({
      fillStyle: 'rgb(77, 27, 30)',
      op: 'source-in',
      width: 136,
      height: 136
    });
    expect(canvas2d.lastImageData.get(texCanvas)).not.toEqual(textureAt452);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(
      expectedOrbTexture(TONE_COLOR.warning, CYCLE_ENTRY_S + (628 - 16) / 1000, 2)
    );
    // Detached pre-warning light canvas was zeroed.
    expect(lightAt1x.width).toBe(0);
    expect(lightAt1x.height).toBe(0);

    // Cycle -> spin crossfade (loading) runs over 300 ms and continues spinning without resetting.
    comp.update({ tone: 'loading', warning: false, pose: 'ring', colors: Array(6).fill(TONE_COLOR.loading), animationSpeed: 3 });
    h.flush();
    h.frame(778);
    const midCrossfade = canvas2d.lastImageData.get(texCanvas)!.slice();
    h.frame(936);
    expect(canvas2d.lastImageData.get(texCanvas)).not.toEqual(midCrossfade);
    expect(h.frames.size).toBe(1);

    // Return to idle gathers over ORB_GATHER_MS (240) to the rest arc only, then drops over ORB_RISE_MS (180)
    // to the exact rest strip and stops scheduling frames.
    const lightAt2x = h.target.querySelector<HTMLCanvasElement>('.echo-threaded-ring')!;
    comp.update({ tone: 'idle', warning: false, pose: 'rest', colors: Array(6).fill(REST_LINE_COLOR), animationSpeed: 1 });
    h.flush();
    expect(h.frames.size).toBe(1);
    canvas2d.drawImages.get(lightAt2x)!.length = 0;
    h.frame(936 + ORB_GATHER_MS);
    expect(h.frames.size).toBe(1);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(expectedRestArcTexture(2));
    const slicesAtGatherEnd = canvas2d.drawImages.get(lightAt2x)!;
    expect(slicesAtGatherEnd.length).toBeGreaterThan(0);
    expect(
      slicesAtGatherEnd.every((d) => d.e === ORB_CENTER_PX * 2 && d.f === ORB_CENTER_PX * 2 && d.dy === -(ORB_RADIUS_PX + PROFILE_HALF_SPAN_PX))
    ).toBe(true);

    canvas2d.drawImages.get(lightAt2x)!.length = 0;
    h.frame(936 + ORB_GATHER_MS + 90);
    expect(h.frames.size).toBe(1);
    const midDropSlices = canvas2d.drawImages.get(lightAt2x)!;
    expect(midDropSlices.length).toBeGreaterThan(0);
    expect(
      midDropSlices.every((d) => d.dw !== REST_LINE_WIDTH_PX && d.f < ORB_CENTER_PX * 2 && d.f > (ORB_CENTER_PX - ORB_RADIUS_PX) * 2)
    ).toBe(true);

    canvas2d.drawImages.get(lightAt2x)!.length = 0;
    h.frame(936 + ORB_GATHER_MS + ORB_RISE_MS + 16);
    expect(h.frames.size).toBe(0);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(expectedRestTexture(2));
    expect(canvas2d.drawImages.get(lightAt2x)).toEqual([
      {
        source: texCanvas,
        dx: ORB_CENTER_PX - REST_LINE_WIDTH_PX / 2,
        dy: ORB_CENTER_PX - PROFILE_HALF_SPAN_PX,
        dw: REST_LINE_WIDTH_PX,
        dh: PROFILE_SPAN_PX,
        alpha: 1,
        e: 0,
        f: 0
      }
    ]);

    // Reversal at +90 ms mid-rise continues from current height with no jump (top slice moves <= one frame's step).
    const revStart = 936 + ORB_GATHER_MS + ORB_RISE_MS + 16; // 1372
    comp.update({ tone: 'active', pose: 'halo', colors: Array(6).fill(TONE_COLOR.active), animationSpeed: 3 });
    h.flush();
    canvas2d.drawImages.get(lightAt2x)!.length = 0;
    h.frame(revStart + 74);
    const topYBefore = Math.min(...canvas2d.drawImages.get(lightAt2x)!.map((d) => d.f));
    canvas2d.drawImages.get(lightAt2x)!.length = 0;
    h.frame(revStart + 90);
    const topYAt90 = Math.min(...canvas2d.drawImages.get(lightAt2x)!.map((d) => d.f));
    const oneFrameStep = Math.abs(topYAt90 - topYBefore);
    expect(oneFrameStep).toBeGreaterThan(0);
    comp.update({ tone: 'idle', pose: 'rest', colors: Array(6).fill(REST_LINE_COLOR), animationSpeed: 1 });
    h.flush();
    canvas2d.drawImages.get(lightAt2x)!.length = 0;
    h.frame(revStart + 106);
    const topYAfterRev = Math.min(...canvas2d.drawImages.get(lightAt2x)!.map((d) => d.f));
    expect(topYAfterRev).toBeGreaterThan(topYAt90);
    expect(Math.abs(topYAfterRev - topYAt90)).toBeLessThanOrEqual(oneFrameStep);
    // Settle drop back to rest.
    h.frame(revStart + 300);
    expect(h.frames.size).toBe(0);

    // Hidden mid-rise jumps immediately to the end state with zero frames.
    const hideStart = revStart + 300; // 1672
    comp.update({ tone: 'active', pose: 'halo', colors: Array(6).fill(TONE_COLOR.active), animationSpeed: 3 });
    h.flush();
    h.frame(hideStart + 90);
    expect(h.frames.size).toBe(1);
    canvas2d.drawImages.get(lightAt2x)!.length = 0;
    comp.update({ eligible: false });
    h.flush();
    expect(h.frames.size).toBe(0);
    const hiddenEndSlices = canvas2d.drawImages.get(lightAt2x)!;
    expect(hiddenEndSlices.length).toBeGreaterThan(0);
    expect(
      hiddenEndSlices.every((d) => d.e === ORB_CENTER_PX * 2 && d.f === ORB_CENTER_PX * 2 && d.dy === -(ORB_RADIUS_PX + PROFILE_HALF_SPAN_PX))
    ).toBe(true);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(expectedOrbTexture(TONE_COLOR.active, CYCLE_ENTRY_S, 2));

    // Reduced motion paints end states once with zero frames for both active and idle.
    comp.update({ eligible: true, reducedMotion: true, tone: 'idle', pose: 'rest', colors: Array(6).fill(REST_LINE_COLOR), animationSpeed: 1 });
    h.flush();
    expect(h.frames.size).toBe(0);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(expectedRestTexture(2));
    canvas2d.drawImages.get(lightAt2x)!.length = 0;
    comp.update({ tone: 'active', pose: 'halo', colors: Array(6).fill(TONE_COLOR.active), animationSpeed: 3 });
    h.flush();
    expect(h.frames.size).toBe(0);
    expect(canvas2d.drawImages.get(lightAt2x)!.length).toBeGreaterThan(0);
    const stillLight = new Float32Array(ORB_BINS * 3);
    addHighlights(stillLight, ORB_BINS, STILL_PHASE, pair(TONE_COLOR.active, [[0, 0, 0], [0, 0, 0]]), 'orb', 1);
    const stillExpected = new Uint8ClampedArray(ORB_BINS * 21 * 4);
    fillLightTexture(stillLight, buildProfile(2), ORB_BINS, 21, stillExpected);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(stillExpected);
    comp.update({ tone: 'idle', pose: 'rest', colors: Array(6).fill(REST_LINE_COLOR), animationSpeed: 1 });
    h.flush();
    expect(h.frames.size).toBe(0);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(expectedRestTexture(2));

    // Re-enter active with motion allowed, settle past 420 ms, then advance 3 s at DPR 2: centre stays fixed
    // at (34 * 2, 34 * 2) with no drift, and active -> success (halo -> halo) restarts the cycle at CYCLE_ENTRY_S.
    comp.update({ reducedMotion: false, tone: 'active', pose: 'halo', colors: Array(6).fill(TONE_COLOR.active), animationSpeed: 3 });
    h.flush();
    const reenterStart = hideStart + 90; // 1762
    h.frame(reenterStart + 436); // first tick after idle stop -> orbClock unchanged, settled at live
    canvas2d.drawImages.get(lightAt2x)!.length = 0;
    h.frame(reenterStart + 3436);
    const slicesAt3s = canvas2d.drawImages.get(lightAt2x)!;
    expect(slicesAt3s.length).toBeGreaterThan(0);
    expect(slicesAt3s.every((d) => d.e === 34 * 2 && d.f === 34 * 2 && d.dy === -(21 + 2.5))).toBe(true);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(expectedOrbTexture(TONE_COLOR.active, CYCLE_ENTRY_S + 3, 2));

    comp.update({ tone: 'success', colors: Array(6).fill(TONE_COLOR.success), animationSpeed: 3 });
    h.flush();
    h.frame(reenterStart + 3452);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(expectedOrbTexture(TONE_COLOR.success, CYCLE_ENTRY_S + 0.016, 2));

    // loading -> success restarts the incoming halo cycle at CYCLE_ENTRY_S while keeping the
    // outgoing spin on the uninterrupted orb clock during the 300 ms ring -> halo crossfade.
    comp.update({ tone: 'loading', pose: 'ring', colors: Array(6).fill(TONE_COLOR.loading), animationSpeed: 3 });
    h.flush();
    h.frame(reenterStart + 3752);
    h.frame(reenterStart + 4752);
    const spinClockAtLoading =
      (936 - 16) / 1000 +
      (1372 - 936) / 3000 +
      (revStart + 90 - (revStart + 74)) / 1000 +
      (revStart + 300 - (revStart + 90)) / 3000 +
      (4752 - 436) / 1000;
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(
      expectedCrossfadeTexture(TONE_COLOR.loading, 0, spinClockAtLoading, 0, 2)
    );

    comp.update({ tone: 'success', pose: 'halo', colors: Array(6).fill(TONE_COLOR.success), animationSpeed: 3 });
    h.flush();
    h.frame(reenterStart + 4812);
    const easedAt60 = 1 - Math.pow(1 - 60 / 300, 3);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(
      expectedCrossfadeTexture(TONE_COLOR.success, CYCLE_ENTRY_S + 0.06, spinClockAtLoading + 0.06, easedAt60, 2)
    );
    h.frame(reenterStart + 5052);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(expectedOrbTexture(TONE_COLOR.success, CYCLE_ENTRY_S + 0.3, 2));

    // Mid-gather reversal (success -> idle -> active at +120 ms) ignores restartsOrbCycle while 0 < spread < 1
    // and keeps the gather anchor fixed so the texture continues without a jump.
    const gatherRevStart = reenterStart + 5052;
    const gatherClockAtStart = CYCLE_ENTRY_S + 0.3;
    const gatherAnchor = Math.ceil(cycleLaps(gatherClockAtStart));
    comp.update({ tone: 'idle', pose: 'rest', colors: Array(6).fill(REST_LINE_COLOR), animationSpeed: 1 });
    h.flush();
    h.frame(gatherRevStart + ORB_GATHER_MS / 2);
    comp.update({ tone: 'active', pose: 'halo', colors: Array(6).fill(TONE_COLOR.active), animationSpeed: 3 });
    h.flush();
    h.frame(gatherRevStart + ORB_GATHER_MS / 2 + 16);
    const revSpread = 0.5 + 0.5 * (() => {
      const u = 16 / (ORB_SPLIT_MS * 0.5);
      return u * u * (3 - 2 * u);
    })();
    const revClock = gatherClockAtStart + (ORB_GATHER_MS / 2) / 3000 + 16 / 1000;
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(
      expectedSplitTexture(TONE_COLOR.active, revClock, gatherAnchor, revSpread, 2)
    );

    // A cycle that is not showing restarts even mid-split: idle -> loading, then success 60 ms into the
    // split, opens the halo cycle at CYCLE_ENTRY_S instead of continuing from a stale origin.
    const unseenStart = gatherRevStart + ORB_GATHER_MS / 2 + 16 + 300;
    h.frame(unseenStart);
    comp.update({ tone: 'idle', pose: 'rest', colors: Array(6).fill(REST_LINE_COLOR), animationSpeed: 1 });
    h.flush();
    h.frame(unseenStart + 436);
    expect(h.frames.size).toBe(0);
    comp.update({ tone: 'loading', pose: 'ring', colors: Array(6).fill(TONE_COLOR.loading), animationSpeed: 3 });
    h.flush();
    h.frame(unseenStart + 452);
    h.frame(unseenStart + 452 + ORB_RISE_MS + 60);
    comp.update({ tone: 'success', pose: 'halo', colors: Array(6).fill(TONE_COLOR.success), animationSpeed: 3 });
    h.flush();
    h.frame(unseenStart + 452 + ORB_RISE_MS + 60 + 600);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(expectedOrbTexture(TONE_COLOR.success, CYCLE_ENTRY_S + 0.6, 2));

    // AMENDMENT 1: entering success, error or copied while the pill is landed restarts the cycle at CYCLE_ENTRY_S.
    const landedStart = unseenStart + 452 + ORB_RISE_MS + 60 + 600;
    comp.update({
      tone: 'active',
      pose: 'halo',
      shell: { phase: 'landed', generation: 1 },
      colors: Array(6).fill(TONE_COLOR.active),
      animationSpeed: 3
    });
    h.flush();
    h.frame(landedStart + 1000);
    const shellTexCanvas = canvas2d.created.find((c) => canvas2d.textureSizes.get(c)?.width === PILL_BINS)!;
    expect(shellTexCanvas).toBeDefined();
    const expectedLandedPillTexture = (hex: string, clockSeconds: number) => {
      const light = new Float32Array(PILL_BINS * 3);
      const phase: LightPhase = { white: 0, color: 0, gap: 0, stretch: 1 };
      evalCyclePhase(clockSeconds, phase);
      addHighlights(light, PILL_BINS, phase, pair(hex, [[0, 0, 0], [0, 0, 0]]), 'pill');
      const profile = buildProfile(2);
      const out = new Uint8ClampedArray(PILL_BINS * profile.length * 4);
      fillLightTexture(light, profile, PILL_BINS, profile.length, out);
      return out;
    };
    let landedNow = landedStart + 1000;
    for (const restartTone of ['success', 'error', 'copied'] as const) {
      comp.update({ tone: restartTone, colors: Array(6).fill(TONE_COLOR[restartTone]), animationSpeed: 3 });
      h.flush();
      landedNow += 16;
      h.frame(landedNow);
      expect(canvas2d.lastImageData.get(shellTexCanvas)).toEqual(
        expectedLandedPillTexture(TONE_COLOR[restartTone], CYCLE_ENTRY_S + 0.016)
      );
      landedNow += 1000;
      h.frame(landedNow);
    }

    // Returning to resting releases the shell canvas backing store back to 0x0.
    comp.update({ shell: { phase: 'resting', generation: 2 } });
    h.flush();
    const shellCanvas = h.target.querySelector<HTMLCanvasElement>('.shell-light')!;
    expect([shellCanvas.width, shellCanvas.height]).toEqual([0, 0]);

    // Loading keeps spinning through an outward morph (the shell keeps the 'ring' pose).
    comp.update({
      tone: 'loading',
      pose: 'ring',
      shell: { phase: 'resting', generation: 2 },
      colors: Array(6).fill(TONE_COLOR.loading),
      animationSpeed: 3
    });
    h.flush();
    landedNow += 400;
    h.frame(landedNow);
    comp.update({ shell: { phase: 'outward', generation: 3 } });
    h.flush();
    canvas2d.drawImages.get(shellCanvas)!.length = 0;
    landedNow += 150;
    h.frame(landedNow);
    const loadingMidTex = canvas2d.lastImageData.get(shellTexCanvas)!.slice();
    landedNow += 200;
    h.frame(landedNow);
    expect(canvas2d.lastImageData.get(shellTexCanvas)).not.toEqual(loadingMidTex);

    // Leaving idle straight into outward lifts the 20 px rest arc toward the stadium's top edge.
    comp.update({
      tone: 'idle',
      pose: 'rest',
      shell: { phase: 'resting', generation: 4 },
      colors: Array(6).fill(REST_LINE_COLOR),
      animationSpeed: 1
    });
    h.flush();
    landedNow += ORB_GATHER_MS + ORB_RISE_MS + 16;
    h.frame(landedNow);
    expect(h.frames.size).toBe(0);
    comp.update({
      tone: 'copied',
      pose: 'halo',
      shell: { phase: 'outward', generation: 5 },
      colors: Array(6).fill(TONE_COLOR.copied),
      animationSpeed: 3
    });
    h.flush();
    canvas2d.drawImages.get(shellCanvas)!.length = 0;
    landedNow += 90;
    h.frame(landedNow);
    const stadiumLiftSlices = canvas2d.drawImages.get(shellCanvas)!;
    expect(stadiumLiftSlices.length).toBeGreaterThan(0);
    expect(stadiumLiftSlices.every((d) => d.f < 28 * 2 && d.f > (28 - 23) * 2)).toBe(true);

    const css = readFileSync(new URL('../src/lib/ui/overlay/overlay-shell.css', import.meta.url), 'utf8')
      .replace(/\/\*[\s\S]*?\*\//g, '');
    expect(css).toContain(`--orb-size: ${ORB_DIAMETER_PX}px;`);
    expect(css).toContain(`--orb-rise-ms: ${ORB_RISE_MS}ms;`);
    expect(css).toContain(`--orb-gather-ms: ${ORB_GATHER_MS}ms;`);
    const restingRule = css.match(/main\[data-morph-phase='resting'\]\s+\.orb-shell\s*\{([^}]*)\}/)?.[1] ?? '';
    expect(restingRule).toContain('width var(--orb-rise-ms) ease');
    expect(restingRule).toContain('height var(--orb-rise-ms) ease');
    expect(restingRule).toContain('top var(--orb-rise-ms) ease');
    const idleRestingRule = css.match(/main\[data-tone='idle'\]\[data-morph-phase='resting'\]\s+\.orb-shell\s*\{([^}]*)\}/)?.[1] ?? '';
    expect(idleRestingRule).toContain(`width: ${IDLE_ORB_DIAMETER_PX}px;`);
    expect(idleRestingRule).toContain(`height: ${IDLE_ORB_DIAMETER_PX}px;`);
    expect(idleRestingRule).toContain('--glass-fade-delay: var(--orb-gather-ms);');
    expect(idleRestingRule).toContain('width var(--orb-rise-ms) ease var(--orb-gather-ms)');
    expect(idleRestingRule).toContain('height var(--orb-rise-ms) ease var(--orb-gather-ms)');
    expect(idleRestingRule).toContain('top var(--orb-rise-ms) ease var(--orb-gather-ms)');
    const orbShellRule = css.match(/(?:^|\})\s*\.orb-shell\s*\{([^}]*)\}/)?.[1] ?? '';
    expect(orbShellRule).toContain(`width ${MORPH_OUTWARD_MS}ms ease-out`);
    expect(orbShellRule).toContain(`height ${MORPH_OUTWARD_MS}ms ease-out`);
    expect(orbShellRule).toContain(`top ${MORPH_OUTWARD_MS}ms ease-out`);
    expect(orbShellRule).toContain(`border-radius ${MORPH_OUTWARD_MS}ms ease-out`);
    expect(orbShellRule).not.toContain('overflow: hidden;');
    const clipRule = css.match(/\.shell-clip\s*\{([^}]*)\}/)?.[1];
    for (const rule of ['position: absolute', 'inset: 0', 'overflow: hidden', 'border-radius: inherit']) {
      expect(clipRule).toContain(rule);
    }
    const glowRule = css.match(/\.voice-glow\s*\{([^}]*)\}/)?.[1];
    for (const rule of ['pointer-events: none', 'width: 380px', 'height: 80px', 'transform: translate(-50%, -50%)']) {
      expect(glowRule).toContain(rule);
    }
    const outwardRule = css.match(/main\[data-morph-phase='outward'\]\s+\.orb-shell,\s*main\[data-morph-phase='landed'\]\s+\.orb-shell\s*\{([^}]*)\}/)?.[1] ?? '';
    expect(outwardRule).toContain(`width: ${PILL_VIEW_WIDTH_PX}px;`);
    expect(outwardRule).toContain(`height: ${PILL_VIEW_HEIGHT_PX}px;`);
    const returningRule = css.match(/main\[data-morph-phase='returning'\]\s+\.orb-shell\s*\{([^}]*)\}/)?.[1] ?? '';
    expect(returningRule).toContain(`width ${MORPH_RETURN_MS}ms ease-out`);
    expect(returningRule).toContain(`height ${MORPH_RETURN_MS}ms ease-in-out`);
    const outlineOutwardRule = css.match(/main\[data-morph-phase='outward'\]\s+\.outline-particles,\s*main\[data-morph-phase='landed'\]\s+\.outline-particles\s*\{([^}]*)\}/)?.[1] ?? '';
    expect(outlineOutwardRule).toContain(`opacity ${MORPH_OUTWARD_MS / 2}ms linear ${MORPH_OUTWARD_MS / 2}ms`);
    const previewPillRule = css.match(/(?:^|\})\s*\.preview-pill\s*\{([^}]*)\}/)?.[1] ?? '';
    expect(previewPillRule).toContain(`width: ${PILL_VIEW_WIDTH_PX}px;`);
    expect(previewPillRule).toContain(`height: ${PILL_VIEW_HEIGHT_PX}px;`);
    expect(previewPillRule).toContain('transition: opacity 200ms ease;');
    const previewPillOutwardRule = css.match(/main\[data-morph-phase='outward'\]\s+\.preview-pill:not\(\.fading\)\s*\{([^}]*)\}/)?.[1] ?? '';
    expect(previewPillOutwardRule).toContain(`preview-pill-enter ${MORPH_OUTWARD_MS / 2}ms ease-out ${MORPH_OUTWARD_MS / 2}ms backwards`);
    const shellLightRule = css.match(/\.overlay\s+\.orb-halo\s+\.shell-light\s*\{([^}]*)\}/)?.[1] ?? '';
    expect(shellLightRule).toContain(`width: ${SHELL_WIDTH_PX}px;`);
    expect(shellLightRule).toContain(`height: ${SHELL_HEIGHT_PX}px;`);
    expect(shellLightRule).toContain('pointer-events: none;');
    expect(css).not.toContain('--halo-opacity');
    expect(css).not.toMatch(/main\[data-tone='idle'\]\[data-morph-phase='returning'\]\s+\.orb-shell/);
    expect(css).not.toMatch(/(?:^|\})\s*\.border-light\s*\{/);
    expect(css).toMatch(/main\[data-visual-paused='true'\][^\{]*\.orb-shell[^\{]*\{[^}]*transition\s*:\s*none\s*!important/);
    expect(css).toMatch(/@media\s*\(prefers-reduced-motion:\s*reduce\)\s*\{[^}]*transition\s*:\s*none\s*!important/);

    await h.unmount();
    expect(canvas2d.created.every((c) => c.width === 0 && c.height === 0)).toBe(true);
  } finally {
    canvas2d.restore();
    await h.cleanup();
  }
});

test('release mid-rest with a landed preview spins loading from the first frames and keeps the spin into the orb', async () => {
  // Light stays in the loading colour throughout, so a texture change is a change of where light sits.
  const mountLight = async (initial: object) => {
    const h = await clientHarness(`<script>
      import OrbLight from '${sourcePath('src/lib/ui/overlay/OrbLight.svelte')}';
      let { initial } = $props();
      let props = $state(initial);
      export function update(patch) { Object.assign(props, patch); }
    </script><OrbLight {...props} />`);
    const canvas2d = installDetailedCanvas2D(h.window);
    Object.defineProperty(h.window, 'devicePixelRatio', { configurable: true, value: 1 });
    const comp = h.mount({
      initial: {
        class: 'echo-threaded-ring',
        colors: Array(6).fill(TONE_COLOR.loading),
        animationSpeed: 3,
        transitionMs: 300,
        eligible: true,
        reducedMotion: false,
        warning: false,
        ...initial
      }
    }) as { update(patch: object): void };
    // Alpha along the texture's brightest row: one value per rim bin.
    const alpha = (bins: number) => {
      const tex = canvas2d.lastImageData.get(canvas2d.created.find((c) => canvas2d.textureSizes.get(c)?.width === bins)!)!;
      const row = (tex.length / 4 / bins - 1) / 2;
      return Array.from({ length: bins }, (_, i) => tex[(row * bins + i) * 4 + 3]);
    };
    return { h, comp, alpha, close: async () => { canvas2d.restore(); await h.cleanup(); } };
  };
  const lit = (row: number[]) => row.map((a) => a > 0);
  const release = 3280;
  const returning = release + 1536;
  const end = returning + MORPH_RETURN_MS + 320;

  // Reference: an orb that spun in loading the whole time, painted on the same frame clock.
  const restingOrb = new Map<number, number[]>();
  const reference = await mountLight({ tone: 'loading', pose: 'ring', shell: { phase: 'resting', generation: 1 } });
  try {
    reference.h.frame(16);
    for (let now = 3216; now <= end; now += 16) {
      reference.h.frame(now);
      if (now > returning + MORPH_RETURN_MS && (now - returning) % 64 === 0) restingOrb.set(now, reference.alpha(ORB_BINS));
    }
  } finally {
    await reference.close();
  }
  expect(restingOrb.size).toBe(5);

  const { h, comp, alpha, close } = await mountLight({ tone: 'active', pose: 'halo', shell: { phase: 'landed', generation: 1 } });
  try {
    // Recording on a landed preview reaches the cycle's resting interval (2.9..4.8 s), where the halo holds still.
    h.frame(16);
    h.frame(3216);
    const halo = alpha(PILL_BINS);
    for (let now = 3232; now <= release; now += 16) {
      h.frame(now);
      expect(alpha(PILL_BINS)).toEqual(halo);
    }

    // Release turns the tone to loading: lit placement moves at every 64 ms until the halo's rest would end.
    comp.update({ tone: 'loading', pose: 'ring' });
    h.flush();
    let previous = lit(halo);
    let samples = 0;
    let firstTravelMs: number | undefined;
    for (let elapsed = 16; elapsed <= returning - release; elapsed += 16) {
      h.frame(release + elapsed);
      if (elapsed % 64 !== 0) continue;
      const placement = lit(alpha(PILL_BINS));
      expect(placement).not.toEqual(previous);
      // Off the halo only the fading-in spin gives light, so a bin going dark there means the spin travelled.
      if (firstTravelMs === undefined && placement.some((on, i) => !on && previous[i] && halo[i] === 0)) {
        firstTravelMs = elapsed;
      }
      previous = placement;
      samples++;
    }
    expect(samples).toBe(24);
    expect(firstTravelMs).toBeLessThanOrEqual(128);

    // The preview returns to the orb on one unbroken frame loop, and the orb shows the reference spin:
    // the same clock, with no restart or crossfade.
    comp.update({ shell: { phase: 'returning', generation: 2 } });
    h.flush();
    for (let now = returning + 16; now <= returning + MORPH_RETURN_MS; now += 16) {
      h.frame(now);
      expect(h.frames.size).toBe(1);
    }
    comp.update({ shell: { phase: 'resting', generation: 3 } });
    h.flush();
    let previousOrb: number[] = [];
    samples = 0;
    for (let now = returning + MORPH_RETURN_MS + 16; now <= end; now += 16) {
      h.frame(now);
      expect(h.frames.size).toBe(1);
      if ((now - returning) % 64 !== 0) continue;
      const orb = alpha(ORB_BINS);
      expect(orb).toEqual(restingOrb.get(now)!);
      expect(orb).not.toEqual(previousOrb);
      previousOrb = orb;
      samples++;
    }
    expect(samples).toBe(5);

    // Reduced motion keeps the loading pill lit and still, with no frame loop.
    comp.update({ reducedMotion: true, shell: { phase: 'landed', generation: 4 } });
    h.flush();
    expect(h.frames.size).toBe(0);
    const still = alpha(PILL_BINS);
    expect(still.some((a) => a > 0)).toBe(true);
    h.frame(end + 500);
    comp.update({ shell: { phase: 'landed', generation: 5 } });
    h.flush();
    expect(h.frames.size).toBe(0);
    expect(alpha(PILL_BINS)).toEqual(still);
  } finally {
    await close();
  }
});

test('restartsOrbCycle covers all 8x8 tone pairs and terminal tones run at active tempo', () => {
  const allTones: readonly StatusTone[] = ['idle', ...ACTIVE_TONES];
  expect(allTones).toHaveLength(8);
  const expectedRestart = new Set([
    'idle->active',
    'idle->handsFree',
    ...allTones.filter((t) => t !== 'success').map((t) => `${t}->success`),
    ...allTones.filter((t) => t !== 'error').map((t) => `${t}->error`),
    ...allTones.filter((t) => t !== 'copied').map((t) => `${t}->copied`)
  ]);
  for (const from of allTones) {
    for (const to of allTones) {
      expect(restartsOrbCycle(from, to)).toBe(expectedRestart.has(`${from}->${to}`));
    }
  }
  expect([TONE_SPEED.idle, TONE_SPEED.success, TONE_SPEED.error, TONE_SPEED.copied]).toEqual([1, 3, 3, 3]);
});

// Independent probe of the lab's continuous ramp, including both sides of the cyclic top seam.
function labPixel(
  light: Float32Array, x: number, y: number, r: number, half: number, energy: number, warm: boolean
) {
  const n = light.length / 3;
  const a = Math.max(0, Math.abs(x) - half);
  const span = half === 142 ? 51 : n * half / (4 * half + 2 * Math.PI * r);
  const pos = a > 0 ? span + (n / 2 - 2 * span) * Math.atan2(a, -y) / Math.PI
    : y < 0 ? Math.abs(x) * span / half : n / 2 - Math.abs(x) * span / half;
  const k = n + Math.sign(x) * pos - 0.5;
  const mix = k - Math.floor(k);
  const accent = warm ? [255, 139, 35] : [8, 185, 255];
  function bin(index: number) {
    const j = (index % n) * 3;
    const rgb = light.slice(j, j + 3);
    const peak = Math.max(...rgb);
    const color = [...rgb].map((c, i) => c * 255 / Math.max(peak, 0.01) * 0.69 + 0.31 * accent[i]);
    return [...color, 255 * Math.pow(Math.min(1, peak / 300), 0.85)];
  }
  const first = bin(Math.floor(k)), next = bin(Math.floor(k) + 1);
  const rgba = first.map((v, i) => v * (1 - mix) + next[i] * mix);
  const d = Math.round(Math.abs(Math.hypot(a, y) - r) * 24) / 24;
  const v = 0.65 * Math.sqrt(energy);
  const radius = 12 * (0.32 + 0.68 * v);
  const falloff = 0.91 * Math.exp(-Math.pow(d / (0.68 + 1.55 * v), 2)) + 0.74 * Math.exp(-1.68 * (d / radius) ** 2);
  rgba[3] *= Math.min(1, v * falloff) * Math.max(0, Math.min(1, (24 - d) / 5));
  return new Uint8ClampedArray(rgba);
}

test.each(['active', 'handsFree'] as const)('voice glow matches the lab through attack, travel, reversal and decay in %s', async tone => {
  const h = await clientHarness(`<script>
    import OrbLight from '${sourcePath('src/lib/ui/overlay/OrbLight.svelte')}';
    let { tone, colors, light } = $props();
    let glowCanvas = $state();
    let shell = $state({phase:'resting',generation:0});
    export function move(phase) { shell = { phase, generation: shell.generation + 1 }; }
  </script><canvas bind:this={glowCanvas}></canvas>
    <OrbLight {tone} {colors} {light} {shell} {glowCanvas} pose="halo" animationSpeed={3} transitionMs={0} />`);
  const ctx = installDetailedCanvas2D(h.window);
  Object.defineProperty(h.window.document, 'timeline', { configurable: true, value: {
    get currentTime() { return performance.now(); }
  } });
  let resize!: () => void;
  h.install('ResizeObserver', class {
    constructor(fn: () => void) { resize = fn; }
    observe() {}
    disconnect() {}
  });
  const original = h.window.HTMLElement.prototype.getBoundingClientRect;
  let reads = 0, level: number | null = 0.25;
  const light = { get level() { reads++; return level; } };
  try {
    const comp = h.mount({ tone, colors: [TONE_COLOR[tone]], light }) as { move(phase: string): void };
    const glow = h.target.querySelector<HTMLCanvasElement>('canvas')!;
    expect([glow.width, glow.height]).toEqual([570, 120]);
    let resizes = 0, layouts = 0;
    for (const key of ['width', 'height'] as const) {
      const dim = glow[key];
      Object.defineProperty(glow, key, { configurable: true, get: () => dim, set: () => resizes++ });
    }
    h.window.HTMLElement.prototype.getBoundingClientRect = function() { layouts++; return original.call(this); };
    const size = createShellSizeModel('resting', tone);
    let now = 0, clock = 0, energy = 0, core = 0, orb = true;
    const move = (phase: 'outward' | 'landed' | 'returning' | 'resting') => {
      comp.move(phase);
      h.flush();
      size.update(phase, tone, now, false);
      orb = phase === 'resting';
    };
    const probe = () => {
      const { width, height } = size.sample(now, { width: 0, height: 0 });
      const half = (width - height) / 2;
      const bins = orb ? 64 : 256;
      const buf = new Float32Array(3 * bins);
      const phase = { white: 0, color: 0, gap: 0, stretch: 0 };
      evalCyclePhase(clock, phase);
      addHighlights(buf, bins, phase, pair(TONE_COLOR[tone], [[0, 0, 0], [0, 0, 0]]), half / 142);
      const profile = buildProfile(h.window.devicePixelRatio || 1);
      const texture = new Uint8ClampedArray(4 * bins * profile.length);
      fillLightTexture(buf, profile, bins, profile.length, texture, 1 + core);
      const source = ctx.created.find(c => ctx.textureSizes.get(c)?.width === bins)!;
      expect(ctx.lastImageData.get(source)).toEqual(texture);
      if (level === null) return;
      const pixels = ctx.lastImageData.get(glow)!;
      let lit = 0, error = 0;
      for (const col of [0, 39, 70, 71, 72, 190, 249, 253, 267, 284, 285, 290, 302, 316, 320, 433, 497, 498, 499, 530, 569]) {
        for (let row = 0; row < 120; row += 2) {
          const x = (col + 0.5) / 1.5 - 190, y = (row + 0.5) / 1.5 - 40;
          const expected = labPixel(buf, x, y, height / 2 - 1, half, energy, tone === 'handsFree');
          if (expected[3]) lit++;
          for (let c = expected[3] ? 0 : 3; c < 4; c++) {
            error = Math.max(error, Math.abs(expected[c] - pixels[4 * (row * 570 + col) + c]));
          }
        }
      }
      expect(lit).toBeGreaterThan(0);
      expect(error).toBeLessThanOrEqual(1);
    };
    const step = (dt: number, value: number) => {
      level = value;
      const start = reads;
      now += dt;
      clock += dt / 1000;
      h.frame(now);
      expect(reads - start).toBe(1);
      expect(h.frames.size).toBe(1);
      energy = level + (energy - level) * Math.exp(-dt / (level > energy ? 20 : 30));
      const target = 0.65 * Math.sqrt(value);
      core = target + (core - target) * Math.exp(-dt / (target > core ? 20 : 30));
      probe();
    };
    h.frame(0);
    step(20, 0.25);
    step(710, 0.25);
    move('outward');
    probe();
    step(75, 0.65);
    move('returning');
    step(64, 0.65);
    move('outward');
    step(200, 1);
    move('landed');
    step(100, 1);
    step(30, 0);
    move('returning');
    step(160, 1);
    step(160, 1);
    move('resting');
    probe();
    level = null;
    Object.defineProperty(h.window, 'devicePixelRatio', { configurable: true, value: 2 });
    resize();
    core = 0;
    probe();
    expect([resizes, layouts]).toEqual([0, 0]);
    await h.unmount();
    const afterDetach = resizes;
    resize();
    expect(resizes).toBe(afterDetach);
    expect(h.frames.size).toBe(0);
  } finally {
    h.window.HTMLElement.prototype.getBoundingClientRect = original;
    ctx.restore(); await h.cleanup();
  }
});
