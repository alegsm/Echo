import { expect, test } from 'bun:test';
import { defaultSettings, type TranscriptionSource } from '../src/lib/core/settings';
import type { EchoRuntimeEvent, EchoSnapshot } from '../src/lib/core/types';
import { createDesktopRuntime } from '../src/lib/runtime/desktop/desktop-runtime';
import type { NativeCaptureBoundary } from '../src/lib/runtime/desktop/native-capture-client';
import type { ArtifactProof, NativeTranscriptionResult } from '../src/lib/runtime/desktop/native-transcription-client';

const settle = async () => { for (let i = 0; i < 40; i++) await Promise.resolve(); };

async function harness() {
  let source: TranscriptionSource = 'local', now = 0, revision = 1, sequence = 0;
  const timers = new Map<() => void, number>();
  const calls: string[] = [], events: EchoRuntimeEvent[] = [];
  const deliveries: (ArtifactProof & { transcriptId: string })[] = [];
  const listeners = new Map<string, (payload: unknown) => void>();
  const jobs: { proof: ArtifactProof; resolve(value: NativeTranscriptionResult): void; reject(error: unknown): void }[] = [];
  const token = crypto.randomUUID();
  let matchingClaims = 0, interrupted = false;
  let actions: Extract<EchoRuntimeEvent, { type: 'dictation_actions_changed' }> | undefined;
  const snapshot = (state: EchoSnapshot['state']) => ({
    sequence: ++sequence, snapshot: { mode: 'desktop' as const, state, activeShortcut: 'Fn',
      transcriptionSource: source, activeProviderId: defaultSettings.providerId }
  });
  const boundary: NativeCaptureBoundary = {
    async invoke<T>(command: string, args?: Record<string, unknown>) {
      const request = args?.request as ArtifactProof & { token?: string; proof?: ArtifactProof & { transcriptId: string } };
      calls.push(command);
      let value: unknown;
      switch (command) {
        case 'get_desktop_runtime_snapshot': value = snapshot('idle'); break;
        case 'get_persisted_settings': value = { revision, settings: { ...defaultSettings, transcriptionSource: source } }; break;
        case 'start_audio_capture':
          value = { ...request, sessionId: 'session-' + request.intentId };
          listeners.get('echo-desktop-state')?.(snapshot('recording'));
          break;
        case 'stop_audio_capture':
          value = { ...request, artifactId: 'artifact-' + request.intentId, ...(interrupted && {
            interrupted: true, interruption: { token, expiresInMs: 60_000 }
          }) };
          interrupted = false;
          break;
        case 'recover_interrupted_dictation': {
          const { token: claim, ...proof } = request;
          if (args?.action === 'recover' && claim === token) {
            value = new Promise<NativeTranscriptionResult>((resolve, reject) => jobs.push({ proof, resolve, reject }));
          }
          break;
        }
        case 'retry_local_dictation': case 'dismiss_local_dictation': {
          const { token: claim, ...proof } = request;
          if (claim === token && jobs.some(job => JSON.stringify(proof) === JSON.stringify(job.proof))) matchingClaims++;
          if (command === 'retry_local_dictation') value = new Promise<NativeTranscriptionResult>((resolve, reject) =>
            jobs.push({ proof, resolve, reject }));
          break;
        }
        case 'transcribe_audio_artifact':
          value = new Promise<NativeTranscriptionResult>((resolve, reject) => jobs.push({ proof: request, resolve, reject }));
          break;
        case 'deliver_transcript': deliveries.push(request.proof!); value = 'pasted'; break;
        case 'cancel_transcription_job': value = { canceled: true, snapshot: snapshot('idle') }; break;
        case 'cancel_audio_capture': case 'report_transcript_delivery': break;
        default: throw new Error(command);
      }
      return value as T;
    },
    async listen<T>(name: string, receive: (event: { payload: T }) => void) {
      listeners.set(name, payload => receive({ payload: payload as T }));
      return () => { listeners.delete(name); };
    }
  };
  const runtime = createDesktopRuntime({ boundary, hotkeyOwner: true,
    hotkeyBoundary: { listenFn: async () => () => {}, register: async () => {}, unregister: async () => {}, setFnCaptureEnabled: async () => {} },
    hotkeyClock: { now: () => now, schedule(fn, delay) { timers.set(fn, now + delay); return () => { timers.delete(fn); }; } },
    syncDiagnostics: async () => {}
  });
  runtime.subscribe(event => {
    events.push(event);
    if (event.type === 'dictation_actions_changed') actions = event;
  });
  await runtime.getSettings();
  return { runtime, calls, events, deliveries, jobs, timers,
    actions: () => actions, matches: () => matchingClaims,
    leaked: () => JSON.stringify(events).includes(token),
    async record(interrupt = false) {
      interrupted = interrupt;
      await runtime.startRecording();
      void runtime.stopRecording();
      await settle();
    },
    preview(id: string, ordinal: number, text: string) {
      listeners.get('echo-audio-capture')!({ sequence: ++sequence, phase: 'recording', intentId: id, outcome: 'segment_closed' });
      listeners.get('echo-partial-transcript')!({ dictationId: id, ordinal, text, changedWords: [{ start: 0, end: 4 }] });
    },
    async switchHosted() {
      source = 'hosted';
      listeners.get('echo-destination-epoch')?.(1);
      listeners.get('echo-settings-committed')!({ revision: ++revision, changedFields: ['transcriptionSource'] });
      await settle();
    },
    async fail(index: number, recovery: object = {}) {
      jobs[index].reject({ code: 'local_failed', stage: 'local', message: 'Local transcription failed.',
        retryable: false, recovery: { token, destinationEpoch: 0, expiresInMs: 1590, ...recovery } });
      await settle();
    },
    async complete(index: number, providerId = 'local') {
      jobs[index].resolve({ jobSequence: index + 1, snapshot: snapshot('done'),
        delivery: { pasteAfterTranscription: true, restoreClipboard: true }, persistence: { saved: true },
        transcript: { providerId, id: 'result-' + index, text: 'Final', createdAt: '', durationMs: 300, source: 'desktop',
          timings: { recordingMs: 300, blobReadyMs: 0, stopToTranscriptMs: 10, uploadMs: 0 },
          audio: { byteSize: 20, mimeType: 'audio/wav' }, insertionMode: 'manual' } });
      await settle();
    },
    advance(ms: number) {
      now += ms;
      for (const [fn, at] of [...timers]) if (at <= now) { timers.delete(fn); fn(); }
    }
  };
}

