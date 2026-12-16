import { readFileSync } from 'node:fs';
import { join } from 'node:path';

export type RuntimeLimitKey =
  | 'keyToAudioP50Ms' | 'keyToAudioP95Ms' | 'stopToPasteP50Ms' | 'stopToPasteP90Ms'
  | 'hostP90Bytes' | 'overlayP90Bytes' | 'totalP90Bytes';

export type RuntimeLimits = Record<RuntimeLimitKey, number>;
export type RuntimeSamples = {
  keyToAudioMs: number[];
  stopToPasteMs: number[];
  hostBytes: number[];
  overlayBytes: number[];
  totalBytes: number[];
};
export type RuntimeMetric =
  | { name: RuntimeLimitKey; count: 0; limit: number }
  | { name: RuntimeLimitKey; count: number; value: number; limit: number; ok: boolean };

const KNOWN_LABELS = new Set([
  'key_us', 'start_us', 'pcm_us', 'piece_us', 'partial_us', 'stop_us', 'recording_ms',
  'copy_us', 'paste_us', 'sample_us', 'host_bytes', 'overlay_bytes', 'dashboard_bytes',
  'recycle_before_bytes', 'recycle_after_bytes'
]);
const TOKEN_RE = /^([a-z_]+)=([0-9]+)$/;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function readLimit(runtime: Record<string, unknown>, key: RuntimeLimitKey): number {
  const value = runtime[key];
  if (typeof value !== 'number' || !Number.isSafeInteger(value) || value < 0) {
    throw new Error(`Budgets file lacks a valid non-negative integer for runtime.${key}.`);
  }
  return value;
}

export function readRuntimeLimits(raw: unknown): RuntimeLimits {
  if (!isRecord(raw) || !isRecord(raw.runtime)) {
    throw new Error('Budgets file must contain a runtime object.');
  }
  const { runtime } = raw;
  return {
    keyToAudioP50Ms: readLimit(runtime, 'keyToAudioP50Ms'),
    keyToAudioP95Ms: readLimit(runtime, 'keyToAudioP95Ms'),
    stopToPasteP50Ms: readLimit(runtime, 'stopToPasteP50Ms'),
    stopToPasteP90Ms: readLimit(runtime, 'stopToPasteP90Ms'),
    hostP90Bytes: readLimit(runtime, 'hostP90Bytes'),
    overlayP90Bytes: readLimit(runtime, 'overlayP90Bytes'),
    totalP90Bytes: readLimit(runtime, 'totalP90Bytes')
  };
}

export function parsePerfLine(line: string): Map<string, number> | null {
  let body: string;
  if (line.startsWith('perf ')) {
    body = line.slice(5);
  } else {
    const marker = line.indexOf('] perf ');
    if (marker === -1) return null;
    body = line.slice(marker + 7);
  }
  if (!body) return null;

  const fields = new Map<string, number>();
  for (const token of body.split(' ')) {
    const match = TOKEN_RE.exec(token);
    if (!match) return null;
    const label = match[1]!;
    if (!KNOWN_LABELS.has(label) || fields.has(label)) return null;
    const value = Number(match[2]!);
    if (!Number.isSafeInteger(value)) return null;
    fields.set(label, value);
  }
  return fields;
}

export function emptySamples(): RuntimeSamples {
  return { keyToAudioMs: [], stopToPasteMs: [], hostBytes: [], overlayBytes: [], totalBytes: [] };
}

