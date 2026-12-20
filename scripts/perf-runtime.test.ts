import { expect, test } from 'bun:test';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  collectFileSamples,
  emptySamples,
  evaluateSamples,
  formatMetric,
  parsePerfLine,
  percentile,
  readRuntimeLimits
} from './perf-runtime';

const PREFIX = '[2026-12-16][16:11:45][echo_lib::services::performance][INFO] ';

function withTempDir(fn: (dir: string) => void) {
  const dir = mkdtempSync(join(tmpdir(), 'echo-runtime-'));
  try {
    fn(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function runCli(...args: string[]) {
  const result = Bun.spawnSync([process.execPath, join(import.meta.dir, 'perf-runtime.ts'), ...args]);
  return { code: result.exitCode, output: result.stdout.toString(), error: result.stderr.toString() };
}

test('clean dictation produces expected latency and memory samples', () => {
  const log = [
    `${PREFIX}perf key_us=1000000`,
    `${PREFIX}perf start_us=1010000`,
    `${PREFIX}perf pcm_us=1086400`,
    `${PREFIX}perf piece_us=1500000`,
    `${PREFIX}perf partial_us=1800000`,
    `${PREFIX}perf stop_us=3000000 recording_ms=2000`,
    `${PREFIX}perf paste_us=3420600`,
    `${PREFIX}perf sample_us=3500000 host_bytes=50000000 overlay_bytes=70000000 dashboard_bytes=10000000`
  ].join('\n');

  const samples = emptySamples();
  collectFileSamples(log, samples);
  expect(samples).toEqual({
    keyToAudioMs: [86.4],
    stopToPasteMs: [420.6],
    hostBytes: [50000000],
    overlayBytes: [70000000],
    totalBytes: [130000000]
  });
});

test('handles stray keys, missing keys, decreasing timestamps, aborted stops, copy_us and file boundaries', () => {
  const file1 = [
    'perf key_us=100000', 'perf key_us=200000', 'perf start_us=210000', 'perf pcm_us=250000',
    'perf start_us=300000', 'perf pcm_us=340000',
    'perf key_us=500000', 'perf start_us=490000', 'perf pcm_us=510000',
    'perf key_us=600000', 'perf start_us=620000', 'perf pcm_us=610000',
    'perf stop_us=700000 recording_ms=400', 'perf sample_us=710000 host_bytes=1000',
    'perf stop_us=800000 recording_ms=400', 'perf start_us=810000', 'perf paste_us=850000',
    'perf stop_us=900000 recording_ms=400', 'perf paste_us=899000',
    'perf stop_us=1000000 recording_ms=500', 'perf partial_us=1050000', 'perf copy_us=1250000',
    'perf key_us=2000000', 'perf stop_us=2100000 recording_ms=100'
  ].join('\n');
  const file2 = ['perf start_us=2010000', 'perf pcm_us=2050000', 'perf paste_us=2200000'].join('\n');

  const samples = emptySamples();
  collectFileSamples(file1, samples);
  collectFileSamples(file2, samples);
  expect(samples).toEqual({
    keyToAudioMs: [50],
    stopToPasteMs: [250],
    hostBytes: [1000],
    overlayBytes: [],
    totalBytes: []
  });
});

test('overlapping dictations give no delivery sample, and the next clean one does', () => {
  const log = [
    'perf stop_us=1000000 recording_ms=500',
    'perf key_us=1100000', 'perf start_us=1110000', 'perf pcm_us=1150000',
    'perf stop_us=1600000 recording_ms=400',
    'perf paste_us=1700000', 'perf paste_us=2400000',
    'perf sample_us=2500000 host_bytes=1000',
    'perf stop_us=3000000 recording_ms=300', 'perf paste_us=3300000'
  ].join('\n');

  const samples = emptySamples();
  collectFileSamples(log, samples);
  expect(samples.stopToPasteMs).toEqual([300]);
  expect(samples.keyToAudioMs).toEqual([50]);
});

test('memory samples handle optional dashboard_bytes and partial fields, and parser skips invalid lines', () => {
  const log = [
    'regular info line without perf marker',
    '[INFO] text before perf key_us=1',
    `${PREFIX}perf unknown_field=123`,
    `${PREFIX}perf host_bytes=-5`,
    `${PREFIX}perf host_bytes=12.5`,
    `${PREFIX}perf host_bytes=100 trailing text`,
    `${PREFIX}perf sample_us=100 host_bytes=40 overlay_bytes=60`,
    `${PREFIX}perf sample_us=200 host_bytes=45`
  ].join('\n');

  for (const prefix of ['[1797437505000] ', `[1797437505000] ${PREFIX}`]) {
    expect(parsePerfLine(`${prefix}perf key_us=1`)).toEqual(new Map([['key_us', 1]]));
  }
  expect(parsePerfLine('perf key_us=1')).toEqual(new Map([['key_us', 1]]));
  expect(parsePerfLine('[INFO] perf key_us=1 extra')).toBeNull();
  expect(parsePerfLine('[INFO] perf unknown=1')).toBeNull();
  expect(parsePerfLine('[INFO] perf key_us=abc')).toBeNull();

  const samples = emptySamples();
  collectFileSamples(log, samples);
  expect(samples).toEqual({ keyToAudioMs: [], stopToPasteMs: [], hostBytes: [40, 45], overlayBytes: [60], totalBytes: [100] });
});

test('computes nearest-rank percentiles, rounds ms after percentile, and formats ok, over and skipped', () => {
  const list = [90, 10, 50, 30, 70, 20, 80, 40, 60, 100];
  expect([percentile(list, 50), percentile(list, 90), percentile(list, 95)]).toEqual([50, 90, 100]);

  const limits = {
    keyToAudioP50Ms: 100, keyToAudioP95Ms: 100, stopToPasteP50Ms: 500, stopToPasteP90Ms: 500,
    hostP90Bytes: 1000, overlayP90Bytes: 2000, totalP90Bytes: 3000
  };
  const samples = { keyToAudioMs: [100.4, 100.6], stopToPasteMs: [], hostBytes: [1000], overlayBytes: [2001], totalBytes: [3000] };
  expect(evaluateSamples(samples, limits).map(formatMetric)).toEqual([
    'keyToAudioP50Ms n=2 value=100 limit=100 ok',
    'keyToAudioP95Ms n=2 value=101 limit=100 over',
    'stopToPasteP50Ms n=0 skipped',
    'stopToPasteP90Ms n=0 skipped',
    'hostP90Bytes n=1 value=1000 limit=1000 ok',
    'overlayP90Bytes n=1 value=2001 limit=2000 over',
    'totalP90Bytes n=1 value=3000 limit=3000 ok'
  ]);

  expect(() => readRuntimeLimits({})).toThrow();
  expect(() => readRuntimeLimits({ runtime: { ...limits, hostP90Bytes: -1 } })).toThrow();
  expect(() => readRuntimeLimits({ runtime: { ...limits, hostP90Bytes: '1000' } })).toThrow();
});

test('CLI checks logs against the real budgets file and exits 0, 1 or 2', () => {
  withTempDir((dir) => {
    const budgets: unknown = JSON.parse(readFileSync(join(import.meta.dir, 'perf-budgets.json'), 'utf8'));
    const limits = readRuntimeLimits(budgets);

    const okLog = join(dir, 'ok.log');
    writeFileSync(okLog, [
      `${PREFIX}unrelated line sentinel-do-not-print`,
      `${PREFIX}perf key_us=1000000`,
      `${PREFIX}perf start_us=1001000`,
      `${PREFIX}perf pcm_us=${1000000 + limits.keyToAudioP50Ms * 1000}`,
      `${PREFIX}perf sample_us=2000000 host_bytes=${limits.hostP90Bytes}`
    ].join('\n'));

    const pass = runCli(okLog);
    expect(pass.code).toBe(0);
    expect(pass.output).not.toContain('sentinel-do-not-print');
    expect(pass.output.trim().split('\n')).toEqual([
      `keyToAudioP50Ms n=1 value=${limits.keyToAudioP50Ms} limit=${limits.keyToAudioP50Ms} ok`,
      `keyToAudioP95Ms n=1 value=${limits.keyToAudioP50Ms} limit=${limits.keyToAudioP95Ms} ok`,
      'stopToPasteP50Ms n=0 skipped',
      'stopToPasteP90Ms n=0 skipped',
      `hostP90Bytes n=1 value=${limits.hostP90Bytes} limit=${limits.hostP90Bytes} ok`,
      'overlayP90Bytes n=0 skipped',
      'totalP90Bytes n=0 skipped'
    ]);

    const secondLog = join(dir, 'second.log');
    writeFileSync(secondLog, `${PREFIX}perf sample_us=3000000 host_bytes=${limits.hostP90Bytes - 10}\n`);
    const multi = runCli(okLog, secondLog);
    expect(multi.code).toBe(0);
    expect(multi.output).toContain(`hostP90Bytes n=2 value=${limits.hostP90Bytes} limit=${limits.hostP90Bytes} ok`);

    const overLog = join(dir, 'over.log');
    writeFileSync(overLog, `${PREFIX}perf sample_us=2000000 host_bytes=${limits.hostP90Bytes + 1}\n`);
    const fail = runCli(overLog);
    expect(fail.code).toBe(1);
    expect(fail.output).toContain(`hostP90Bytes n=1 value=${limits.hostP90Bytes + 1} limit=${limits.hostP90Bytes} over`);

    const emptyLog = join(dir, 'empty.log');
    writeFileSync(emptyLog, `${PREFIX}unrelated line\n${PREFIX}perf key_us=1000\n`);
    const noSamples = runCli(emptyLog);
    expect(noSamples.code).toBe(2);
    expect(noSamples.output).toBe('');
    expect(noSamples.error.trim()).not.toBe('');

    expect(runCli(join(dir, 'missing.log')).code).toBe(2);
    expect(runCli().code).toBe(2);
  });
});
