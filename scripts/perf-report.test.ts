import { Database } from 'bun:sqlite';
import { expect, test } from 'bun:test';
import { copyFileSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

function report(...args: string[]) {
  const result = Bun.spawnSync([process.execPath, join(import.meta.dir, 'perf-report.ts'), ...args]);
  return { code: result.exitCode, output: result.stdout.toString(), error: result.stderr.toString() };
}

test('the report reads legacy and extended History without disclosing arbitrary fields', () => {
  const dir = mkdtempSync(join(tmpdir(), 'echo-report-'));
  const file = join(dir, 'history.sqlite3');
  try {
    const db = new Database(file);
    db.run('CREATE TABLE transcripts(id INTEGER PRIMARY KEY, created_at TEXT, provider_id TEXT, timings_json TEXT)');
    const insert = db.prepare('INSERT INTO transcripts VALUES (?, ?, ?, ?)');
    for (let i = 1; i <= 20; i++) {
      insert.run(i, i === 1 ? '2026-01-01' : '2026-02-01', 'xai-stt',
        JSON.stringify({ providerMs: 21 - i, recordingMs: null, privateField: 12 }));
    }
    insert.run(21, '2026-03-01', 'xai-stt', 'invalid');
    insert.run(22, '2026-01-01', 'privateField', '{"providerMs":1}');
    insert.run(23, '2026-02-01', 'groq-whisper-turbo', '{"recordingMs":0,"uploadMs":-1,"providerMs":"3"}');
    // Reports keep every removed model by its History ID.
    insert.run(26, '2026-02-03', 'elevenlabs-scribe-v2', '{"providerMs":31}');
    insert.run(27, '2026-02-04', 'mistral-voxtral-3', '{"providerMs":32}');
    db.close();
    const before = readFileSync(file);
    const legacy = report(file);
    expect(legacy.code).toBe(0);
    expect(legacy.output.trim().split('\n').sort()).toEqual([
      'elevenlabs-scribe-v2 providerMs n=1 p50=31 p90=31 p95=31 2026-02-03..2026-02-03',
      'groq-whisper-turbo recordingMs n=1 p50=0 p90=0 p95=0 2026-02-01..2026-02-01',
      'mistral-voxtral-3 providerMs n=1 p50=32 p90=32 p95=32 2026-02-04..2026-02-04',
      'stages: unavailable',
      'xai-stt providerMs n=20 p50=10 p90=18 p95=19 2026-01-01..2026-02-01'
    ]);
    expect(readFileSync(file)).toEqual(before);
    const extended = new Database(file);
    extended.run('CREATE TABLE transcript_stages(transcript_id INTEGER, name TEXT, ms REAL)');
    extended.run(`INSERT INTO transcript_stages VALUES (21,'stopToPasteMs',450.5),
      (1,'privateField',42), (2,'correctionMs',-2), (3,'engineLoadMs','invalid'), (4,'localTranscribeMs',1e999)`);
    extended.run(`INSERT INTO transcripts VALUES (24,'2026-02-01','local','{}'),(25,'2026-02-02','local','{}')`);
    extended.run(`INSERT INTO transcript_stages VALUES (24,'engineLoadMs',12),(24,'localTranscribeMs',23),(25,'localTranscribeMs',37)`);
    extended.run('ALTER TABLE transcripts ADD COLUMN provider_model TEXT');
    extended.run("UPDATE transcripts SET provider_model='apple-speech' WHERE id=24");
    extended.run("UPDATE transcripts SET provider_model='parakeet-v3-q4-k-m' WHERE id=25");
    extended.close();
    const updated = readFileSync(file);
    const result = report(file);
    expect(result.code).toBe(0);
    expect(result.output.trim().split('\n').sort()).toEqual([
      'elevenlabs-scribe-v2 providerMs n=1 p50=31 p90=31 p95=31 2026-02-03..2026-02-03',
      'groq-whisper-turbo recordingMs n=1 p50=0 p90=0 p95=0 2026-02-01..2026-02-01',
      'local engineLoadMs n=1 p50=12 p90=12 p95=12 2026-02-01..2026-02-01',
      'local localTranscribeMs n=2 p50=23 p90=37 p95=37 2026-02-01..2026-02-02',
      'mistral-voxtral-3 providerMs n=1 p50=32 p90=32 p95=32 2026-02-04..2026-02-04',
      'xai-stt providerMs n=20 p50=10 p90=18 p95=19 2026-01-01..2026-02-01',
      'xai-stt stopToPasteMs n=1 p50=450.5 p90=450.5 p95=450.5 2026-03-01..2026-03-01'
    ]);
    expect(readFileSync(file)).toEqual(updated);
  } finally {
    rmSync(dir, { recursive: true });
  }
});

test('a live WAL and a standalone, checkpointed copy both include the latest sample', () => {
  const dir = mkdtempSync(join(tmpdir(), 'echo-wal-'));
  const file = join(dir, 'live.sqlite3');
  const copy = join(dir, 'copy.sqlite3');
  const db = new Database(file);
  try {
    db.run('PRAGMA journal_mode=WAL');
    db.run('CREATE TABLE transcripts(provider_id TEXT, created_at TEXT, timings_json TEXT)');
    db.run(`INSERT INTO transcripts VALUES('xai-stt','2026-01-01','{"providerMs":42}')`);
    const live = report(file);
    expect(live.output).toContain('providerMs n=1 p50=42');
    db.run('PRAGMA wal_checkpoint(TRUNCATE)');
    copyFileSync(file, copy);
    expect(report(copy)).toEqual(live);
  } finally {
    db.close();
    rmSync(dir, { recursive: true });
  }
});

test('the report requires an explicit readable database and never creates one', () => {
  const dir = mkdtempSync(join(tmpdir(), 'echo-report-'));
  const file = join(dir, 'missing.sqlite3');
  try {
    for (const args of [[], [dir], [file]]) expect(report(...args).code).not.toBe(0);
    expect(existsSync(file)).toBe(false);
    writeFileSync(file, 'invalid');
    const result = report(file);
    expect(result.code).not.toBe(0);
    expect(result.output).toBe('');
    expect(result.error).not.toContain(file);
    expect(readFileSync(file, 'utf8')).toBe('invalid');
  } finally {
    rmSync(dir, { recursive: true });
  }
});