export function collectFileSamples(text: string, samples: RuntimeSamples): void {
  const events: Map<string, number>[] = [];
  for (const line of text.split(/\r?\n/)) {
    const parsed = parsePerfLine(line);
    if (parsed) events.push(parsed);
  }

  // One stop may wait for its delivery at a time. A start or stop that arrives first means two
  // dictations overlap, so that stop and the next delivery are discarded rather than guessed.
  let pendingStopUs: number | undefined;
  let overlapped = false;

  for (let i = 0; i < events.length; i += 1) {
    const current = events[i]!;

    const keyUs = current.get('key_us');
    if (keyUs !== undefined && i + 2 < events.length) {
      const startUs = events[i + 1]!.get('start_us');
      const pcmUs = events[i + 2]!.get('pcm_us');
      if (startUs !== undefined && pcmUs !== undefined && keyUs <= startUs && startUs <= pcmUs) {
        samples.keyToAudioMs.push((pcmUs - keyUs) / 1000);
      }
    }

    const deliveryUs = current.get('paste_us') ?? current.get('copy_us');
    if (current.has('sample_us')) {
      pendingStopUs = undefined;
      overlapped = false;
    } else if (current.has('start_us') || current.has('stop_us')) {
      if (pendingStopUs !== undefined) overlapped = true;
      pendingStopUs = current.get('stop_us');
    } else if (deliveryUs !== undefined) {
      if (!overlapped && pendingStopUs !== undefined && deliveryUs >= pendingStopUs) {
        samples.stopToPasteMs.push((deliveryUs - pendingStopUs) / 1000);
      }
      pendingStopUs = undefined;
      overlapped = false;
    }

    if (current.has('sample_us')) {
      const host = current.get('host_bytes');
      const overlay = current.get('overlay_bytes');
      const dashboard = current.get('dashboard_bytes');
      if (host !== undefined) samples.hostBytes.push(host);
      if (overlay !== undefined) samples.overlayBytes.push(overlay);
      if (host !== undefined && overlay !== undefined) {
        samples.totalBytes.push(host + overlay + (dashboard ?? 0));
      }
    }
  }
}

export function percentile(values: readonly number[], p: number): number {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.ceil((sorted.length * p) / 100) - 1]!;
}

function makeMetric(name: RuntimeLimitKey, values: readonly number[], p: number, limit: number, round: boolean): RuntimeMetric {
  if (values.length === 0) return { name, count: 0, limit };
  const raw = percentile(values, p);
  const value = round ? Math.round(raw) : raw;
  return { name, count: values.length, value, limit, ok: value <= limit };
}

export function evaluateSamples(samples: RuntimeSamples, limits: RuntimeLimits): RuntimeMetric[] {
  return [
    makeMetric('keyToAudioP50Ms', samples.keyToAudioMs, 50, limits.keyToAudioP50Ms, true),
    makeMetric('keyToAudioP95Ms', samples.keyToAudioMs, 95, limits.keyToAudioP95Ms, true),
    makeMetric('stopToPasteP50Ms', samples.stopToPasteMs, 50, limits.stopToPasteP50Ms, true),
    makeMetric('stopToPasteP90Ms', samples.stopToPasteMs, 90, limits.stopToPasteP90Ms, true),
    makeMetric('hostP90Bytes', samples.hostBytes, 90, limits.hostP90Bytes, false),
    makeMetric('overlayP90Bytes', samples.overlayBytes, 90, limits.overlayP90Bytes, false),
    makeMetric('totalP90Bytes', samples.totalBytes, 90, limits.totalP90Bytes, false)
  ];
}

export function formatMetric(metric: RuntimeMetric): string {
  if (!('value' in metric)) return `${metric.name} n=0 skipped`;
  return `${metric.name} n=${metric.count} value=${metric.value} limit=${metric.limit} ${metric.ok ? 'ok' : 'over'}`;
}

function run(argv: readonly string[]): number {
  if (argv.length === 0) {
    console.error('Usage: bun scripts/perf-runtime.ts <log-file> [<log-file> ...]');
    return 2;
  }

  const budgets: unknown = JSON.parse(readFileSync(join(import.meta.dir, 'perf-budgets.json'), 'utf8'));
  const limits = readRuntimeLimits(budgets);
  const samples = emptySamples();
  for (const file of argv) collectFileSamples(readFileSync(file, 'utf8'), samples);

  const metrics = evaluateSamples(samples, limits);
  if (metrics.every((metric) => metric.count === 0)) {
    console.error('No usable performance samples found. Turn on Debug log in Settings and dictate first.');
    return 2;
  }

  for (const metric of metrics) console.log(formatMetric(metric));
  return metrics.some((metric) => 'ok' in metric && !metric.ok) ? 1 : 0;
}

if (import.meta.main) {
  try {
    process.exitCode = run(process.argv.slice(2));
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 2;
  }
}
