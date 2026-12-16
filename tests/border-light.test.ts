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
  ORB_RADIUS_PX,
  PILL_BINS,
  PILL_BOTTOM_STRAIGHT_BINS,
  PILL_END_BINS,
  PILL_HALF_STRAIGHT_BINS,
  PROFILE_HALF_SPAN_PX,
  PROFILE_SPAN_PX,
  REST_LINE_COLOR,
  REST_LINE_WIDTH_PX,
  STILL_PHASE,
  addHighlights,
  buildProfile,
  evalCyclePhase,
  evalSpinPhase,
  fillLightTexture,
  fillRestLight,
  mapPillPosition,
  pair,
  parseRgb,
  profileRows,
  type LightPhase,
  type Rgb,
  type TonePair
} from '../src/lib/ui/overlay/border-light';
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

    // Switch to active at DPR 1 -> texture is 64x11, opens at CYCLE_ENTRY_S, centred at (34, 34) with r = 21.
    comp.update({ tone: 'active', pose: 'halo', colors: Array(6).fill(TONE_COLOR.active), animationSpeed: 3 });
    h.flush();
    canvas2d.drawImages.get(lightAt1x)!.length = 0;
    h.frame(320);
    expect(canvas2d.textureSizes.get(texCanvas)).toEqual({ width: 64, height: 11 });
    expect(h.frames.size).toBe(1);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(expectedOrbTexture(TONE_COLOR.active, CYCLE_ENTRY_S, 1));
    const slicesAt320 = canvas2d.drawImages.get(lightAt1x)!;
    expect(slicesAt320.length).toBeGreaterThan(0);
    expect(
      slicesAt320.every((d) => d.e === ORB_CENTER_PX && d.f === ORB_CENTER_PX && d.dy === -(ORB_RADIUS_PX + PROFILE_HALF_SPAN_PX))
    ).toBe(true);
    expect([ORB_CENTER_PX, ORB_RADIUS_PX, -(ORB_RADIUS_PX + PROFILE_HALF_SPAN_PX)]).toEqual([34, 21, -23.5]);

    // DPR 2 -> backing 136x136, texture 64x21.
    Object.defineProperty(h.window, 'devicePixelRatio', { configurable: true, value: 2 });
    h.frame(336);
    expect(lightAt1x.width).toBe(136);
    expect(lightAt1x.height).toBe(136);
    expect(canvas2d.textureSizes.get(texCanvas)).toEqual({ width: 64, height: 21 });

    // Warning mounts base canvas matching 136x136, reads computed color once across 10 frames, fills source-in,
    // and keeps the integrated clock moving from where it was instead of resetting to 0.
    const textureAt336 = canvas2d.lastImageData.get(texCanvas)!.slice();
    comp.update({ tone: 'warning', warning: true, colors: Array(6).fill(TONE_COLOR.warning) });
    h.flush();
    for (let t = 352; t <= 512; t += 16) h.frame(t);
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
    expect(canvas2d.lastImageData.get(texCanvas)).not.toEqual(textureAt336);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(
      expectedOrbTexture(TONE_COLOR.warning, CYCLE_ENTRY_S + (512 - 320) / 1000, 2)
    );
    // Detached pre-warning light canvas was zeroed.
    expect(lightAt1x.width).toBe(0);
    expect(lightAt1x.height).toBe(0);

    // Cycle -> spin crossfade (loading) runs over 300 ms and continues spinning without resetting.
    comp.update({ tone: 'loading', warning: false, pose: 'ring', colors: Array(6).fill(TONE_COLOR.loading), animationSpeed: 3 });
    h.flush();
    h.frame(662);
    const midCrossfade = canvas2d.lastImageData.get(texCanvas)!.slice();
    h.frame(820);
    expect(canvas2d.lastImageData.get(texCanvas)).not.toEqual(midCrossfade);
    expect(h.frames.size).toBe(1);

    // Crossfade back to rest blends the rest highlight over 300 ms, settles at DPR 2, and stops scheduling frames.
    const lightAt2x = h.target.querySelector<HTMLCanvasElement>('.echo-threaded-ring')!;
    comp.update({ tone: 'idle', warning: false, pose: 'rest', colors: Array(6).fill(REST_LINE_COLOR), animationSpeed: 1 });
    h.flush();
    expect(h.frames.size).toBe(1);
    canvas2d.drawImages.get(lightAt2x)!.length = 0;
    h.frame(960);
    expect(h.frames.size).toBe(1);
    const midRestDraw = canvas2d.drawImages.get(lightAt2x)![0];
    expect(midRestDraw).toMatchObject({
      source: texCanvas,
      dx: ORB_CENTER_PX - REST_LINE_WIDTH_PX / 2,
      dy: ORB_CENTER_PX - PROFILE_HALF_SPAN_PX,
      dw: REST_LINE_WIDTH_PX,
      dh: PROFILE_SPAN_PX
    });
    expect(midRestDraw.alpha).toBeGreaterThan(0);
    expect(midRestDraw.alpha).toBeLessThan(1);
    canvas2d.drawImages.get(lightAt2x)!.length = 0;
    h.frame(1200);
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

    // Re-enter active, advance past 3 s at DPR 2: centre stays fixed at (34 * 2, 34 * 2) with no drift,
    // and active -> success (halo -> halo) restarts the cycle at CYCLE_ENTRY_S on the next frame.
    comp.update({ tone: 'active', pose: 'halo', colors: Array(6).fill(TONE_COLOR.active), animationSpeed: 3 });
    h.flush();
    h.frame(1500);
    canvas2d.drawImages.get(lightAt2x)!.length = 0;
    h.frame(4500);
    const slicesAt4500 = canvas2d.drawImages.get(lightAt2x)!;
    expect(slicesAt4500.length).toBeGreaterThan(0);
    expect(slicesAt4500.every((d) => d.e === 34 * 2 && d.f === 34 * 2 && d.dy === -(21 + 2.5))).toBe(true);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(expectedOrbTexture(TONE_COLOR.active, CYCLE_ENTRY_S + 3, 2));

    comp.update({ tone: 'success', colors: Array(6).fill(TONE_COLOR.success), animationSpeed: 3 });
    h.flush();
    h.frame(4516);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(expectedOrbTexture(TONE_COLOR.success, CYCLE_ENTRY_S + 0.016, 2));

    // loading -> success restarts the incoming halo cycle at CYCLE_ENTRY_S while keeping the
    // outgoing spin on the uninterrupted orb clock during the 300 ms ring -> halo crossfade.
    comp.update({ tone: 'loading', pose: 'ring', colors: Array(6).fill(TONE_COLOR.loading), animationSpeed: 3 });
    h.flush();
    h.frame(4816);
    h.frame(5816);
    const spinClockAt5816 = (820 - 320) / 1000 + (960 - 820) / 3000 + (1200 - 960) / 3000 + (5816 - 1500) / 1000;
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(
      expectedCrossfadeTexture(TONE_COLOR.loading, 0, spinClockAt5816, 0, 2)
    );

    comp.update({ tone: 'success', pose: 'halo', colors: Array(6).fill(TONE_COLOR.success), animationSpeed: 3 });
    h.flush();
    h.frame(5876);
    const easedAt60 = 1 - Math.pow(1 - 60 / 300, 3);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(
      expectedCrossfadeTexture(TONE_COLOR.success, CYCLE_ENTRY_S + 0.06, spinClockAt5816 + 0.06, easedAt60, 2)
    );
    h.frame(6116);
    expect(canvas2d.lastImageData.get(texCanvas)).toEqual(expectedOrbTexture(TONE_COLOR.success, CYCLE_ENTRY_S + 0.3, 2));

    const css = readFileSync(new URL('../src/lib/ui/overlay/overlay-shell.css', import.meta.url), 'utf8');
    expect(css).toContain(`--orb-size: ${ORB_DIAMETER_PX}px;`);

    await h.unmount();
    expect(canvas2d.created.every((c) => c.width === 0 && c.height === 0)).toBe(true);
  } finally {
    canvas2d.restore();
    await h.cleanup();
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
