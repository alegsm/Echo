import { expect, test } from 'bun:test';
import type { HTMLButtonElement } from 'happy-dom';
import { defaultSettings } from '../src/lib/core/settings';
import type { EchoErrorCode, EchoSnapshot } from '../src/lib/core/types';
import type { TranscriptRecord } from '../src/lib/core/transcript';
import { createDesktopRuntime } from '../src/lib/runtime/desktop/desktop-runtime';
import type { NativeCaptureBoundary } from '../src/lib/runtime/desktop/native-capture-client';
import type { ArtifactProof, NativeTranscriptionResult } from '../src/lib/runtime/desktop/native-transcription-client';
import { clientHarness } from './helpers/mount-svelte';

const notice = 'Using local fallback…';
const tag = 'On this Mac';
const done = 'Transcribed on this Mac.';
const hosted = 'Rejected provider draft';
const local = 'Amber kettles whistle on Thursdays';

type Job = { proof: ArtifactProof; resolve(value: NativeTranscriptionResult): void; reject(error: unknown): void };

// The mounted overlay over the real desktop runtime. Only the native process, the window and the
// clock are simulated: every timer runs at its due time.
async function fallbackOverlay(reducedMotion = false) {
  const h = await clientHarness(new URL('../src/lib/ui/overlay/OverlayApp.svelte', import.meta.url));
  h.reduced(reducedMotion);
  let now = 0;
  h.install('performance', { now: () => now });
  (h.window as any).__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: 'overlay' }, currentWebview: { label: 'overlay' } },
    invoke: async () => undefined
  };

  let sequence = 0, captures = 0;
  let native: Partial<EchoSnapshot> & Pick<EchoSnapshot, 'state'> = { state: 'idle' };
  const listeners = new Map<string, (payload: unknown) => void>();
  const jobs: Job[] = [];
  const commands: string[] = [];
  const snapshot = () => ({ sequence: ++sequence, snapshot: { mode: 'desktop' as const, activeShortcut: 'Fn',
    transcriptionSource: 'hosted' as const, activeProviderId: defaultSettings.providerId, ...native } });
  const boundary: NativeCaptureBoundary = {
    async invoke<T>(command: string, args?: Record<string, unknown>) {
      const request = args?.request as ArtifactProof & { token?: string };
      commands.push(command);
      let value: unknown;
      switch (command) {
        case 'get_desktop_runtime_snapshot': value = snapshot(); break;
        case 'get_persisted_settings': value = { revision: 1, settings: { ...defaultSettings, transcriptionSource: 'hosted',
          hostedFallback: { model: 'parakeet-v3-q8-0' } } }; break;
        case 'start_audio_capture':
          value = { ...request, sessionId: 'session-' + ++captures };
          publish({ state: 'recording' });
          break;
        case 'stop_audio_capture': value = { ...request, artifactId: 'artifact-' + captures }; publish({ state: 'stopping' }); break;
        case 'transcribe_audio_artifact': case 'retry_local_dictation': {
          const { token: _, ...proof } = request;
          publish({ state: 'transcribing' });
          value = new Promise<NativeTranscriptionResult>((resolve, reject) => jobs.push({ proof, resolve, reject }));
          break;
        }
        case 'cancel_transcription_job': native = { state: 'idle' }; value = { canceled: true, snapshot: snapshot() }; break;
        case 'cancel_audio_capture': publish({ state: 'idle' }); break;
        case 'deliver_transcript': value = 'pasted'; break;
        case 'dismiss_local_dictation': case 'report_transcript_delivery': break;
        default: throw new Error(command);
      }
      return value as T;
    },
    async listen<T>(name: string, receive: (event: { payload: T }) => void) {
      listeners.set(name, payload => receive({ payload: payload as T }));
      return () => { listeners.delete(name); };
    }
  };
  function publish(next: typeof native) {
    native = next;
    listeners.get('echo-desktop-state')?.(snapshot());
  }
  const runtime = createDesktopRuntime({ boundary, hotkeyOwner: true,
    hotkeyBoundary: { listenFn: async () => () => {}, register: async () => {}, unregister: async () => {}, setFnCaptureEnabled: async () => {} },
    syncDiagnostics: async () => {}
  });
  let intentId = '';
  runtime.subscribe(event => {
    if (event.type === 'partial_transcript_changed') intentId = event.projection.dictationId;
  });

  // Every text a live region takes, in order, also one that a later flush replaces.
  const spoken = { polite: [] as string[], alert: [] as string[] };
  const heard = new Map<unknown, string>();
  function listen() {
    for (const region of h.target.querySelectorAll('[role="status"], [role="alert"]')) {
      const text = region.textContent!.trim();
      if (text && heard.get(region) !== text) spoken[region.getAttribute('role') === 'alert' ? 'alert' : 'polite'].push(text);
      heard.set(region, text);
    }
  }
  const due = new Map<number, number>();
  async function settle() {
    for (let i = 0; i < 60; i++) { await Promise.resolve(); h.flush(); listen(); }
    for (const [id, timer] of h.timers) if (!due.has(id)) due.set(id, now + (timer.delay ?? 0));
  }
  const text = (selector: string) => h.target.querySelector(selector)?.textContent?.replace(/\s+/g, ' ').trim();
  h.mount({ createRuntime: () => runtime });
  await settle();
  return {
    ...h, runtime, commands, jobs, settle, spoken,
    intent: () => intentId,
    session: () => 'session-' + captures,
    pill: () => text('[data-preview-pill]'),
    detail: () => text('.detail-content'),
    warning: () => text('[data-recording-limit]'),
    main: (name: string) => h.target.querySelector('main')!.getAttribute(name),
    async advance(ms: number) {
      const to = now + ms;
      for (;;) {
        const next = [...h.timers.keys()].map(id => [id, due.get(id)!] as const)
          .filter(([, at]) => at <= to).sort((a, b) => a[1] - b[1])[0];
        if (!next) break;
        now = Math.max(now, next[1]);
        const { fn } = h.timers.get(next[0])!;
        h.timers.delete(next[0]);
        fn();
        await settle();
      }
      now = to;
      await settle();
    },
    async hold() { await runtime.startRecording(); await settle(); },
    async release() { void runtime.stopRecording(); await settle(); },
    async gap(ordinal: number) {
      listeners.get('echo-partial-transcript')!({ dictationId: intentId, ordinal, text: '', status: 'gap' });
      await settle();
    },
    async draft(ordinal: number, words: string) {
      listeners.get('echo-audio-capture')!({ sequence: ++sequence, phase: 'recording', intentId, sessionId: 'session-' + captures,
        outcome: 'segment_closed', elapsedMs: 5_000, limitMs: 600_000 });
      listeners.get('echo-partial-transcript')!({ dictationId: intentId, ordinal, text: words });
      await settle();
    },
    async elapsed(elapsedMs: number) {
      listeners.get('echo-audio-capture')!({ sequence: ++sequence, phase: 'recording', intentId, sessionId: 'session-' + captures,
        outcome: 'recording', elapsedMs, limitMs: 600_000 });
      await settle();
    },
    async job(state: string, jobSequence: number, identity: { intentId?: string; sessionId?: string } = {}) {
      listeners.get('echo-stt-job')!({ jobSequence, sessionId: 'session-' + captures, intentId, state, error: null, ...identity });
      await settle();
    },
    // The native order: the snapshot, the job event, then the command's own answer.
    async finish(index: number, jobSequence: number, words: string, { saved = true, state = 'done' as EchoSnapshot['state'], record = {} as Partial<TranscriptRecord> } = {}) {
      const transcript: TranscriptRecord = { id: 'result-' + index, text: words, createdAt: '', durationMs: 300, source: 'desktop',
        providerId: 'local', providerModel: 'parakeet-v3-q8-0', fallbackFrom: defaultSettings.providerId,
        timings: { recordingMs: 300, blobReadyMs: 0, stopToTranscriptMs: 10, uploadMs: 0 },
        audio: { byteSize: 20, mimeType: 'audio/wav' }, insertionMode: 'manual', ...record };
      publish(saved ? { state, lastTranscript: transcript }
        : { state: 'error', lastTranscript: transcript, lastError: 'history_write_failed' });
      const { proof } = jobs[index];
      listeners.get('echo-stt-job')!({ jobSequence, ...proof, state: 'completed', error: null });
      await settle();
      jobs[index].resolve({ jobSequence, transcript, snapshot: snapshot(), persistence: { saved },
        delivery: { pasteAfterTranscription: true, restoreClipboard: true } });
      await settle();
    },
    async fail(index: number, jobSequence: number, error: object, lastError: EchoErrorCode = 'local_failed') {
      publish({ state: 'error', lastError });
      const { proof } = jobs[index];
      listeners.get('echo-stt-job')!({ jobSequence, ...proof, state: 'failed', error: null });
      await settle();
      jobs[index].reject({ code: 'local_failed', stage: 'local', message: 'Local transcription failed.', retryable: false, ...error });
      await settle();
    },
    async click(selector: string) {
      h.target.querySelector<HTMLButtonElement>(selector)!.click();
      await settle();
    }
  };
}