test('History recovery and its Local retry bypass the queue while earlier and newer deliveries keep their order', async () => {
  const h = await harness();
  try {
    await h.record();
    await h.record(true);
    const offer = h.actions()!.recovery!;
    const recovery = h.runtime.resolveInterruption(offer.id, 'recover');
    await h.fail(1);
    await recovery;
    const retry = h.runtime.retryLocal(h.actions()!.recovery!.id);
    await h.record();
    await h.complete(3);
    expect(h.deliveries).toEqual([]);
    await h.complete(2);
    await retry;
    expect(h.deliveries).toEqual([]);
    await h.complete(0);
    expect(h.deliveries.map(d => d.transcriptId)).toEqual(['result-0', 'result-3']);
    expect(h.leaked()).toBeFalse();
  } finally { await h.runtime.dispose(); }
});

// Keep: the retry of a failed fallback is the same single retry as for Local, marked so a view can
// tell them apart. When it fails too, the reason reaches the message and nothing is offered again.
test('a failed fallback offers one marked retry and then ends with its reason', async () => {
  const h = await harness();
  try {
    await h.switchHosted();
    for (const [reason, message] of [
      ['failed', 'Local transcription failed. Check Transcription > Local models.'],
      ['unavailable', 'The local fallback is unavailable. Check Transcription > Local models.']
    ] as const) {
      const first = h.jobs.length;
      await h.record();
      await h.fail(first, { destinationEpoch: 1, fallback: true });
      expect(h.actions()?.recovery).toMatchObject({ fallback: true, secondsRemaining: 2 });
      const retry = h.runtime.retryLocal(h.actions()!.recovery!.id);
      await settle();
      h.jobs[first + 1].reject({ code: 'local_failed', stage: 'local', message: 'Local transcription failed.',
        retryable: false, fallback: reason });
      await retry;
      expect(h.events.findLast(event => event.type === 'error')).toMatchObject({ code: 'local_failed', message });
      expect(h.actions()?.recovery).toBeUndefined();
    }
    expect(h.deliveries).toEqual([]);
    expect(h.calls.filter(name => name === 'retry_local_dictation')).toHaveLength(2);
  } finally { await h.runtime.dispose(); }
});

