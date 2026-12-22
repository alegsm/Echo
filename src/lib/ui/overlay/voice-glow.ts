import { PILL_BINS, REST_LINE_WIDTH_PX } from './border-light';

export const VOICE_BRIGHTNESS = 0.65;
const SCALE = 1.5;
const WIDTH = 380 * SCALE;
const HEIGHT = 80 * SCALE;
const MID = WIDTH / 2;
const REACH = 24;
const STEPS = 24;
const LIMIT = REACH * STEPS;

/** One centred grid for both window sizes. The native compact window crops the unused sides. */
export function createVoiceGlow(canvas: HTMLCanvasElement) {
  const ctx = canvas.getContext('2d');
  if (!ctx) return;
  canvas.width = WIDTH;
  canvas.height = HEIGHT;
  const image = ctx.createImageData(WIDTH, HEIGHT);
  const pixels = image.data;
  const ramp = new Float32Array(PILL_BINS * 4);
  const fall = new Float32Array(LIMIT + 1);
  // Mirror the right half at paint time. A bin's sample lies at its centre.
  const position = new Float32Array(MID * HEIGHT);
  const distance = new Uint16Array(MID * HEIGHT);
  let radius = 0;
  let half = 0;
  let span = 0;
  let count = 0;
  let extent = 0;
  let painted = 0;
  let energy = 0;

  function mapRim(r: number, straight: number, halfBins: number, bins: number) {
    if (radius === r && half === straight && span === halfBins && count === bins) return;
    radius = r;
    half = straight;
    span = halfBins;
    count = bins;
    extent = Math.min(MID, Math.ceil((half + r + REACH) * SCALE));
    const endScale = (bins / 2 - 2 * span) / Math.PI;
    for (let row = 0; row < HEIGHT / 2; row++) {
      const y = (HEIGHT / 2 - row - 0.5) / SCALE;
      for (let col = 0; col < extent; col++) {
        const x = (col + 0.5) / SCALE;
        const a = x - half;
        const pos = a > 0 ? span + endScale * Math.atan2(a, y) : x * span / half;
        const d = a > 0 ? Math.sqrt(a * a + y * y) : y;
        const top = row * MID + col;
        const bottom = (HEIGHT - 1 - row) * MID + col;
        position[top] = pos - 0.5;
        position[bottom] = bins / 2 - pos - 0.5;
        distance[top] = distance[bottom] = Math.min(LIMIT, Math.round(Math.abs(d - r) * STEPS));
      }
    }
  }

  // During rise only the 20 px strip is lit. Interpolate its normals across each scanline,
  // bending the same arc-length coordinates as the rim slices from the centre onto the glass.
  function mapStrip(lift: number, r: number, straight: number, bins: number) {
    radius = 0;
    const density = bins / (4 * straight + 2 * Math.PI * r);
    const end = REST_LINE_WIDTH_PX / 2 + 1 / density;
    extent = Math.ceil((end + REACH) * SCALE);
    for (let i = 0; i < distance.length; i += MID) distance.fill(LIMIT, i, i + extent);
    let lastX = 0, lastY = -lift * r, lastSlope = 0;
    for (let s = 0.5; s <= end + 0.5; s += 0.5) {
      const arc = Math.max(0, s - straight);
      const angle = arc / r;
      const sin = Math.sin(angle), cos = Math.cos(angle);
      const x = s + lift * (r * sin - arc);
      const y = -r * lift * cos;
      const slope = lift * sin / (1 + lift * (cos - 1));
      for (let row = 0; row < HEIGHT; row++) {
        const py = (row + 0.5 - HEIGHT / 2) / SCALE;
        const from = lastX - lastSlope * (py - lastY);
        const to = x - slope * (py - y);
        const start = Math.max(0, Math.ceil(from * SCALE - 0.5));
        for (let col = start; col < extent && col + 0.5 < to * SCALE; col++) {
          const px = (col + 0.5) / SCALE;
          const t = (px - from) / (to - from);
          const dx = px - (lastX + (x - lastX) * t);
          const dy = py - (lastY + (y - lastY) * t);
          const i = row * MID + col;
          position[i] = (s - 0.5 + 0.5 * t) * density - 0.5;
          distance[i] = Math.min(LIMIT, Math.round(Math.sqrt(dx * dx + dy * dy) * STEPS));
        }
      }
      lastX = x;
      lastY = y;
      lastSlope = slope;
    }
  }

  function pixel(p: number, a: number, b: number, t: number, f: number) {
    pixels[p + 3] = f * (ramp[a + 3] * (1 - t) + ramp[b + 3] * t);
    if (!pixels[p + 3]) return;
    for (let c = 0; c < 3; c++) pixels[p + c] = ramp[a + c] * (1 - t) + ramp[b + c] * t;
  }

  function paint(
    light: Float32Array, envelope: number, warm: boolean, lift: number,
    r: number, straight: number, halfBins: number
  ) {
    const bins = light.length / 3;
    if (lift < 1) mapStrip(lift, r, straight, bins);
    else mapRim(r, straight, halfBins, bins);
    if (energy !== envelope) {
      energy = envelope;
      const v = VOICE_BRIGHTNESS * Math.sqrt(energy);
      const size = 12 * (0.32 + 0.68 * v);
      for (let i = 0; i < LIMIT; i++) {
        const d = i / STEPS;
        const core = Math.exp(-((d / (0.68 + 1.55 * v)) ** 2));
        const wide = Math.exp(-1.68 * (d / size) ** 2);
        fall[i] = Math.min(1, v * (0.91 * core + 0.74 * wide)) * Math.min(1, (REACH - d) / 5);
      }
    }
    for (let j = 0, k = 0; j < light.length; j += 3, k += 4) {
      const peak = Math.max(light[j], light[j + 1], light[j + 2]);
      const scale = 0.69 * 255 / Math.max(peak, 0.01);
      ramp[k] = light[j] * scale + 0.31 * (warm ? 255 : 8);
      ramp[k + 1] = light[j + 1] * scale + 0.31 * (warm ? 139 : 185);
      ramp[k + 2] = light[j + 2] * scale + 0.31 * (warm ? 35 : 255);
      ramp[k + 3] = 255 * Math.min(1, peak / 300) ** 0.85;
    }

    const dirty = Math.max(painted, extent);

    const mask = bins - 1;
    for (let row = 0; row < HEIGHT; row++) {
      let i = row * MID;
      const centre = row * WIDTH + MID;
      if (painted > extent) {
        pixels.fill(0, (centre - painted) * 4, (centre - extent) * 4);
        pixels.fill(0, (centre + extent) * 4, (centre + painted) * 4);
      }
      for (let col = 0; col < extent; col++, i++) {
        const pos = position[i];
        const a = Math.floor(pos);
        const t = pos - a;
        const f = fall[distance[i]];
        pixel((centre + col) * 4, (a & mask) * 4, ((a + 1) & mask) * 4, t, f);
        pixel((centre - col - 1) * 4, ((-1 - a) & mask) * 4, ((-2 - a) & mask) * 4, t, f);
      }
    }
    ctx!.putImageData(image, 0, 0, MID - dirty, 0, dirty * 2, HEIGHT);
    painted = extent;
  }

  function clear() {
    if (!painted) return;
    ctx!.clearRect(MID - painted, 0, painted * 2, HEIGHT);
    painted = 0;
  }

  return { canvas, paint, clear, dispose() { canvas.width = canvas.height = 0; } };
}