test('a switch during recording replaces the Hosted words, then the tagged local text stays for four seconds', async () => {
  for (const reducedMotion of [false, true]) {
    const h = await fallbackOverlay(reducedMotion);
    try {
      await h.hold();
      await h.job('transcribing', 7);
      await h.draft(0, hosted);
      await h.advance(1_000);
      expect(h.pill()).toContain('Rejected');

      await h.job('fallback_pending', 7);
      expect([h.pill(), h.main('data-tone')]).toEqual([notice, 'active']);
      await h.draft(1, 'late provider words');
      expect(h.pill()).toBe(notice);
      expect(h.target.textContent).not.toContain('Rejected');
      expect(h.target.textContent).not.toContain('late');
      expect(h.target.querySelector('[data-transcription-notice]')?.classList.contains('system-message')).toBeTrue();

      await h.release();
      expect([h.pill(), h.main('data-tone')]).toEqual([notice, 'loading']);
      await h.job('fallback_running', 7);
      expect([h.pill(), h.main('data-tone')]).toEqual([notice, 'loading']);
      expect(h.spoken.polite).toEqual(['Recording', notice]);

      await h.finish(0, 7, local);
      expect(h.pill()).toBe(`${tag} ${local}`);
      expect(h.main('data-tone')).toBe('success');
      const messages = [...h.target.querySelectorAll('[data-preview-pill] .system-message')].map(node => node.textContent);
      expect(messages).toEqual([tag]);
      const pill = h.target.querySelector('[data-preview-pill]')!;
      expect(pill.closest('[aria-hidden="true"]')).not.toBeNull();
      expect(pill.querySelectorAll('.preview-reveal, .preview-trail, .preview-replaced, [data-preview-caret]')).toHaveLength(0);
      expect(h.main('data-reduced-motion')).toBe(String(reducedMotion));
      if (reducedMotion) expect(h.frames.size).toBe(0);

      await h.click('.matrix-shell');
      expect(h.detail()).toBe(`Transcript ready ${tag} ${local}`);
      expect(h.target.querySelector('.detail .transcript-text')?.closest('.system-message')).toBeNull();
      await h.click('.collapse-button');
      await h.advance(3_900);
      expect(h.pill()).toBe(`${tag} ${local}`);
      await h.advance(1_000);
      expect([h.pill(), h.main('data-tone'), h.main('data-morph-phase')]).toEqual([undefined, 'idle', 'resting']);

      expect(h.spoken).toEqual({ polite: ['Recording', notice, done], alert: [] });
      expect(h.commands.filter(command => command === 'deliver_transcript')).toHaveLength(1);
    } finally { await h.cleanup(); }
    expect(h.timers.size).toBe(0);
  }
}, 60_000);