test('Local failure keeps secrets private and claims the original proof once before switching', async () => {
  const h = await harness();
  try {
    await h.record();
    await h.fail(0);
    expect(h.deliveries).toEqual([]);
    expect(h.leaked()).toBeFalse();
    const recovery = h.actions()?.recovery;
    expect(recovery?.secondsRemaining).toBe(2);
    const retry = h.runtime.retryLocal(recovery!.id);
    await h.runtime.retryLocal(recovery!.id);
    await h.runtime.dismissLocal(recovery!.id);
    expect(h.matches()).toBe(1);
    await h.complete(1);
    await retry;
    expect(h.deliveries).toEqual([{ ...h.jobs[0].proof, transcriptId: 'result-1' }]);
    expect(h.calls.some(name => /provider|key|update_persisted_settings/.test(name))).toBeFalse();
    expect(h.leaked()).toBeFalse();
  } finally { await h.runtime.dispose(); }
});

test('Retry during engine Stop keeps the original deadline and never restores a revoked retry', async () => {
  const h = await harness();
  try {
    const busy = { code: 'artifact_busy', stage: 'local', message: 'Engine is busy.', retryable: true };
    await h.record();
    await h.fail(0);
    const retry = h.runtime.retryLocal(h.actions()!.recovery!.id);
    await settle();
    h.advance(1000);
    h.jobs[1].reject(busy);
    await retry;
    expect(h.actions()?.recovery?.secondsRemaining).toBe(1);
    expect(h.deliveries).toEqual([]);
    h.advance(590);
    expect(h.actions()?.recovery).toBeUndefined();
    await h.record();
    await h.fail(2);
    const late = h.runtime.retryLocal(h.actions()!.recovery!.id);
    await h.switchHosted();
    h.jobs[3].reject(busy);
    await late;
    expect(h.actions()?.recovery).toBeUndefined();
    expect(h.leaked()).toBeFalse();
  } finally { await h.runtime.dispose(); }
});

test('dismissal, deadline and owner loss retire each Local recovery independently', async () => {
  const h = await harness();
  try {
    await h.record();
    await h.record();
    await h.fail(1);
    const id = h.actions()!.recovery!.id;
    await h.fail(0);
    await h.runtime.dismissLocal(id);
    await h.runtime.dismissLocal(id);
    expect(h.matches()).toBe(1);
    const second = h.actions()!.recovery!;
    expect(second.id).not.toBe(id);
    h.advance(1000);
    expect(h.actions()?.recovery?.secondsRemaining).toBe(1);
    h.advance(590);
    expect(h.actions()?.recovery).toBeUndefined();
    await h.runtime.retryLocal(second.id);
    expect(h.calls).not.toContain('retry_local_dictation');
    await h.record();
    await h.fail(2);
    await h.runtime.dispose();
    expect(h.timers.size).toBe(0);
    expect(h.calls.filter(name => name === 'dismiss_local_dictation').length).toBeGreaterThanOrEqual(2);
  } finally { await h.runtime.dispose(); }
});

