import { Database } from 'bun:sqlite';
import { existsSync, statSync } from 'node:fs';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { providerOptions, retiredModels } from '../src/lib/core/settings';

// Only catalog IDs and known timing names can reach stdout, even for malformed rows.
const providers = new Set<string>(['local', ...providerOptions.map(({ id }) => id), ...Object.keys(retiredModels)]);
const legacy = ['recordingMs', 'blobReadyMs', 'uploadMs', 'stopToTranscriptMs',
  'historyWriteMs', 'providerMs', 'backendMs'];
const stages = new Set(['pressToRecordingMs', 'stopToPasteMs', 'correctionMs', 'engineLoadMs', 'localTranscribeMs']);
type Sample = { provider: string; day: string };
type Group = { first: string; last: string; values: number[] };

function summarize(db: Database): string[] {
  const groups = new Map<string, Group>();
  function add({ provider, day }: Sample, name: string, ms: unknown) {
    if (!providers.has(provider) || !day || typeof ms !== 'number' || !Number.isFinite(ms) || ms < 0) return;
    const key = `${provider} ${name}`;
    let group = groups.get(key);
    if (!group) {
      group = { first: day, last: day, values: [] };
      groups.set(key, group);
    }
    if (day < group.first) group.first = day;
    if (day > group.last) group.last = day;
    group.values.push(ms);
  }

  const history = db.query<Sample & { timings_json: string }, []>(
    'SELECT provider_id AS provider, date(created_at) AS day, timings_json FROM transcripts'
  );
  for (const row of history.iterate()) {
    let timings: Record<string, unknown> | null;
    try {
      timings = JSON.parse(row.timings_json);
    } catch {
      continue;
    }
    for (const name of legacy) add(row, name, timings?.[name]);
  }

  const hasStages = db.query("SELECT 1 FROM sqlite_master WHERE type='table' AND name='transcript_stages'").get();
  if (hasStages) {
    const rows = db.query<Sample & { name: string; ms: number }, []>(
      `SELECT t.provider_id AS provider, date(t.created_at) AS day, s.name, s.ms
       FROM transcript_stages s JOIN transcripts t ON t.id = s.transcript_id`
    );
    // A warm recording contributes a RUN sample without a corresponding load.
    for (const row of rows.iterate()) {
      if (stages.has(row.name)) add(row, row.name, row.ms);
    }
  }

  const lines = hasStages ? [] : ['stages: unavailable'];
  for (const [key, { first, last, values }] of groups) {
    values.sort((a, b) => a - b);
    const rank = (p: number) => values[Math.ceil(values.length * p / 100) - 1];
    lines.push(`${key} n=${values.length} p50=${rank(50)} p90=${rank(90)} p95=${rank(95)} ${first}..${last}`);
  }
  return lines;
}

function readReport(file: string) {
  const db = new Database(file, { readonly: true });
  try {
    return db.transaction(() => summarize(db))();
  } finally {
    db.close();
  }
}

function report(file: string) {
  try {
    return readReport(file);
  } catch (error) {
    // macOS SQLite cannot open a checkpointed WAL copy read-only without sidecars.
    // Never ignore a live journal: immutable mode would silently miss committed rows.
    if (!(error instanceof Error) || !('code' in error) || error.code !== 'SQLITE_CANTOPEN' ||
        ['-wal', '-shm', '-journal'].some(suffix => existsSync(file + suffix))) throw error;
    return readReport(pathToFileURL(file).href + '?immutable=1');
  }
}

if (import.meta.main) {
  try {
    const [file, ...extra] = process.argv.slice(2);
    if (!file || extra.length || !statSync(file).isFile()) throw new Error();
    for (const line of report(resolve(file))) console.log(line);
  } catch {
    console.error('Provide a readable Echo History database to bun scripts/perf-report.ts.');
    process.exitCode = 1;
  }
}