test('a fallback result with no earlier preview or notice still shows its tag', async () => {
  const h = await fallbackOverlay();
  try {
    await h.hold();
    await h.release();
    await h.finish(0, 7, local);
    expect(h.pill()).toBe(`${tag} ${local}`);
    expect(h.spoken.polite.at(-1)).toBe(done);
  } finally { await h.cleanup(); }
}, 60_000);

test('an ordinary Hosted or Local result shows no tag and keeps its own announcement', async () => {
  for (const record of [{ providerId: defaultSettings.providerId, providerModel: undefined }, {}]) {
    const h = await fallbackOverlay();
    try {
      await h.hold();
      await h.release();
      await h.finish(0, 7, local, { record: { ...record, fallbackFrom: undefined } });
      expect(h.pill()).toBeUndefined();
      expect(h.spoken.polite.at(-1)).toBe('Transcript ready');
      await h.click('.matrix-shell');
      expect(h.detail()).toBe(`Transcript ready ${local}`);
    } finally { await h.cleanup(); }
  }
}, 60_000);

test('a fallback state for another intent, session or job leaves the Hosted preview alone', async () => {
  const h = await fallbackOverlay(true);
  try {
    await h.hold();
    await h.job('transcribing', 7);
    await h.draft(0, hosted);
    const cases: [string, number, { intentId?: string; sessionId?: string }][] = [
      ['another intent', 7, { intentId: 'another' }],
      ['another session', 7, { sessionId: 'another' }],
      ['an older job', 6, {}],
      ['a job that never started', 8, {}]
    ];
    for (const [name, sequence, identity] of cases) {
      for (const state of ['fallback_pending', 'fallback_running']) {
        await h.job(state, sequence, identity);
        expect([name, state, h.pill()]).toEqual([name, state, hosted]);
      }
    }
    // The same preview does react to its own job, so the rejections above are the fence's.
    await h.job('fallback_pending', 7);
    expect(h.pill()).toBe(notice);
    await h.job('failed', 6);
    expect(h.pill()).toBe(notice);
    expect(h.spoken.polite).toEqual(['Recording', notice]);
  } finally { await h.cleanup(); }
}, 60_000);