test('cancel reaches a stopped native job and revokes a completion queued behind an earlier recording', async () => {
  const h = await harness();
  try {
    await h.record();
    await h.switchHosted();
    await h.record();
    await h.complete(1, defaultSettings.providerId);
    expect(h.deliveries).toEqual([]);
    await h.runtime.cancelRecording();
    expect(h.calls).toContain('cancel_transcription_job');
    await h.complete(0);
    expect(h.deliveries).toEqual([{ ...h.jobs[0].proof, transcriptId: 'result-0' }]);
    await h.record();
    await h.runtime.cancelRecording();
    await h.complete(2);
    expect(h.deliveries).toHaveLength(1);
    expect(h.events.some(event => event.type === 'transcript_completed' && event.transcript.id === 'result-2')).toBeFalse();
  } finally { await h.runtime.dispose(); }
});

test('older Local failure leaves the next preview intact and teardown cancels a claimed retry', async () => {
  const h = await harness();
  try {
    await h.record();
    await h.record();
    const current = h.jobs[1].proof.intentId;
    h.preview(current, 2, 'Echo studio');
    await h.fail(0);
    h.preview(current, 1, 'stale');
    h.preview(h.jobs[0].proof.intentId, 3, 'older');
    expect(h.events.findLast(event => event.type === 'partial_transcript_changed')).toMatchObject({
      projection: { text: 'Echo studio', changedWords: [{ start: 0, end: 4 }], eligible: true, phase: 'active' }
    });
    await h.complete(1);
    const retry = h.runtime.retryLocal(h.actions()!.recovery!.id);
    await settle();
    expect(h.matches()).toBe(1);
    await h.runtime.dispose();
    await h.complete(2);
    await retry;
    expect(h.calls).toContain('cancel_transcription_job');
    expect(h.deliveries).toEqual([{ ...h.jobs[1].proof, transcriptId: 'result-1' }]);
  } finally { await h.runtime.dispose(); }
});

test('Hosted resolves first but Local delivers first with each recording’s own proof', async () => {
  const h = await harness();
  try {
    await h.record();
    await h.switchHosted();
    await h.record();
    await h.complete(1, defaultSettings.providerId);
    expect(h.deliveries).toHaveLength(0);
    await h.complete(0);
    expect(h.deliveries).toEqual(h.jobs.map(({ proof }, i) => ({ ...proof, transcriptId: 'result-' + i })));
  } finally { await h.runtime.dispose(); }
});

test('a Local retry can be claimed before expiry while a newer recording owns preview and Stop', async () => {
  const h = await harness();
  try {
    await h.record();
    await h.fail(0);
    const id = h.actions()!.recovery!.id;
    await h.runtime.startRecording();
    const projection = h.events.findLast(event => event.type === 'partial_transcript_changed')!.projection;
    h.preview(projection.dictationId, 0, 'Echo');
    const retry = h.runtime.retryLocal(id);
    await settle();
    expect(h.matches()).toBe(1);
    await h.complete(1);
    await retry;
    expect(h.events.findLast(event => event.type === 'partial_transcript_changed')!.projection).toMatchObject({
      dictationId: projection.dictationId, text: 'Echo', phase: 'active'
    });
    const stop = h.runtime.stopRecording();
    await settle();
    await h.complete(2);
    await stop;
    expect(h.deliveries).toEqual([{ ...h.jobs[0].proof, transcriptId: 'result-1' }, { ...h.jobs[2].proof, transcriptId: 'result-2' }]);
  } finally { await h.runtime.dispose(); }
});

test('a destination commit clears all actions and rejects a delayed Local failure', async () => {
  const h = await harness();
  try {
    await h.record();
    await h.record();
    await h.record();
    await h.fail(0);
    await h.fail(1);
    const recovery = h.actions()!.recovery!;
    expect(recovery.count).toBe(2);
    await h.switchHosted();
    expect(h.actions()?.recovery).toBeUndefined();
    await h.fail(2);
    expect(h.actions()?.recovery).toBeUndefined();
    await h.runtime.retryLocal(recovery.id);
    expect(h.matches()).toBe(0);
    expect(h.leaked()).toBeFalse();
  } finally { await h.runtime.dispose(); }
});