test('cancel clears the fallback notice, and later events of that job bring nothing back', async () => {
  for (const released of [false, true]) {
    const h = await fallbackOverlay(true);
    try {
      await h.hold();
      await h.job('transcribing', 7);
      await h.job('fallback_pending', 7);
      if (released) await h.release();
      expect([released, h.pill()]).toEqual([released, notice]);
      void h.runtime.cancelRecording();
      await h.settle();
      for (const state of ['fallback_running', 'canceled', 'fallback_pending', 'completed']) await h.job(state, 7);
      expect([released, h.pill(), h.main('data-tone')]).toEqual([released, undefined, 'idle']);
      expect(h.spoken).toEqual({ polite: ['Recording', notice], alert: [] });
      expect(h.commands).not.toContain('deliver_transcript');
    } finally { await h.cleanup(); }
  }
}, 60_000);

test('a newer recording owns the overlay while an earlier fallback finishes', async () => {
  const h = await fallbackOverlay(true);
  try {
    await h.hold();
    await h.job('transcribing', 7);
    await h.job('fallback_pending', 7);
    const first = { intentId: h.intent(), sessionId: h.session() };
    await h.release();
    await h.hold();
    expect(h.pill()).toBeUndefined();
    expect(h.spoken.polite).toEqual(['Recording', notice, 'Recording']);
    await h.job('fallback_running', 7, first);
    expect(h.pill()).toBeUndefined();
    await h.draft(0, 'Second dictation');
    expect(h.pill()).toBe('Second dictation');
    await h.finish(0, 7, local, { state: 'recording' });
    expect(h.pill()).toBe('Second dictation');
    expect(h.spoken.polite).not.toContain(done);
  } finally { await h.cleanup(); }
}, 60_000);

test('the fallback notice replaces a gap notice and leaves the final-minute warning in place', async () => {
  const h = await fallbackOverlay(true);
  try {
    await h.hold();
    await h.job('transcribing', 7);
    await h.elapsed(545_000);
    await h.gap(0);
    expect(h.pill()).toBe('Transcription gap. Other speech is kept.');
    await h.job('fallback_pending', 7);
    expect([h.warning(), h.pill(), h.main('data-tone')]).toEqual(['Recording stops in 0:54', notice, 'warning']);
    await h.click('.matrix-shell');
    expect([h.warning(), h.detail()]).toEqual(['Recording stops in 0:54', expect.stringContaining(notice)]);
  } finally { await h.cleanup(); }
}, 60_000);

test('a fallback with no text states its outcome once and never claims success', async () => {
  for (const [outcome, message] of [
    ['unavailable', 'Local fallback unavailable. Check Transcription.'],
    ['failed', 'Local transcription failed.'],
    ['unsaved', undefined]
  ] as const) {
    const h = await fallbackOverlay(true);
    try {
      await h.hold();
      await h.job('transcribing', 7);
      await h.job('fallback_pending', 7);
      await h.release();
      await h.job('fallback_running', 7);
      if (outcome === 'unsaved') await h.finish(0, 7, local, { saved: false });
      else await h.fail(0, 7, { fallback: outcome });
      expect([outcome, h.pill(), h.main('data-tone')]).toEqual([outcome, message, 'error']);
      expect(h.spoken.alert).toHaveLength(1);
      if (message) expect(h.spoken.alert).toEqual([message]);
      expect(h.spoken.polite).toEqual(['Recording', notice]);
      await h.advance(4_000);
      expect([outcome, h.pill(), h.main('data-tone')]).toEqual([outcome, undefined, 'idle']);
      expect(h.spoken.alert).toHaveLength(1);
    } finally { await h.cleanup(); }
  }
}, 60_000);

test('a failed fallback offers its retry by keyboard, alerts once through the countdown and tags the retried text', async () => {
  for (const succeeds of [true, false]) {
    const h = await fallbackOverlay(true);
    try {
      await h.hold();
      await h.job('transcribing', 7);
      await h.job('fallback_pending', 7);
      await h.release();
      await h.job('fallback_running', 7);
      await h.fail(0, 7, { fallback: 'failed',
        recovery: { token: 'claim', expiresInMs: 60_000, destinationEpoch: 0, fallback: true } });
      expect(h.pill()).toBe('Local failed · Open to retry · 60s');
      await h.advance(2_000);
      expect(h.pill()).toBe('Local failed · Open to retry · 58s');
      const alert = 'Local transcription failed. Expand Echo to retry locally or dismiss.';
      expect(h.spoken).toEqual({ polite: ['Recording', notice], alert: [alert] });

      // A keyboard click has no pointer detail; it moves focus to the first action.
      await h.click('.matrix-shell');
      const retry = h.target.querySelector<HTMLButtonElement>('.retry-local')!;
      expect(h.window.document.activeElement).toBe(retry);
      expect(h.target.querySelector('.dismiss-local')?.textContent).toBe('Dismiss');
      retry.click();
      await h.settle();
      await h.job('transcribing', 8);
      await h.job('fallback_running', 8);
      expect(h.detail()).toContain(notice);
      // The first job is over; only the retry can move the notice now.
      await h.job('failed', 7);
      await h.click('.collapse-button');
      expect(h.pill()).toBe(notice);
      if (succeeds) {
        await h.finish(1, 8, local);
        expect(h.pill()).toBe(`${tag} ${local}`);
        expect(h.spoken.polite.at(-1)).toBe(done);
        expect(h.spoken.alert).toEqual([alert]);
      } else {
        await h.fail(1, 8, { fallback: 'failed' });
        expect(h.pill()).toBe('Local transcription failed.');
        expect(h.spoken.polite).not.toContain(done);
        expect(h.spoken.alert).toEqual([alert, 'Local transcription failed.']);
      }
    } finally { await h.cleanup(); }
  }
}, 60_000);
