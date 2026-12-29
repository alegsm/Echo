import { expect, test } from 'bun:test';
import type { HTMLButtonElement, HTMLTextAreaElement } from 'happy-dom';
import { defaultSettings } from '../src/lib/core/settings';
import type { CorrectionNotice, EchoErrorCode, EchoRuntimeEvent, EchoSnapshot, HostedFinal } from '../src/lib/core/types';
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
const ordinaryRecord = { providerId: defaultSettings.providerId, fallbackFrom: undefined };

type Job = { proof: ArtifactProof; native: number; resolve(value: NativeTranscriptionResult): void; reject(error: unknown): void };
type Delivery = { resolve(outcome: 'pasted'): void; reject(error: unknown): void };

// `src-tauri/src/services/runtime.rs`: which job or capture owns the settled outcome, what a snapshot reads and what
// advances the sequence. Only a change does. Every change returns the envelope that native then sends.
function nativeRuntime() {
  let sequence = 0, phase: 'idle' | 'recording' | 'stopping' = 'idle', overlapsOlder = false;
  let capture: string | undefined, newestCapture: string | undefined;
  let admitted = 0, started = 0, floor = 0, named = 0;
  let settled: EchoSnapshot['state'] = 'idle', lastError: EchoErrorCode | undefined, lastTranscript: TranscriptRecord | undefined;
  const active = new Map<number, string>(), superseded = new Set<number>();
  const read = () => ({ sequence, snapshot: { mode: 'desktop' as const, activeShortcut: 'Fn', transcriptionSource: 'hosted' as const,
    activeProviderId: defaultSettings.providerId, lastError, lastTranscript,
    state: phase !== 'idle' ? phase : active.size ? 'transcribing' as const : settled } });
  const advance = () => { sequence++; return read(); };
  function claim(intent: string) {
    if (newestCapture === intent) return;
    floor = started + 1;
    newestCapture = intent;
    for (const job of active.keys()) superseded.add(job);
  }
  function settle(job: number, state: EchoSnapshot['state'], error?: EchoErrorCode) {
    active.delete(job);
    if (job === started && job >= floor && !superseded.has(job)) { settled = state; lastError = error; }
    superseded.delete(job);
    return advance();
  }
  return {
    read,
    /** A change that touches neither work nor results, such as the availability of the shortcut key. */
    touch: advance,
    isCapturing: (intent: string) => capture === intent,
    jobOf: (intent: string) => [...active].find(([, owner]) => owner === intent)?.[0],
    /** A sealed segment or artifact makes its capture the newest. One that is canceled before that keeps an older job's outcome. */
    capture(next: typeof phase, intent: string, { sealed = false, canceled = false } = {}) {
      if (intent !== capture) overlapsOlder = active.size > 0;
      capture = intent;
      if (sealed) claim(intent);
      const keepsOlder = canceled && overlapsOlder && capture !== newestCapture;
      phase = next;
      if (next === 'idle') capture = undefined;
      if (canceled && !keepsOlder) { settled = 'error'; lastError = 'capture_failed'; }
      else if (!canceled && next !== 'idle') lastError = undefined;
      return advance();
    },
    start(intent: string) {
      if (capture === intent) claim(intent);
      else if (capture) overlapsOlder = true;
      const job = ++admitted;
      active.set(job, intent);
      if (newestCapture !== undefined && newestCapture !== intent) superseded.add(job);
      else { started = job; lastError = undefined; }
      return { job, envelope: advance() };
    },
    complete(job: number, transcript: TranscriptRecord, warning?: EchoErrorCode) {
      if (job >= named && job >= floor && !superseded.has(job)) { named = job; lastTranscript = transcript; }
      return settle(job, warning ? 'error' : 'done', warning);
    },
    fail: (job: number, error: EchoErrorCode) => settle(job, 'error', error),
    /** A recovered recording goes to History only, and a canceled job leaves nothing. */
    end: (job: number) => settle(job, 'idle'),
    /** Takes the record that a delivery report changed, or none once the user cleared it. */
    replace(id: string, record?: TranscriptRecord) {
      if (lastTranscript?.id !== id) return;
      lastTranscript = record;
      return advance();
    }
  };
}

// The mounted overlay over the real desktop runtime. Only the native process, the window and the
// clock are simulated: every timer runs at its due time.
async function fallbackOverlay(reducedMotion = false, { mounted = true } = {}) {
  const h = await clientHarness(new URL('../src/lib/ui/overlay/OverlayApp.svelte', import.meta.url));
  h.reduced(reducedMotion);
  let now = 0;
  h.install('performance', { now: () => now });
  (h.window as any).__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: 'overlay' }, currentWebview: { label: 'overlay' } },
    invoke: async () => undefined
  };

  const native = nativeRuntime(), history = new Map<string, TranscriptRecord>(), startedJobs = new Set<number>();
  let captureEvents = 0, captures = 0, interrupted = false, slowDelivery = false;
  const listeners = new Map<string, (payload: unknown) => void>();
  const jobs: Job[] = [];
  const deliveries: Delivery[] = [];
  const commands: string[] = [], copies: string[] = [];
  const answers = new Map<string, Promise<void>>(), unheld = new Set<string>();
  let lateSnapshots: ReturnType<typeof native.read>[] | undefined;
  const boundary: NativeCaptureBoundary = {
    async invoke<T>(command: string, args?: Record<string, unknown>) {
      const request = args?.request as ArtifactProof & { token?: string };
      commands.push(command);
      let value: unknown;
      switch (command) {
        case 'get_desktop_runtime_snapshot': value = native.read(); break;
        case 'get_persisted_settings': value = { revision: 1, settings: { ...defaultSettings, transcriptionSource: 'hosted',
          hostedFallback: { model: 'parakeet-v3-q8-0' } } }; break;
        case 'start_audio_capture':
          value = { ...request, sessionId: 'session-' + ++captures };
          publish(native.capture('recording', request.intentId));
          break;
        case 'stop_audio_capture':
          value = { ...request, artifactId: 'artifact-' + captures,
            ...(interrupted && { interrupted, interruption: { token: 'offer', expiresInMs: 60_000 } }) };
          if (!interrupted) {
            publish(native.capture('stopping', request.intentId));
            publish(native.capture('idle', request.intentId, { sealed: true }));
          }
          interrupted = false;
          break;
        case 'transcribe_audio_artifact': case 'retry_local_dictation': case 'recover_interrupted_dictation': {
          const { token: _, ...proof } = request;
          const job = native.jobOf(proof.intentId) ?? start(proof.intentId);
          value = new Promise<NativeTranscriptionResult>((resolve, reject) => jobs.push({ proof, native: job, resolve, reject }));
          break;
        }
        case 'cancel_transcription_job': {
          // A job that already settled leaves the native state as it is.
          const job = native.jobOf(request.intentId);
          value = { canceled: true, snapshot: publish(job === undefined ? native.read() : native.end(job)) };
          break;
        }
        case 'cancel_audio_capture': {
          const job = native.jobOf(request.intentId);
          // `src-tauri/src/audio/gate.rs`: a capture that is sealed already has nothing to cancel, and native sends nothing.
          if (!native.isCapturing(request.intentId)) {
            if (job !== undefined) native.end(job);
            break;
          }
          publish(native.capture('idle', request.intentId, { canceled: true }));
          if (job !== undefined) publish(native.end(job));
          break;
        }
        case 'deliver_transcript':
          value = slowDelivery ? new Promise((resolve, reject) => deliveries.push({ resolve, reject })) : 'pasted';
          break;
        case 'report_transcript_delivery': {
          const { transcriptId, insertionMode, errorCode } = args!.request as
            { transcriptId: string; insertionMode: TranscriptRecord['insertionMode']; errorCode?: TranscriptRecord['errorCode'] };
          const saved = history.get(transcriptId);
          // The report has no History record to update once the user cleared it, and native changes nothing.
          if (!saved) throw { code: 'history_write_failed', stage: 'history', message: 'The transcript could not be saved.', retryable: false };
          const record = { ...saved, insertionMode, errorCode };
          history.set(transcriptId, record);
          publish(native.replace(transcriptId, record));
          break;
        }
        case 'dismiss_local_dictation': break;
        case 'get_persisted_transcript': {
          const { id } = args as { id: string };
          value = history.has(id) ? { record: history.get(id), revision: 1 } : null;
          break;
        }
        case 'copy_transcript': copies.push((args!.request as { text: string }).text); break;
        default: throw new Error(command);
      }
      if (!unheld.delete(command) && answers.has(command)) await answers.get(command);
      return value as T;
    },
    async listen<T>(name: string, receive: (event: { payload: T }) => void) {
      listeners.set(name, payload => receive({ payload: payload as T }));
      return () => { listeners.delete(name); };
    }
  };
  function publish<T extends ReturnType<typeof native.read> | undefined>(envelope: T) {
    if (envelope && lateSnapshots) lateSnapshots.push(envelope);
    else if (envelope) listeners.get('echo-desktop-state')?.(envelope);
    return envelope;
  }
  function clearHistory() {
    const { lastTranscript } = native.read().snapshot;
    history.clear();
    if (lastTranscript) publish(native.replace(lastTranscript.id));
  }
  function start(intent: string) {
    const { job, envelope } = native.start(intent);
    publish(envelope);
    return job;
  }
  let send: (event: EchoRuntimeEvent) => void = () => {};
  let intentId = '';
  // An overlay that reloaded itself adds what it carried.
  function createRuntime(carried?: Partial<Parameters<typeof createDesktopRuntime>[0]>) {
    const created = createDesktopRuntime({ boundary, hotkeyOwner: true,
      hotkeyBoundary: { listenFn: async () => () => {}, register: async () => {}, unregister: async () => {}, setFnCaptureEnabled: async () => {} },
      syncDiagnostics: async () => {}, ...carried
    });
    const subscribe = created.subscribe.bind(created);
    created.subscribe = listener => { send = listener; return subscribe(listener); };
    subscribe(event => {
      if (event.type === 'partial_transcript_changed') intentId = event.projection.dictationId;
    });
    return created;
  }
  let runtime = createRuntime(), carried: string | null = null;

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
  async function mountOverlay() { h.mount({ createRuntime: () => runtime }); await settle(); }
  if (mounted) await mountOverlay(); else await settle();
  return {
    ...h, get runtime() { return runtime; }, commands, copies, jobs, deliveries, settle, spoken, mountOverlay,
    /** Leaves each delivery open until the test settles it. */
    holdDelivery() { slowDelivery = true; },
    async deliver(index: number, error?: object) {
      if (error) deliveries[index].reject(error); else deliveries[index].resolve('pasted');
      await settle();
    },
    /** Native does the work of this command at once. Its answer waits for the returned function, which can make it an error. */
    holdAnswer(command: string) {
      const { promise, resolve, reject } = Promise.withResolvers<void>();
      answers.set(command, promise);
      return async (error?: object) => { answers.delete(command); if (error) reject(error); else resolve(); await settle(); };
    },
    /** Every snapshot event waits, in its order, for the returned function. The answers of commands do not.
     * With a count, only that many of them arrive, and the others and all new ones go on waiting. */
    delaySnapshots() {
      const late = lateSnapshots = [] as ReturnType<typeof native.read>[];
      return async (count?: number) => {
        if (count === undefined) lateSnapshots = undefined;
        for (const envelope of late.splice(0, count ?? late.length)) listeners.get('echo-desktop-state')?.(envelope);
        await settle();
      };
    },
    /** An error of the runtime that belongs to no dictation. */
    async error(message: string) { send({ type: 'error', code: 'shortcut_conflict', message }); await settle(); },
    /** Native asks the overlay to reload itself, and it does so only at rest. A reload is a new document with a new runtime, over
     * the same native process and the same session storage. With `checked` native answers the check of what the reload carried,
     * also while its other reads of the state are held. */
    async recycle({ checked = false } = {}) {
      let reloads = 0;
      h.window.location.reload = () => { reloads++; };
      listeners.get('echo-overlay-recycle')!(undefined);
      await settle();
      if (!reloads) return false;
      expect(reloads).toBe(1);
      carried = h.window.sessionStorage.getItem('echo-overlay-owner');
      await h.unmount();
      if (checked) unheld.add('get_desktop_runtime_snapshot');
      h.mount({ createRuntime: (options: Parameters<typeof createRuntime>[0]) => runtime = createRuntime(options) });
      await settle();
      return true;
    },
    /** What the last reload left in the session storage for the next overlay. */
    carried: () => carried && JSON.parse(carried),
    /** Native ended this activation of a hosted AI Correction and every one before it. */
    async endCorrection(activation: number) { listeners.get('echo-correction-ended')?.(activation); await settle(); },
    async republish() { publish(native.touch()); await settle(); },
    /** The user clears History: the native state stays, its last transcript goes. */
    async clearHistory() { clearHistory(); await settle(); },
    /** The same clear, with the next event right behind it, before the overlay draws. */
    clearHistoryAtOnce: clearHistory,
    status: () => h.target.querySelector('[role="status"]')!.textContent,
    /** The microphone goes away and Echo offers what it heard. */
    async interrupt() {
      interrupted = true;
      publish(native.capture('idle', intentId, { sealed: true }));
      listeners.get('echo-audio-capture')!({ sequence: ++captureEvents, phase: 'idle', intentId, sessionId: 'session-' + captures,
        artifactId: 'artifact-' + captures, outcome: 'artifact_created', interrupted: true, elapsedMs: 5_000, limitMs: 600_000 });
      await settle();
    },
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
    /** Native closes the first piece of speech. From here the recording replaces every earlier result. */
    async speak() {
      publish(native.capture('recording', intentId, { sealed: true }));
      listeners.get('echo-audio-capture')!({ sequence: ++captureEvents, phase: 'recording', intentId, sessionId: 'session-' + captures,
        outcome: 'segment_closed', elapsedMs: 5_000, limitMs: 600_000 });
      await settle();
    },
    async draft(ordinal: number, words: string) {
      await this.speak();
      listeners.get('echo-partial-transcript')!({ dictationId: intentId, ordinal, text: words });
      await settle();
    },
    /** All of the text of a recording whose drafts a hosted model corrects. */
    async snapshot(ordinal: number, text: string, draft: { revision: number; activation?: number }) {
      listeners.get('echo-partial-transcript')!({ dictationId: intentId, sessionId: 'session-' + captures, jobSequence: 7, ordinal,
        text, changedWords: [], canCorrect: true, draft });
      await settle();
    },
    async elapsed(elapsedMs: number) {
      listeners.get('echo-audio-capture')!({ sequence: ++captureEvents, phase: 'recording', intentId, sessionId: 'session-' + captures,
        outcome: 'recording', elapsedMs, limitMs: 600_000 });
      await settle();
    },
    async job(state: string, jobSequence: number, identity: { intentId?: string; sessionId?: string } = {}) {
      // Native starts a job during the recording or, for a short one, when the overlay asks for its text.
      if (state === 'transcribing' && !startedJobs.has(jobSequence)) {
        startedJobs.add(jobSequence);
        if (native.jobOf(intentId) === undefined) start(intentId);
      }
      listeners.get('echo-stt-job')!({ jobSequence, sessionId: 'session-' + captures, intentId, state, error: null, ...identity });
      await settle();
    },
    // The native order: the snapshot, the job event, then the command's own answer with that same snapshot. Native sends the
    // snapshot after it released its state, so a change made by `overtake` meanwhile can reach the overlay first. With
    // `beforeSnapshot` the answer overtakes the snapshot too, and that runs between the two.
    async finish(index: number, jobSequence: number, words: string, { saved = true, record = {} as Partial<TranscriptRecord>, historyOnly = false,
      correctionNotice = undefined as CorrectionNotice | undefined, correctionActivation = 1, hostedFinal = undefined as HostedFinal | undefined, answerAfter = 0, overtake = undefined as (() => Promise<void> | void) | undefined, beforeAnswer = undefined as (() => Promise<void>) | undefined,
      beforeSnapshot = undefined as (() => Promise<void>) | undefined } = {}) {
      const transcript: TranscriptRecord = { id: 'result-' + index, text: words, createdAt: '', durationMs: 300, source: 'desktop',
        providerId: 'local', providerModel: 'parakeet-v3-q8-0', fallbackFrom: defaultSettings.providerId,
        timings: { recordingMs: 300, blobReadyMs: 0, stopToTranscriptMs: 10, uploadMs: 0 },
        audio: { byteSize: 20, mimeType: 'audio/wav' }, insertionMode: 'manual', ...record };
      const { proof, native: job } = jobs[index];
      if (saved) history.set(transcript.id, transcript);
      const envelope = historyOnly ? native.end(job) : native.complete(job, transcript, saved ? undefined : 'history_write_failed');
      const overtaking = overtake?.();
      if (overtaking) await overtaking;
      const announce = () => {
        publish(envelope);
        listeners.get('echo-stt-job')!({ jobSequence, ...proof, state: 'completed', error: null });
        return settle();
      };
      if (!beforeSnapshot) await announce();
      if (answerAfter) await this.advance(answerAfter);
      await beforeAnswer?.();
      jobs[index].resolve({ jobSequence, transcript, snapshot: envelope, persistence: { saved },
        delivery: { pasteAfterTranscription: true, restoreClipboard: true }, ...(correctionNotice && { correctionNotice, correctionActivation }),
        ...(hostedFinal && { hostedFinal }) });
      await settle();
      await beforeSnapshot?.();
      if (beforeSnapshot) await announce();
    },
    async fail(index: number, jobSequence: number, error: object, lastError: EchoErrorCode = 'local_failed') {
      const { proof, native: job } = jobs[index];
      publish(native.fail(job, lastError));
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
    await h.finish(0, 7, local);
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

// Drives one Hosted recording to its running fallback, with every delivery left open.
async function switched(h: Awaited<ReturnType<typeof fallbackOverlay>>) {
  h.holdDelivery();
  await h.hold();
  await h.job('transcribing', 7);
  await h.job('fallback_pending', 7);
  await h.release();
  await h.job('fallback_running', 7);
}

test('a fallback claims success and starts its four seconds only after its delivery succeeded', async () => {
  for (const noticed of [true, false]) {
    const h = await fallbackOverlay(true);
    try {
      if (noticed) await switched(h);
      else { h.holdDelivery(); await h.hold(); await h.release(); }
      const before = structuredClone(h.spoken);
      await h.finish(0, 7, local);
      expect(h.deliveries).toHaveLength(1);
      // A paste that takes longer than the interval must not use it up.
      await h.advance(5_000);
      expect([noticed, h.pill()]).toEqual([noticed, noticed ? notice : undefined]);
      if (noticed) expect(h.main('data-tone')).toBe('loading');
      expect(h.spoken).toEqual(before);

      await h.deliver(0);
      expect([h.pill(), h.main('data-tone')]).toEqual([`${tag} ${local}`, 'success']);
      await h.advance(3_900);
      expect(h.pill()).toBe(`${tag} ${local}`);
      await h.advance(100);
      expect([h.pill(), h.main('data-tone')]).toEqual([undefined, 'idle']);
      expect(h.spoken).toEqual({ polite: [...before.polite, done], alert: [] });
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Keep: a hosted model can correct what the Mac transcribed. That text takes the place of the progress before it goes out, but
// it claims nothing: the tag and the success come with the delivery, as for every fallback.
test('the corrected text of a fallback shows before its delivery, and its tag after', async () => {
  const hostedFinal = { activation: 11, tailStart: 0 };
  for (const ends of ['pasted', 'failed']) {
    const h = await fallbackOverlay(true);
    try {
      await switched(h);
      const before = structuredClone(h.spoken);
      await h.finish(0, 7, local, { hostedFinal });
      expect([h.pill(), h.main('data-tone'), h.status()]).toEqual([local, 'loading', notice]);
      // This document has no layout, so no frame can prove the display. The text goes out when its time is over.
      await h.advance(399);
      expect([h.deliveries.length, h.pill()]).toEqual([0, local]);
      await h.advance(1);
      expect([h.deliveries.length, h.pill()]).toEqual([1, notice]);
      expect(h.spoken).toEqual(before);
      if (ends === 'pasted') {
        await h.deliver(0);
        expect([h.pill(), h.main('data-tone')]).toEqual([`${tag} ${local}`, 'success']);
        expect(h.spoken).toEqual({ polite: [...before.polite, done], alert: [] });
      } else {
        await h.deliver(0, { code: 'insertion_failed', message: 'Paste failed' });
        expect(h.main('data-tone')).toBe('error');
        expect([h.spoken.alert.length, h.spoken.polite.includes(done)]).toEqual([1, false]);
      }
      expect(h.deliveries).toHaveLength(1);
    } finally { await h.cleanup(); }
  }
}, 60_000);

test('a fallback whose delivery fails shows that error and claims no success', async () => {
  for (const [code, message] of [
    ['insertion_failed', 'Transcript could not be pasted.'], ['clipboard_failed', 'Transcript could not be copied.']
  ]) {
    const h = await fallbackOverlay(true);
    try {
      await switched(h);
      await h.finish(0, 7, local);
      await h.deliver(0, { code });
      expect([h.pill(), h.main('data-tone')]).toEqual([undefined, 'error']);
      await h.advance(4_000);
      expect([h.pill(), h.main('data-tone')]).toEqual([undefined, 'idle']);
      expect(h.spoken).toEqual({ polite: ['Recording', notice], alert: [message] });
    } finally { await h.cleanup(); }
  }
}, 60_000);

test('a fallback canceled while its delivery is open shows and announces nothing more', async () => {
  for (const by of ['shortcut', 'button']) {
    const h = await fallbackOverlay(true);
    try {
      await switched(h);
      await h.finish(0, 7, local);
      if (by === 'button') {
        await h.click('.matrix-shell');
        await h.click('.cancel-job');
        await h.click('.collapse-button');
      } else {
        void h.runtime.cancelRecording();
        await h.settle();
      }
      expect(h.commands).toContain('cancel_transcription_job');
      expect([by, h.pill(), h.main('data-tone')]).toEqual([by, undefined, 'idle']);
      await h.deliver(0);
      await h.advance(5_000);
      expect([by, h.pill(), h.main('data-tone')]).toEqual([by, undefined, 'idle']);
      expect(h.spoken).toEqual({ polite: ['Recording', notice], alert: [] });
    } finally { await h.cleanup(); }
  }
}, 60_000);

test('an ordinary Hosted result still announces itself before its delivery settles', async () => {
  const h = await fallbackOverlay(true);
  try {
    h.holdDelivery();
    await h.hold();
    await h.release();
    await h.finish(0, 7, hosted, { record: { providerId: defaultSettings.providerId, fallbackFrom: undefined } });
    expect(h.main('data-tone')).toBe('success');
    await h.deliver(0, { code: 'insertion_failed' });
    expect(h.spoken).toEqual({ polite: ['Recording', 'Transcribing', 'Transcript ready'], alert: ['Transcript could not be pasted.'] });
  } finally { await h.cleanup(); }
}, 60_000);

// The older job either holds the delivery queue, or is a recovery that the queue does not wait for.
test('a fallback that finishes before an older job shows its tagged result once when that job settles', async () => {
  for (const older of ['queued', 'recovery']) for (const between of ['nothing', 'cancel', 'replacement']) {
    const h = await fallbackOverlay(true);
    try {
      await h.hold();
      if (older === 'recovery') {
        await h.interrupt();
        await h.click('.matrix-shell');
        await h.click('.recover-history');
        await h.click('.collapse-button');
      } else await h.release();
      await h.job('transcribing', 6);
      h.spoken.polite.length = 0;
      await h.hold();
      await h.job('transcribing', 7);
      await h.job('fallback_pending', 7);
      await h.release();
      await h.job('fallback_running', 7);
      await h.finish(1, 7, local);
      expect(h.commands.filter(command => command === 'deliver_transcript')).toHaveLength(older === 'queued' ? 0 : 1);
      expect([older, between, h.pill(), h.main('data-tone')]).toEqual([older, between, notice, 'loading']);

      if (between === 'cancel') { void h.runtime.cancelRecording(); await h.settle(); }
      if (between === 'replacement') await h.hold();
      const record = { providerId: defaultSettings.providerId, fallbackFrom: undefined };
      await h.finish(0, 6, 'Earlier invented words', { record, historyOnly: older === 'recovery' });
      if (older === 'recovery') await h.advance(3_900);
      const shown = between === 'nothing';
      if (older === 'queued') expect([between, h.pill()]).toEqual([between, shown ? `${tag} ${local}` : undefined]);
      await h.advance(5_000);
      expect([older, between, h.pill()]).toEqual([older, between, undefined]);
      // Later copies of the same native state repeat nothing.
      if (between !== 'replacement') await h.republish();
      const recovered = older === 'recovery' && between !== 'replacement' ? ['Recovered to History'] : [];
      expect(h.spoken).toEqual({ alert: [], polite: ['Recording', notice,
        ...(shown ? [done] : []), ...recovered, ...(between === 'replacement' ? ['Recording'] : [])] });
    } finally { await h.cleanup(); }
  }
}, 120_000);

test('a recording that starts while a fallback is being delivered never shows its result', async () => {
  const h = await fallbackOverlay(true);
  try {
    await switched(h);
    await h.finish(0, 7, local);
    await h.hold();
    await h.draft(0, 'Second dictation');
    await h.deliver(0);
    expect([h.pill(), h.main('data-tone')]).toEqual(['Second dictation', 'active']);
    void h.runtime.cancelRecording();
    await h.settle();
    expect([h.pill(), h.main('data-tone')]).toEqual([undefined, 'idle']);
    expect(h.spoken).toEqual({ polite: ['Recording', notice, 'Recording'], alert: [] });
  } finally { await h.cleanup(); }
}, 60_000);

test('a visible error keeps the overlay when a fallback is delivered, and an expired one gives it back', async () => {
  for (const expired of [false, true]) {
    const h = await fallbackOverlay(true);
    try {
      await switched(h);
      await h.finish(0, 7, local);
      await h.error('Shortcut is already in use.');
      if (expired) await h.advance(4_000);
      await h.deliver(0);
      expect([expired, h.pill(), h.main('data-tone')])
        .toEqual([expired, expired ? `${tag} ${local}` : undefined, expired ? 'success' : 'error']);
      await h.advance(4_000);
      expect([expired, h.pill(), h.main('data-tone')]).toEqual([expired, undefined, 'idle']);
      expect(h.spoken.alert).toEqual(['Shortcut is already in use.']);
      expect(h.spoken.polite).toEqual(['Recording', notice, ...(expired ? [done] : [])]);
    } finally { await h.cleanup(); }
  }
}, 60_000);

// The error ends while the delivery is open, or between the native result and the command's answer.
for (const expires of ['during the delivery', 'before the answer']) test(`an unrelated error that expires ${expires} does not discard a fallback that showed no notice`, async () => {
  const h = await fallbackOverlay(true);
  try {
    h.holdDelivery();
    await h.hold();
    await h.release();
    const polite = [...h.spoken.polite];
    if (expires === 'before the answer') {
      await h.error('Shortcut is already in use.');
      await h.advance(2_000);
      await h.finish(0, 7, local, { answerAfter: 2_500 });
    } else {
      await h.finish(0, 7, local);
      await h.error('Shortcut is already in use.');
      await h.advance(4_000);
    }
    expect([expires, h.deliveries.length, h.pill(), h.main('data-tone')]).toEqual([expires, 1, undefined, 'idle']);
    expect(h.spoken).toEqual({ polite, alert: ['Shortcut is already in use.'] });

    await h.deliver(0);
    expect([expires, h.pill(), h.main('data-tone')]).toEqual([expires, `${tag} ${local}`, 'success']);
    await h.advance(3_900);
    expect(h.pill()).toBe(`${tag} ${local}`);
    await h.advance(100);
    expect([expires, h.pill(), h.main('data-tone')]).toEqual([expires, undefined, 'idle']);
    expect(h.spoken).toEqual({ polite: [...polite, done], alert: ['Shortcut is already in use.'] });
  } finally { await h.cleanup(); }
}, 60_000);

for (const offer of ['stays open', 'expires while the result shows']) test(`an unanswered interruption offer that ${offer} covers the tag of a newer fallback, not its one status`, async () => {
  const h = await fallbackOverlay(true);
  try {
    await h.hold();
    await h.interrupt();
    expect(h.pill()).toBe('Interrupted · Open to recover · 60s');
    if (offer !== 'stays open') await h.advance(58_000);
    const left = offer === 'stays open' ? '60s' : '2s';
    await switched(h);
    expect(h.pill()).toBe(`Interrupted · Open to recover · ${left}`);
    await h.finish(0, 7, local);
    const spoken = ['Recording', 'Recording interrupted. Expand Echo to recover to History or discard.', 'Recording', notice];
    expect(h.spoken).toEqual({ polite: spoken, alert: [] });

    await h.deliver(0);
    expect([offer, h.pill(), h.main('data-tone')]).toEqual([offer, `Interrupted · Open to recover · ${left}`, 'error']);
    expect(h.target.querySelector('.recover-history')).not.toBeNull();
    expect(h.spoken).toEqual({ polite: [...spoken, done], alert: [] });
    await h.advance(3_000);
    expect([offer, h.pill()]).toEqual([offer, offer === 'stays open' ? 'Interrupted · Open to recover · 57s' : `${tag} ${local}`]);
    await h.advance(1_000);
    expect([offer, h.pill()]).toEqual([offer, offer === 'stays open' ? 'Interrupted · Open to recover · 56s' : undefined]);
    await h.advance(60_000);
    expect([offer, h.pill(), h.main('data-tone')]).toEqual([offer, undefined, 'idle']);
    expect(h.spoken).toEqual({ polite: [...spoken, done], alert: [] });
  } finally { await h.cleanup(); }
}, 60_000);

// The offer belongs to an older recording, so it may cover the notice of a newer switch but not its one status.
for (const at of ['during the recording', 'after release']) for (const end of ['the offer expires first', 'the offer stays open', 'the fallback is canceled']) test(`a switch ${at} under an interruption offer is announced once when ${end}`, async () => {
  const h = await fallbackOverlay(true);
  try {
    const expires = end === 'the offer expires first';
    const offer = `Interrupted · Open to recover · ${expires ? 3 : 60}s`;
    h.holdDelivery();
    await h.hold();
    await h.interrupt();
    if (expires) await h.advance(57_000);
    const before = ['Recording', 'Recording interrupted. Expand Echo to recover to History or discard.', 'Recording'];
    await h.hold();
    await h.job('transcribing', 7);
    if (at === 'after release') {
      await h.release();
      expect(h.spoken).toEqual({ polite: before, alert: [] });
    }
    await h.job('fallback_pending', 7);
    expect(h.spoken).toEqual({ polite: [...before, notice], alert: [] });
    if (at === 'during the recording') {
      expect(h.pill()).toBe(notice);
      await h.release();
    }
    await h.job('fallback_running', 7);
    expect([h.pill(), h.main('data-tone')]).toEqual([offer, 'error']);
    expect(h.target.querySelector('.recover-history')).not.toBeNull();

    if (expires) {
      await h.advance(3_000);
      expect([h.pill(), h.main('data-tone')]).toEqual([notice, 'loading']);
    }
    if (end === 'the fallback is canceled') {
      void h.runtime.cancelRecording();
      await h.settle();
      for (const state of ['fallback_running', 'canceled', 'completed']) await h.job(state, 7);
      expect(h.commands).toContain('cancel_transcription_job');
    } else await h.finish(0, 7, local);
    expect(h.spoken).toEqual({ polite: [...before, notice], alert: [] });

    const status = end === 'the fallback is canceled' ? [] : [done];
    if (status.length) await h.deliver(0);
    expect(h.pill()).toBe(expires ? `${tag} ${local}` : offer);
    expect(h.spoken).toEqual({ polite: [...before, notice, ...status], alert: [] });
    await h.advance(5_000);
    expect(h.pill()).toBe(expires ? undefined : 'Interrupted · Open to recover · 55s');
    await h.advance(60_000);
    expect([h.pill(), h.main('data-tone')]).toEqual([undefined, 'idle']);
    expect(h.spoken).toEqual({ polite: [...before, notice, ...status], alert: [] });
  } finally { await h.cleanup(); }
}, 60_000);

// Either the paste fails, or it lands and its report finds no record.
for (const noticed of [true, false]) for (const [failing, error, message] of [
  ['paste', { code: 'insertion_failed' }, 'Transcript could not be pasted.'],
  ['report', undefined, 'The transcript could not be saved.']
] as const) for (const overtakes of [false, true]) test(`a fallback ${noticed ? 'with' : 'without'} a notice claims no success when its record is cleared${overtakes ? ', the clear overtakes its snapshot' : ''} and its ${failing} fails`, async () => {
  const h = await fallbackOverlay(true);
  try {
    if (noticed) await switched(h);
    else { h.holdDelivery(); await h.hold(); await h.release(); }
    const polite = [...h.spoken.polite];
    await h.finish(0, 7, local, overtakes ? { overtake: h.clearHistory } : {});
    if (!overtakes) await h.clearHistory();
    expect([noticed, h.pill(), h.main('data-state')]).toEqual([noticed, noticed ? notice : undefined, 'idle']);
    expect(h.spoken).toEqual({ polite, alert: [] });
    await h.deliver(0, error);
    expect([noticed, h.pill(), h.main('data-tone')]).toEqual([noticed, undefined, 'error']);
    expect(h.spoken).toEqual({ polite, alert: [message] });
    await h.advance(4_000);
    expect([noticed, h.pill(), h.main('data-tone')]).toEqual([noticed, undefined, 'idle']);
    expect(h.spoken).toEqual({ polite, alert: [message] });
  } finally { await h.cleanup(); }
}, 60_000);

for (const overtakes of [false, true]) test(`an ordinary result keeps its announcement when its History record is cleared${overtakes ? ' and the clear overtakes its snapshot' : ''}`, async () => {
  const h = await fallbackOverlay(true);
  try {
    h.holdDelivery();
    await h.hold();
    await h.release();
    await h.finish(0, 7, hosted, { record: ordinaryRecord, ...(overtakes && { overtake: h.clearHistory }) });
    if (!overtakes) await h.clearHistory();
    const status = () => h.target.querySelector('[role="status"]')!.textContent;
    // The completion opens the four seconds only for a result that the native state still names.
    expect([status(), h.main('data-tone'), h.main('data-state')]).toEqual(overtakes ? ['', 'idle', 'done'] : ['Transcript ready', 'success', 'done']);
    await h.deliver(0, { code: 'insertion_failed' });
    expect(status()).toBe('Transcript ready');
    expect(h.spoken).toEqual({ polite: ['Recording', 'Transcribing', 'Transcript ready'], alert: ['Transcript could not be pasted.'] });
  } finally { await h.cleanup(); }
}, 60_000);

// The clear overtakes the snapshot, and the user cancels before the command answers, so the dictation never completes here.
for (const kind of ['fallback', 'ordinary'] as const) test(`a result that was canceled before its answer, after a clear overtook its snapshot, is finished only if it is ordinary (${kind})`, async () => {
  const h = await fallbackOverlay(true);
  try {
    const ordinary = kind === 'ordinary';
    h.holdDelivery();
    await h.hold();
    await h.job('transcribing', 7);
    if (!ordinary) await h.job('fallback_pending', 7);
    await h.release();
    await h.finish(0, 7, ordinary ? hosted : local, { ...(ordinary && { record: ordinaryRecord }), overtake: h.clearHistory,
      async beforeAnswer() { void h.runtime.cancelRecording(); await h.settle(); } });
    h.spoken.polite.length = 0;
    expect([h.pill(), h.main('data-state')]).toEqual([undefined, ordinary ? 'done' : 'idle']);
    await h.error('Shortcut is already in use.');
    expect(h.spoken).toEqual({ polite: ordinary ? ['Transcript ready'] : [], alert: ['Shortcut is already in use.'] });
  } finally { await h.cleanup(); }
}, 60_000);

// Here the clear and the answer both overtake the snapshot, so only the answer of the canceled command can name the result.
for (const kind of ['fallback', 'ordinary'] as const) test(`a canceled result whose snapshot arrives last is known from its answer (${kind})`, async () => {
  const h = await fallbackOverlay(true);
  try {
    const ordinary = kind === 'ordinary', state = ordinary ? 'done' : 'idle';
    h.holdDelivery();
    if (ordinary) {
      await h.hold();
      await h.release();
      await h.finish(0, 6, local);
      await h.deliver(0);
      await h.advance(4_000);
    }
    await h.hold();
    await h.job('transcribing', 7);
    await h.release();
    const spoken = { polite: ordinary ? ['Transcript ready'] : [], alert: ['Shortcut is already in use.'] };
    await h.finish(ordinary ? 1 : 0, 7, ordinary ? hosted : local, { ...(ordinary && { record: ordinaryRecord }), overtake: h.clearHistory,
      async beforeAnswer() { void h.runtime.cancelRecording(); await h.settle(); h.spoken.polite.length = 0; },
      async beforeSnapshot() {
        expect(h.main('data-state')).toBe(state);
        await h.error('Shortcut is already in use.');
        expect(h.spoken).toEqual(spoken);
      } });
    expect([h.main('data-state'), h.spoken]).toEqual([state, spoken]);
  } finally { await h.cleanup(); }
}, 60_000);

// The user cancels a newer recording whose stop still runs, just after the result, and then a clear removes the record. Every
// snapshot event and the answer of the finished dictation are late, so only the answer of the cancel names the result.
for (const kind of ['fallback', 'ordinary'] as const) test(`a result is known from the answer of a cancel during stop when nothing else has named it (${kind})`, async () => {
  const h = await fallbackOverlay(true);
  try {
    const ordinary = kind === 'ordinary', state = ordinary ? 'done' : 'idle';
    h.holdDelivery();
    if (ordinary) {
      // The overlay still remembers this fallback.
      await h.hold();
      await h.release();
      await h.finish(0, 6, local);
      await h.deliver(0);
      await h.advance(4_000);
      h.spoken.polite.length = 0;
    }
    const index = ordinary ? 1 : 0;
    await h.hold();
    await h.job('transcribing', 7);
    await h.release();
    await h.hold();
    const before = ['Recording', 'Transcribing', 'Recording'];
    const spoken = { polite: ordinary ? [...before, 'Transcript ready'] : before, alert: ['Shortcut is already in use.'] };
    await h.finish(index, 7, ordinary ? hosted : local, { ...(ordinary && { record: ordinaryRecord }), async overtake() {
      const arrive = h.delaySnapshots(), stopped = h.holdAnswer('stop_audio_capture'), canceled = h.holdAnswer('cancel_audio_capture');
      await h.release();
      void h.runtime.cancelRecording();
      await h.settle();
      await stopped();
      expect(h.commands.slice(-3)).toEqual(['stop_audio_capture', 'cancel_audio_capture', 'cancel_transcription_job']);
      await h.clearHistory();
      await canceled();
      expect([h.main('data-state'), h.main('data-tone'), h.spoken]).toEqual([state, 'idle', { polite: before, alert: [] }]);
      await h.error('Shortcut is already in use.');
      expect([h.main('data-state'), h.main('data-tone'), h.spoken]).toEqual([state, 'error', spoken]);
      await arrive();
      expect([h.main('data-state'), h.main('data-tone'), h.spoken]).toEqual([state, 'error', spoken]);
    } });
    await h.deliver(index);
    expect([h.main('data-state'), h.main('data-tone'), h.spoken]).toEqual([state, 'error', spoken]);
    await h.advance(4_000);
    expect([h.main('data-state'), h.main('data-tone'), h.spoken]).toEqual(['idle', 'idle', spoken]);
    expect(h.jobs).toHaveLength(index + 1);
    expect(h.target.textContent).not.toContain(tag);
  } finally { await h.cleanup(); }
}, 60_000);

// The overlay still remembers the earlier fallback when the ordinary result loses its snapshot to a clear.
for (const error of ['none', 'visible', 'expired'] as const) test(`an ordinary result whose snapshot a clear overtook replaces an earlier fallback, with an error before its answer: ${error}`, async () => {
  const h = await fallbackOverlay(true);
  try {
    h.holdDelivery();
    await h.hold();
    await h.release();
    await h.finish(0, 7, local);
    await h.deliver(0);
    await h.advance(4_000);
    await h.hold();
    await h.job('transcribing', 8);
    await h.release();
    h.spoken.polite.length = 0;
    await h.finish(1, 8, hosted, { record: ordinaryRecord, overtake: h.clearHistory, async beforeAnswer() {
      if (error !== 'none') await h.error('Shortcut is already in use.');
      if (error === 'expired') await h.advance(4_000);
    } });
    expect([error, h.main('data-state')]).toEqual([error, error === 'expired' ? 'idle' : 'done']);
    h.spoken.alert.length = 0;
    await h.deliver(1, { code: 'insertion_failed' });
    expect([error, h.main('data-tone'), h.pill()]).toEqual([error, 'error', undefined]);
    expect(h.spoken).toEqual({ polite: ['Transcript ready'], alert: ['Transcript could not be pasted.'] });
    // An error that expired took the finished state with it.
    expect(h.main('data-state')).toBe(error === 'expired' ? 'idle' : 'done');
  } finally { await h.cleanup(); }
}, 60_000);

// The snapshot that a clear overtook still names the result, and the command's answer is yet to come. An error falls between.
for (const kind of ['fallback with a notice', 'fallback without a notice', 'ordinary'] as const)
  for (const gap of [false, true]) for (const end of ['paste fails', 'replaced before the answer'] as const)
    for (const earlier of ['no error', 'an error already visible'] as const) test(`a result that a clear overtook ${gap ? 'by a moment' : 'at once'} is known from its late snapshot, before its answer, with ${earlier} at the clear, ${end} (${kind})`, async () => {
  const h = await fallbackOverlay(true);
  try {
    const ordinary = kind === 'ordinary', noticed = kind === 'fallback with a notice', visible = earlier !== 'no error';
    const [first, second] = ['Shortcut is already in use.', 'Another shortcut is already in use.'];
    h.holdDelivery();
    if (ordinary) {
      // The overlay still remembers this fallback.
      await h.hold();
      await h.release();
      await h.finish(0, 6, local);
      await h.deliver(0);
      await h.advance(4_000);
      h.spoken.polite.length = 0;
    }
    const index = ordinary ? 1 : 0;
    await h.hold();
    await h.job('transcribing', 7);
    if (noticed) await h.job('fallback_pending', 7);
    await h.release();
    if (visible) await h.error(first);
    // Until the late snapshot arrives nothing tells the kind of the result, and a visible error meets a finished state.
    const guessed = kind === 'fallback without a notice' && gap && visible;
    const ready = ordinary || guessed ? ['Transcript ready'] : [];
    const polite = ['Recording', noticed ? notice : 'Transcribing', ...ready], alert = [...(visible ? [first] : []), second];
    await h.finish(index, 7, ordinary ? hosted : local, { ...(ordinary && { record: ordinaryRecord }),
      overtake: gap ? h.clearHistory : h.clearHistoryAtOnce,
      async beforeAnswer() {
        const quiet = noticed ? notice : '';
        expect([h.main('data-state'), h.status()]).toEqual(ordinary ? ['done', visible ? 'Transcript ready' : ''] : ['idle', quiet]);
        await h.error(second);
        expect([h.main('data-state'), h.main('data-tone'), h.status()]).toEqual([ordinary ? 'done' : 'idle', 'error', ordinary ? 'Transcript ready' : quiet]);
        expect(h.spoken).toEqual({ polite, alert });
        if (end !== 'paste fails') await h.hold();
      } });
    if (end === 'paste fails') {
      await h.deliver(index, { code: 'insertion_failed' });
      expect([h.main('data-state'), h.main('data-tone'), h.status()]).toEqual([ordinary ? 'done' : 'idle', 'error', ordinary ? 'Transcript ready' : '']);
      await h.advance(4_000);
      expect([h.main('data-state'), h.main('data-tone')]).toEqual(['idle', 'idle']);
      expect(h.spoken).toEqual({ polite, alert: [...alert, 'Transcript could not be pasted.'] });
    } else {
      await h.deliver(index, { code: 'insertion_failed' });
      expect([h.main('data-state'), h.main('data-tone')]).toEqual(['recording', 'active']);
      expect(h.spoken).toEqual({ polite: [...polite, 'Recording'], alert });
    }
    expect(h.target.textContent).not.toContain(tag);
  } finally { await h.cleanup(); }
}, 60_000);

// Finishes a first dictation and waits until nothing of it shows. Then a second one finishes natively and is canceled, so its
// answer only names it. Its snapshots wait: the end of its recording still carries the first result, and its own state follows.
// With `cleared` the user clears History after the first result, so those snapshots name no result at all.
async function namedAhead(h: Awaited<ReturnType<typeof fallbackOverlay>>, first: string, second: 'ordinary' | 'fallback',
  steps: { cleared?: boolean; reload?: boolean; beforeAnswer?(arrive: (count?: number) => Promise<void>): Promise<void>; afterAnswer(arrive: (count?: number) => Promise<void>): Promise<void> }) {
  h.holdDelivery();
  if (first !== 'nothing') {
    await h.hold();
    await h.release();
    await h.finish(0, 6, first === 'ordinary' ? 'Earlier invented words' : local, first === 'ordinary' ? { record: ordinaryRecord } : {});
    await h.deliver(0, first === 'failed fallback' ? { code: 'insertion_failed' } : undefined);
    if (steps.cleared) await h.clearHistory();
    await h.advance(4_000);
  }
  if (steps.reload) expect(await h.recycle()).toBeTrue();
  h.spoken.polite.length = h.spoken.alert.length = 0;
  await h.hold();
  const arrive = h.delaySnapshots(), canceled = h.holdAnswer('cancel_transcription_job');
  await h.release();
  await h.finish(first === 'nothing' ? 0 : 1, 7, second === 'ordinary' ? hosted : local, { ...(second === 'ordinary' && { record: ordinaryRecord }), async beforeAnswer() {
    void h.runtime.cancelRecording();
    await h.settle();
    await steps.beforeAnswer?.(arrive);
  } });
  await steps.afterAnswer(arrive);
  await canceled();
}
const finished = (h: Awaited<ReturnType<typeof fallbackOverlay>>) => ({ state: h.main('data-state'), tone: h.main('data-tone'), status: h.status(),
  copy: [...h.target.querySelectorAll('.detail-actions button')].some(button => button.textContent === 'Copy'), spoken: structuredClone(h.spoken) });

for (const first of ['failed fallback', 'shown fallback', 'ordinary'] as const) for (const second of ['ordinary', 'fallback'] as const)
  for (const order of ['the answer first', 'the old state first'] as const) for (const error of ['starts', 'ends'] as const)
    for (const cleared of [false, true]) test(`a result named ahead of its own state: ${first}${cleared ? ' and a History clear' : ''}, then ${second}, ${order}, an error ${error} meanwhile${first === second ? ' (ordinary)' : ''}`, async () => {
  const h = await fallbackOverlay(true);
  try {
    const [one, two] = ['Shortcut is already in use.', 'Another shortcut is already in use.'], ready = 'Transcript ready';
    const spoken = { polite: ['Recording'], alert: [] as string[] };
    // The state from before the second result counts as finished only for an ordinary first result, until a fallback is newer.
    let done = first === 'ordinary' && (second === 'ordinary' || order === 'the old state first');
    const rest = () => ({ state: done ? 'done' : 'idle', tone: 'idle', status: '', copy: false, spoken });
    // A state that names no result has nothing to copy.
    let named = !cleared;
    const underError = () => ({ ...rest(), tone: 'error', status: done ? ready : '', copy: done && named });
    const fails = async (message: string) => {
      await h.error(message);
      spoken.alert.push(message);
      if (done) spoken.polite.push(ready);
      expect(finished(h)).toEqual(underError());
    };
    const oldState = async (arrive: (count?: number) => Promise<void>) => {
      await arrive(1);
      expect(h.main('data-state')).toBe('stopping');
      if (error === 'ends') { await h.error(one); spoken.alert.push(one); }
      await arrive(1);
      if (error === 'ends' && done) spoken.polite.push(ready);
      expect(finished(h)).toEqual(error === 'ends' ? underError() : rest());
    };
    await namedAhead(h, first, second, { cleared,
      ...(order === 'the old state first' && { beforeAnswer: oldState }),
      async afterAnswer(arrive) {
        if (order === 'the answer first') await oldState(arrive);
        done = first === 'ordinary' && second === 'ordinary';
        if (error === 'starts') { expect(finished(h)).toEqual(rest()); await fails(one); }
        else expect(finished(h)).toEqual(underError());
        await h.advance(4_000);
        done = false;
        expect(finished(h)).toEqual(rest());
        await fails(two);

        // Its own state: only an ordinary second result counts as finished.
        await arrive();
        done = second === 'ordinary';
        named = true;
        expect(finished(h)).toEqual(rest());
        await fails(one);
        await h.advance(4_000);
        done = false;
        expect(finished(h)).toEqual(rest());
      }
    });
    expect(finished(h)).toEqual(rest());
    expect(h.target.textContent).not.toContain(tag);
  } finally { await h.cleanup(); }
}, 60_000);

// An overlay that mounts now learns the newest result and then the state that still names the earlier fallback.
for (const first of ['failed fallback', 'shown fallback']) for (const cleared of [false, true]) test(`an overlay that subscribes between the name of a result and its state shows no earlier fallback as finished (${first}${cleared ? ' and a History clear' : ''})`, async () => {
  const h = await fallbackOverlay(true, { mounted: false });
  try {
    const [one, two] = ['Shortcut is already in use.', 'Another shortcut is already in use.'];
    await namedAhead(h, first, 'ordinary', { cleared, async afterAnswer(arrive) {
      await arrive(2);
      await h.mountOverlay();
      expect(finished(h)).toEqual({ state: 'idle', tone: 'idle', status: '', copy: false, spoken: { polite: [], alert: [] } });
      await h.error(one);
      expect(finished(h)).toEqual({ state: 'idle', tone: 'error', status: '', copy: false, spoken: { polite: [], alert: [one] } });
      await arrive();
      expect(finished(h)).toEqual({ state: 'done', tone: 'idle', status: '', copy: false, spoken: { polite: [], alert: [one] } });
      await h.error(two);
      expect(finished(h)).toEqual({ state: 'done', tone: 'error', status: 'Transcript ready', copy: true,
        spoken: { polite: ['Transcript ready'], alert: [one, two] } });
    } });
  } finally { await h.cleanup(); }
}, 60_000);

// A clear overtakes the state of the first result, and the second one is named ahead of its own state. Only then does the
// first one's answer name it. It is not the newest result, but the state on screen is its own.
for (const [earlier, first] of [['nothing', 'fallback'], ['nothing', 'ordinary'], ['a failed fallback', 'fallback'], ['a failed fallback', 'ordinary']] as const)
  test(`a result that is named after a newer one still says whose finished state shows: ${earlier}, then ${first}${earlier === 'nothing' && first === 'ordinary' ? ' (ordinary)' : ''}`, async () => {
  const h = await fallbackOverlay(true);
  try {
    const [one, two] = ['Shortcut is already in use.', 'Another shortcut is already in use.'], ready = 'Transcript ready';
    const index = earlier === 'nothing' ? 0 : 1, ordinary = first === 'ordinary';
    h.holdDelivery();
    if (index) {
      await h.hold();
      await h.release();
      await h.finish(0, 5, local);
      await h.deliver(0, { code: 'insertion_failed' });
      await h.advance(4_000);
    }
    await h.hold();
    await h.release();
    const canceled = h.holdAnswer('cancel_transcription_job');
    let arrive!: (count?: number) => Promise<void>;
    const look = (done: boolean) => ({ state: done ? 'done' : 'idle', tone: 'error', status: done ? ready : '', copy: false });
    // Without its own name the state belongs to the result before it, if the overlay knows one.
    const guessed = !index;
    await h.finish(index, 6, ordinary ? 'Earlier invented words' : local, { ...(ordinary && { record: ordinaryRecord }), async overtake() {
      await h.clearHistory();
      await h.hold();
      arrive = h.delaySnapshots();
      await h.release();
      await h.finish(index + 1, 7, hosted, { record: ordinaryRecord, async beforeAnswer() { void h.runtime.cancelRecording(); await h.settle(); } });
      await arrive(2);
      h.spoken.polite.length = h.spoken.alert.length = 0;
      await h.error(one);
      expect(finished(h)).toEqual({ ...look(guessed), spoken: { polite: guessed ? [ready] : [], alert: [one] } });
    }, async beforeSnapshot() {
      expect(finished(h)).toEqual({ ...look(ordinary), spoken: { polite: guessed || ordinary ? [ready] : [], alert: [one] } });
    } });
    await h.advance(4_000);
    expect([h.main('data-state'), h.main('data-tone')]).toEqual(['idle', 'idle']);
    h.spoken.polite.length = h.spoken.alert.length = 0;
    // Its paste cannot reach the cleared record. The runtime then reads the native state, which is the second result's own.
    await h.deliver(index);
    await h.error(two);
    expect(finished(h)).toEqual({ ...look(true), copy: true, spoken: { polite: [ready], alert: [two] } });
    await arrive();
    expect(h.target.textContent).not.toContain(tag);
    await canceled();
  } finally { await h.cleanup(); }
}, 60_000);

// A clear arrived, and nothing has named the result that it overtook. Until then the state belongs to the result before it.
for (const [earlier, kind, error, polite, state] of [
  ['nothing', 'fallback', 'visible at the clear and at the name', ['Transcript ready'], 'idle'],
  ['an ordinary result', 'fallback', 'visible at the clear and at the name', ['Transcript ready'], 'idle'],
  ['a failed fallback', 'ordinary', 'starting and ending between them', [], 'idle'],
  ['a failed fallback', 'ordinary', 'visible at the clear and gone at the name', [], 'idle'],
  ['a failed fallback', 'ordinary', 'visible at the clear and at the name', ['Transcript ready'], 'done']
] as const) test(`a result between the clear that overtook it and its name: ${earlier}, then ${kind}, with an error ${error}`, async () => {
  const h = await fallbackOverlay(true);
  try {
    const one = 'Shortcut is already in use.', index = earlier === 'nothing' ? 0 : 1, early = kind === 'fallback' ? polite : [];
    const visible = error.endsWith('and at the name');
    h.holdDelivery();
    if (index) {
      await h.hold();
      await h.release();
      await h.finish(0, 5, 'Earlier invented words', earlier === 'an ordinary result' ? { record: ordinaryRecord } : {});
      await h.deliver(0, earlier === 'a failed fallback' ? { code: 'insertion_failed' } : undefined);
      await h.advance(4_000);
    }
    await h.hold();
    await h.release();
    h.spoken.polite.length = h.spoken.alert.length = 0;
    await h.finish(index, 6, kind === 'fallback' ? local : hosted, { ...(kind === 'ordinary' && { record: ordinaryRecord }), async overtake() {
      if (error.startsWith('visible')) await h.error(one);
      await h.clearHistory();
      if (error.startsWith('starting')) await h.error(one);
      expect(finished(h)).toEqual({ state: early.length ? 'done' : 'idle', tone: 'error', status: early[0] ?? '', copy: false, spoken: { polite: [...early], alert: [one] } });
      if (!visible) await h.advance(4_000);
    }, async beforeAnswer() {
      expect(finished(h)).toEqual({ state, tone: visible ? 'error' : 'idle', status: state === 'done' ? 'Transcript ready' : '', copy: false,
        spoken: { polite: [...polite], alert: [one] } });
    } });
  } finally { await h.cleanup(); }
}, 60_000);

// The overlay reloads itself at rest. The new one learns from the old one which result owns the state it held.
for (const kind of ['failed fallback', 'shown fallback', 'ordinary'] as const) for (const cleared of ['before the reload', 'after the reload', 'never'] as const)
  test(`an overlay that reloads itself says again whose finished state shows: ${kind}, History cleared ${cleared}${kind === 'ordinary' ? ' (ordinary)' : ''}`, async () => {
  const h = await fallbackOverlay(true);
  try {
    const done = kind === 'ordinary';
    h.holdDelivery();
    await h.hold();
    await h.release();
    await h.finish(0, 6, done ? 'Earlier invented words' : local, done ? { record: ordinaryRecord } : {});
    await h.deliver(0, kind === 'failed fallback' ? { code: 'insertion_failed' } : undefined);
    if (cleared === 'before the reload') await h.clearHistory();
    // The second round reloads an overlay that knows the owner only from the reload before.
    for (const message of ['Shortcut is already in use.', 'Another shortcut is already in use.']) {
      await h.advance(4_000);
      h.spoken.polite.length = h.spoken.alert.length = 0;
      expect(await h.recycle()).toBeTrue();
      if (cleared === 'after the reload') await h.clearHistory();
      const rest = { state: done ? 'done' : 'idle', tone: 'idle', status: '', copy: false, spoken: { polite: [], alert: [] } };
      expect(finished(h)).toEqual(rest);
      await h.republish();
      expect(finished(h)).toEqual(rest);
      await h.error(message);
      expect(finished(h)).toEqual({ ...rest, tone: 'error', status: done ? 'Transcript ready' : '', copy: done && cleared === 'never',
        spoken: { polite: done ? ['Transcript ready'] : [], alert: [message] } });
      await h.advance(4_000);
      expect([h.main('data-state'), h.main('data-tone'), h.status()]).toEqual(['idle', 'idle', '']);
      expect(h.target.textContent).not.toContain(tag);
    }
  } finally { await h.cleanup(); }
}, 60_000);

test('an overlay that reloads itself before any result was named shows none (ordinary)', async () => {
  const h = await fallbackOverlay(true);
  try {
    expect(await h.recycle()).toBeTrue();
    await h.error('Shortcut is already in use.');
    expect(finished(h)).toEqual({ state: 'idle', tone: 'error', status: '', copy: false, spoken: { polite: [], alert: ['Shortcut is already in use.'] } });
  } finally { await h.cleanup(); }
}, 60_000);

// The next result behaves as if the overlay had not reloaded itself.
for (const first of ['failed fallback', 'shown fallback', 'ordinary'] as const) for (const second of ['ordinary', 'fallback'] as const)
  for (const paste of ['lands', 'fails'] as const) test(`a new result after a reload: ${first} and a History clear, then ${second}, its paste ${paste}${first === second ? ' (ordinary)' : ''}`, async () => {
  const run = async (reload: boolean) => {
    const h = await fallbackOverlay(true);
    try {
      const ordinary = second === 'ordinary', looks: unknown[] = [];
      const look = () => looks.push({ ...finished(h), pill: h.pill(), detail: h.detail() });
      h.holdDelivery();
      await h.hold();
      await h.release();
      await h.finish(0, 6, first === 'ordinary' ? 'Earlier invented words' : local, first === 'ordinary' ? { record: ordinaryRecord } : {});
      await h.deliver(0, first === 'failed fallback' ? { code: 'insertion_failed' } : undefined);
      await h.clearHistory();
      await h.advance(4_000);
      if (reload) expect(await h.recycle()).toBeTrue();
      h.spoken.polite.length = h.spoken.alert.length = 0;
      await h.hold();
      look();
      await h.release();
      await h.finish(1, 7, ordinary ? hosted : 'Copper lanterns hum', ordinary ? { record: ordinaryRecord } : {});
      look();
      await h.deliver(1, paste === 'fails' ? { code: 'insertion_failed' } : undefined);
      look();
      expect(h.pill()).toBe(!ordinary && paste === 'lands' ? `${tag} Copper lanterns hum` : undefined);
      await h.advance(4_000);
      await h.error('Shortcut is already in use.');
      look();
      await h.advance(4_000);
      await h.clearHistory();
      await h.error('Another shortcut is already in use.');
      look();
      const success = ordinary ? 'Transcript ready' : done;
      expect([...new Set(h.spoken.polite)]).toEqual(['Recording', 'Transcribing', ...(ordinary || paste === 'lands' ? [success] : [])]);
      return looks;
    } finally { await h.cleanup(); }
  };
  expect(await run(true)).toEqual(await run(false));
}, 60_000);

for (const first of ['failed fallback', 'shown fallback', 'ordinary'] as const) for (const second of ['ordinary', 'fallback'] as const)
  test(`a new result after a reload, named ahead of its own state: ${first} and a History clear, then ${second}${first === second ? ' (ordinary)' : ''}`, async () => {
  const run = async (reload: boolean) => {
    const h = await fallbackOverlay(true);
    try {
      const looks: ReturnType<typeof finished>[] = [];
      await namedAhead(h, first, second, { cleared: true, reload, async afterAnswer(arrive) {
        await arrive(2);
        await h.error('Shortcut is already in use.');
        looks.push(finished(h));
        await h.advance(4_000);
        await arrive();
        await h.error('Another shortcut is already in use.');
        looks.push(finished(h));
      } });
      expect(looks.map(({ state }) => state)).toEqual([first === 'ordinary' && second === 'ordinary' ? 'done' : 'idle', second === 'ordinary' ? 'done' : 'idle']);
      return looks;
    } finally { await h.cleanup(); }
  };
  expect(await run(true)).toEqual(await run(false));
}, 60_000);

// A command's answer can name a result to an overlay that reloads itself before the snapshots behind it arrive, the last of them
// a History clear. The new overlay reads that cleared state from native, so all it can know of the result is what was carried.
// Without the answer nothing had named the result: until a late snapshot does, the state belongs to the result before it.
for (const named of [true, false]) for (const first of ['nothing', 'failed fallback', 'shown fallback', 'ordinary'] as const) for (const second of ['ordinary', 'fallback'] as const)
  for (const snapshots of ['arrive before an error', 'arrive under an error', 'never arrive'] as const)
    test(`a reload that overtakes the snapshots of a result ${named ? 'that was named' : 'that nothing had named'}: ${first}, then ${second}, and they ${snapshots}${second === 'ordinary' && (named || !first.endsWith('fallback')) ? ' (ordinary)' : ''}`, async () => {
  const h = await fallbackOverlay(true);
  try {
    const one = 'Shortcut is already in use.', ready = 'Transcript ready', spoken = { polite: [] as string[], alert: [] as string[] };
    // Whether the finished state on screen may show, as far as the new overlay knows its owner.
    let done = named ? second === 'ordinary' : !first.endsWith('fallback');
    const check = () => {
      const error = spoken.alert.length > 0;
      if (error && done && !spoken.polite.length) spoken.polite.push(ready);
      expect(finished(h)).toEqual({ state: done ? 'done' : 'idle', tone: error ? 'error' : 'idle', status: error && done ? ready : '', copy: false, spoken });
    };
    const reload = async (arrive: (count?: number) => Promise<void>) => {
      await arrive(2);
      await h.clearHistory();
      expect(await h.recycle()).toBeTrue();
      h.spoken.polite.length = h.spoken.alert.length = 0;
      check();
      const late = async () => { await arrive(); done = second === 'ordinary'; check(); };
      if (snapshots === 'arrive before an error') await late();
      await h.error(one);
      spoken.alert.push(one);
      check();
      if (snapshots === 'arrive under an error') await late();
      await h.advance(4_000);
      expect([h.main('data-state'), h.main('data-tone'), h.status()]).toEqual(['idle', 'idle', '']);
      expect(h.target.textContent).not.toContain(tag);
    };
    await namedAhead(h, first, second, named ? { afterAnswer: reload } : { beforeAnswer: reload, async afterAnswer() {} });
  } finally { await h.cleanup(); }
}, 60_000);

test('a reload carries the owner of the held state and a newer result that was named already', async () => {
  for (const first of ['failed fallback', 'nothing'] as const) {
    const h = await fallbackOverlay(true);
    try {
      await namedAhead(h, first, 'ordinary', { async afterAnswer(arrive) {
        await arrive(2);
        expect(await h.recycle()).toBeTrue();
        const newest = { sequence: expect.any(Number), id: first === 'nothing' ? 'result-0' : 'result-1', fallback: false };
        expect(h.carried()).toEqual({ sequence: expect.any(Number), namings: first === 'nothing' ? [newest] : [{ sequence: expect.any(Number), id: 'result-0', fallback: true }, newest] });
        if (first !== 'nothing') expect(h.carried().namings[0].sequence).toBeLessThan(h.carried().namings[1].sequence);
      } });
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Two answers can run ahead of the state before the reload, while the read that the last recording started with still waits.
// An event from between the two results, a History clear, can then reach the new overlay before its first read of the native
// state settles. By the native order that state belongs to the first of the two, also if that read then fails.
for (const [first, second] of [['ordinary', 'fallback'], ['failed fallback', 'ordinary']] as const) for (const read of ['answers', 'fails'] as const)
  test(`a reload carries a result between the owner and the newest one: ${first}, then ${second} and its History clear, then ordinary${read === 'fails' ? ', and the first read fails' : ''}`, async () => {
  const h = await fallbackOverlay(true);
  try {
    const [one, two] = ['Shortcut is already in use.', 'Another shortcut is already in use.'], ready = 'Transcript ready';
    const spoken = { polite: [] as string[], alert: [] as string[] };
    const rest = (state: string) => ({ state, tone: 'idle', status: '', copy: false, spoken });
    const fails = async (message: string, state: string, copy: boolean) => {
      await h.error(message);
      spoken.alert.push(message);
      if (state === 'done') spoken.polite.push(ready);
      expect(finished(h)).toEqual({ state, tone: 'error', status: state === 'done' ? ready : '', copy, spoken });
      await h.advance(4_000);
      expect(finished(h)).toEqual(rest('idle'));
    };
    h.holdDelivery();
    await h.hold();
    await h.release();
    await h.finish(0, 6, first === 'ordinary' ? 'Earlier invented words' : local, first === 'ordinary' ? { record: ordinaryRecord } : {});
    await h.deliver(0, first === 'failed fallback' ? { code: 'insertion_failed' } : undefined);
    await h.advance(4_000);

    // The clear overtakes the event of the second result. The overlay stays at the end of the second recording.
    await h.hold();
    const arrive = h.delaySnapshots(), canceled = h.holdAnswer('cancel_transcription_job');
    const cancel = async () => { void h.runtime.cancelRecording(); await h.settle(); };
    await h.release();
    await arrive(2);
    await h.finish(1, 7, second === 'ordinary' ? hosted : local, { ...(second === 'ordinary' && { record: ordinaryRecord }), overtake: () => h.clearHistory(), beforeAnswer: cancel });
    const answer = h.holdAnswer('get_desktop_runtime_snapshot');
    void h.runtime.startRecording();
    await h.settle();
    await h.release();
    await h.finish(2, 8, 'Copper lanterns hum', { record: ordinaryRecord, beforeAnswer: cancel });
    h.spoken.polite.length = h.spoken.alert.length = 0;
    expect(finished(h)).toEqual(rest(first === 'ordinary' ? 'done' : 'idle'));

    expect(await h.recycle({ checked: true })).toBeTrue();
    h.spoken.polite.length = h.spoken.alert.length = 0;
    expect(finished(h)).toEqual(rest('idle'));
    await arrive(1);
    spoken.polite.push('Transcribing');
    expect(finished(h)).toEqual({ ...rest('transcribing'), tone: 'loading', status: 'Transcribing' });
    await arrive(1);
    const cleared = second === 'ordinary' ? 'done' : 'idle';
    expect(finished(h)).toEqual(rest(cleared));
    await fails(one, cleared, false);

    // The first read finds the state of the newest result. The events from before it change nothing anymore.
    await answer(read === 'fails' ? { message: 'invented failure' } : undefined);
    expect(finished(h)).toEqual(rest(read === 'fails' ? 'idle' : 'done'));
    await arrive();
    expect(finished(h)).toEqual(rest('done'));
    await fails(two, 'done', true);
    expect(h.target.textContent).not.toContain(tag);
    // Behind that is the list the reload carried: all three results, by rising sequence.
    expect(h.carried()).toEqual({ sequence: expect.any(Number), namings: [first !== 'ordinary', second !== 'ordinary', false].map((fallback, at) => ({ sequence: expect.any(Number), id: 'result-' + at, fallback })) });
    await canceled();
  } finally { await h.cleanup(); }
}, 60_000);

// The event of a History clear can still be on its way when a newer result has moved the state past it. The old overlay would
// not go back to that cleared state, and neither does the new one, although its own first read has not answered yet.
for (const [first, second] of [['failed fallback', 'ordinary'], ['ordinary', 'fallback']] as const)
  test(`a reload does not go back to a state from before the one it held: the History clear of ${first === 'ordinary' ? 'an ordinary result' : 'a failed fallback'}, then ${second === 'ordinary' ? 'an ordinary result' : 'a canceled fallback'}`, async () => {
  const h = await fallbackOverlay(true);
  try {
    const [one, two] = ['Shortcut is already in use.', 'Another shortcut is already in use.'], ready = 'Transcript ready';
    const spoken = { polite: [] as string[], alert: [] as string[] }, state = second === 'ordinary' ? 'done' : 'idle';
    const rest = (state: string) => ({ state, tone: 'idle', status: '', copy: false, spoken });
    h.holdDelivery();
    await h.hold();
    await h.release();
    await h.finish(0, 6, first === 'ordinary' ? 'Earlier invented words' : local, first === 'ordinary' ? { record: ordinaryRecord } : {});
    await h.deliver(0, first === 'failed fallback' ? { code: 'insertion_failed' } : undefined);
    await h.advance(4_000);

    // From here only the answers of commands arrive. The one of the second result, or of its cancel, passes the clear.
    const arrive = h.delaySnapshots();
    await h.clearHistory();
    await h.hold();
    await h.release();
    await h.finish(1, 7, second === 'ordinary' ? hosted : local, second === 'ordinary' ? { record: ordinaryRecord }
      : { async beforeAnswer() { void h.runtime.cancelRecording(); await h.settle(); } });
    if (second === 'ordinary') await h.deliver(1);
    await h.advance(4_000);
    h.spoken.polite.length = h.spoken.alert.length = 0;
    expect(finished(h)).toEqual(rest('idle'));

    const answer = h.holdAnswer('get_desktop_runtime_snapshot');
    expect(await h.recycle({ checked: true })).toBeTrue();
    h.spoken.polite.length = h.spoken.alert.length = 0;
    expect(finished(h)).toEqual(rest('idle'));
    await arrive(1);
    expect(finished(h)).toEqual(rest('idle'));
    await h.error(one);
    spoken.alert.push(one);
    expect(finished(h)).toEqual({ ...rest('idle'), tone: 'error' });
    await h.advance(4_000);
    expect(finished(h)).toEqual(rest('idle'));

    // The first read finds the state of the second result again, and the other late events change nothing.
    await answer();
    expect(finished(h)).toEqual(rest(state));
    await arrive();
    expect(finished(h)).toEqual(rest(state));
    await h.error(two);
    spoken.alert.push(two);
    if (state === 'done') spoken.polite.push(ready);
    expect(finished(h)).toEqual({ state, tone: 'error', status: state === 'done' ? ready : '', copy: state === 'done', spoken });
    await h.advance(4_000);
    expect(finished(h)).toEqual(rest('idle'));
    expect(h.target.textContent).not.toContain(tag);
    // Behind that is the sequence of the held state. The results alone hold nothing of the one that was cleared.
    expect(h.carried()).toEqual({ sequence: expect.any(Number), namings: [{ sequence: expect.any(Number), id: 'result-1', fallback: second === 'fallback' }] });
  } finally { await h.cleanup(); }
}, 60_000);

// Sixteen canceled dictations are named ahead of the state, while the read that the first of them started with waits.
test('of more than 16 results a reload carries the first and the 15 newest, and the next overlay takes them', async () => {
  const h = await fallbackOverlay(true);
  try {
    const cancel = async () => { void h.runtime.cancelRecording(); await h.settle(); };
    h.holdDelivery();
    await h.hold();
    await h.release();
    await h.finish(0, 6, local);
    await h.deliver(0, { code: 'insertion_failed' });
    await h.advance(4_000);
    const arrive = h.delaySnapshots(), answer = h.holdAnswer('get_desktop_runtime_snapshot');
    h.holdAnswer('cancel_transcription_job');
    for (let at = 1; at <= 16; at++) {
      void h.runtime.startRecording();
      await h.settle();
      await h.release();
      await h.finish(at, 6 + at, 'Invented words ' + at, { record: ordinaryRecord, beforeAnswer: cancel });
    }
    expect(await h.recycle()).toBeTrue();
    const { sequence, namings } = h.carried();
    expect(namings.map(({ id, fallback }: { id: string; fallback: boolean }) => [id, fallback]))
      .toEqual([['result-0', true], ...Array.from({ length: 15 }, (_, at) => ['result-' + (at + 2), false])]);
    expect(namings[0].sequence).toBeLessThanOrEqual(sequence);
    expect(namings[1].sequence).toBeGreaterThan(sequence);
    expect(Object.values({ ...h.window.sessionStorage }).join()).not.toContain('Invented');
    // All of them count in the next overlay, which reads the state of the last one.
    await answer();
    await arrive();
    expect(finished(h).state).toBe('done');
    expect(await h.recycle()).toBeTrue();
    expect(h.carried().namings).toEqual(namings.slice(-1));
  } finally { await h.cleanup(); }
}, 60_000);

// A command can answer long after native sent its result. By then a newer dictation may have finished.
for (const kind of ['fallback with a notice', 'fallback without a notice', 'ordinary'] as const) test(`the late answer of an older dictation of the other kind leaves the newest result as it is after a History clear (${kind})`, async () => {
  const h = await fallbackOverlay(true);
  try {
    const ordinary = kind === 'ordinary', noticed = kind === 'fallback with a notice';
    h.holdDelivery();
    await h.hold();
    await h.job('transcribing', 6);
    await h.release();
    const state = ordinary ? 'done' : 'idle';
    await h.finish(0, 6, 'Earlier invented words', { ...(!ordinary && { record: ordinaryRecord }), async beforeAnswer() {
      await h.hold();
      await h.job('transcribing', 7);
      if (noticed) await h.job('fallback_pending', 7);
      await h.release();
      await h.finish(1, 7, ordinary ? hosted : local, ordinary ? { record: ordinaryRecord } : {});
      await h.clearHistory();
      expect(h.main('data-state')).toBe(state);
    } });
    const polite = ['Recording', 'Transcribing', 'Recording', noticed ? notice : 'Transcribing', ...(ordinary ? ['Transcript ready'] : [])];
    expect([h.main('data-state'), h.status()]).toEqual([state, ordinary ? 'Transcript ready' : noticed ? notice : '']);
    expect(h.spoken).toEqual({ polite, alert: [] });
    await h.deliver(0);
    await h.deliver(1, { code: 'insertion_failed' });
    expect([h.main('data-state'), h.main('data-tone'), h.status()]).toEqual([state, 'error', ordinary ? 'Transcript ready' : '']);
    await h.advance(4_000);
    expect([h.main('data-state'), h.main('data-tone')]).toEqual(['idle', 'idle']);
    expect(h.spoken).toEqual({ polite, alert: ['Transcript could not be pasted.'] });
    expect(h.target.textContent).not.toContain(tag);
  } finally { await h.cleanup(); }
}, 60_000);

// Native no longer names a dictation that finishes after a newer one, so its completion replaces nothing.
test('an older fallback that finishes after a newer ordinary result leaves that result as it is, also after a History clear', async () => {
  const h = await fallbackOverlay(true);
  try {
    h.holdDelivery();
    await h.hold();
    await h.release();
    await h.job('transcribing', 6);
    await h.hold();
    await h.release();
    await h.job('transcribing', 7);
    await h.finish(1, 7, hosted, { record: ordinaryRecord });
    await h.clearHistory();
    await h.finish(0, 6, local);
    h.spoken.polite.length = 0;
    expect(h.main('data-state')).toBe('done');
    await h.error('Shortcut is already in use.');
    expect(h.spoken).toEqual({ polite: ['Transcript ready'], alert: ['Shortcut is already in use.'] });
    expect(h.target.textContent).not.toContain(tag);
  } finally { await h.cleanup(); }
}, 60_000);

async function recover(h: Awaited<ReturnType<typeof fallbackOverlay>>) {
  await h.click('.matrix-shell');
  await h.click('.recover-history');
  await h.click('.collapse-button');
}

test('recovering an interrupted recording shows its fallback, then keeps the recovery messages', async () => {
  // The provider had either heard a piece already, so the job goes on, or the recovery starts the first job.
  for (const started of [true, false]) for (const saved of [true, false]) {
    const h = await fallbackOverlay(true);
    try {
      await h.hold();
      if (started) await h.job('transcribing', 7);
      await h.draft(0, hosted);
      await h.interrupt();
      const interrupted = 'Interrupted · Open to recover · 60s';
      expect(h.pill()).toBe(interrupted);
      for (const state of ['fallback_pending', 'fallback_running']) await h.job(state, 7);
      expect(h.pill()).toBe(interrupted);
      expect(h.spoken.polite).not.toContain(notice);

      await recover(h);
      await h.job('fallback_running', 6);
      expect(h.pill()).toBeUndefined();
      if (!started) await h.job('transcribing', 7);
      await h.job('fallback_running', 7);
      expect([started, saved, h.pill(), h.main('data-tone')]).toEqual([started, saved, notice, 'loading']);

      await h.finish(0, 7, local, { saved, historyOnly: true });
      expect(h.pill()).toBe(saved ? 'Recovered to History' : 'Not saved · Open to read');
      if (!saved) {
        await h.click('.matrix-shell');
        expect(h.detail()).toContain('History not saved');
        expect(h.target.querySelector<HTMLTextAreaElement>('.detail textarea')!.value).toBe(local);
        const dismiss = h.target.querySelector<HTMLButtonElement>('[aria-label="Dismiss unsaved transcript"]')!;
        expect(h.window.document.activeElement).toBe(dismiss);
        await h.click('[aria-label="Dismiss unsaved transcript"]');
        await h.click('.collapse-button');
      } else await h.advance(4_000);
      for (const state of ['transcribing', 'fallback_pending', 'fallback_running']) await h.job(state, 7);
      expect([h.pill(), h.main('data-tone')]).toEqual([undefined, 'idle']);
      expect(h.spoken.polite.filter(text => text === notice)).toHaveLength(1);
      expect(h.spoken.polite).not.toContain(done);
      expect(h.spoken.polite).not.toContain('Transcript ready');
      expect(h.spoken.alert).toEqual([]);
      expect(h.target.textContent).not.toContain(tag);
      expect(h.commands).not.toContain('deliver_transcript');
    } finally { await h.cleanup(); }
  }
}, 120_000);

test('a fallback that fails while an interrupted recording is recovered states its outcome', async () => {
  const retry = { token: 'claim', expiresInMs: 60_000, destinationEpoch: 0, fallback: true };
  for (const [error, message] of [
    [{ fallback: 'unavailable' }, 'Local fallback unavailable. Check Transcription.'],
    [{ fallback: 'failed', recovery: retry }, 'Local failed · Open to retry · 60s']
  ] as const) {
    const h = await fallbackOverlay(true);
    try {
      await h.hold();
      await h.job('transcribing', 7);
      await h.interrupt();
      await recover(h);
      await h.job('fallback_running', 7);
      expect(h.pill()).toBe(notice);
      await h.fail(0, 7, error);
      expect(h.pill()).toBe(message);
      expect(h.spoken.alert).toHaveLength(1);
      expect(h.spoken.polite).not.toContain(done);
    } finally { await h.cleanup(); }
  }
}, 60_000);

test('cancel or a newer recording ends the fallback notice of a recovery', async () => {
  for (const end of ['cancel', 'replaced after', 'replaced before']) {
    const h = await fallbackOverlay(true);
    try {
      await h.hold();
      await h.job('transcribing', 7);
      await h.interrupt();
      const first = { intentId: h.intent(), sessionId: h.session() };
      if (end === 'replaced before') {
        await h.hold();
        await h.job('transcribing', 8);
        await h.release();
      }
      await recover(h);
      if (end === 'replaced after') await h.hold();
      if (end === 'cancel') {
        await h.job('fallback_running', 7);
        expect(h.pill()).toBe(notice);
        await h.click('.matrix-shell');
        await h.click('.cancel-job');
        await h.click('.collapse-button');
      }
      for (const state of ['fallback_pending', 'fallback_running']) await h.job(state, 7, first);
      expect([end, h.pill()]).toEqual([end, undefined]);
      expect(h.spoken.polite.filter(text => text === notice)).toHaveLength(end === 'cancel' ? 1 : 0);
    } finally { await h.cleanup(); }
  }
}, 60_000);

test('a fallback state that arrives before any job started leaves the Hosted words and later partials alone', async () => {
  const h = await fallbackOverlay(true);
  try {
    await h.hold();
    await h.elapsed(1_000);
    await h.draft(0, hosted);
    for (const state of ['fallback_pending', 'fallback_running']) {
      await h.job(state, 6);
      expect([state, h.pill()]).toEqual([state, hosted]);
    }
    await h.job('transcribing', 7);
    await h.draft(1, 'keeps going');
    expect(h.pill()).toBe(`${hosted} keeps going`);
    expect(h.spoken.polite).toEqual(['Recording']);
    await h.job('fallback_running', 7);
    expect(h.pill()).toBe(notice);
  } finally { await h.cleanup(); }
}, 60_000);

test('a fallback canceled while an older recovery runs stays over when that recovery settles and errors come and go', async () => {
  const h = await fallbackOverlay(true);
  try {
    h.holdDelivery();
    await h.hold();
    await h.interrupt();
    await recover(h);
    await h.job('transcribing', 6);
    h.spoken.polite.length = 0;
    await h.hold();
    await h.job('transcribing', 7);
    await h.job('fallback_pending', 7);
    await h.release();
    await h.finish(1, 7, local);
    void h.runtime.cancelRecording();
    await h.settle();
    await h.finish(0, 6, 'Earlier invented words', { historyOnly: true, record: { fallbackFrom: undefined } });
    expect(h.main('data-state')).toBe('idle');
    await h.advance(4_000);
    for (const message of ['Shortcut is already in use.', 'Another shortcut is already in use.']) {
      await h.error(message);
      expect([message, h.pill(), h.main('data-tone'), h.main('data-state')]).toEqual([message, undefined, 'error', 'idle']);
      expect(h.target.querySelector('.detail-actions button')).toBeNull();
      expect(h.target.textContent).not.toContain(local);
      await h.advance(4_000);
      expect([message, h.main('data-tone'), h.main('data-state')]).toEqual([message, 'idle', 'idle']);
    }
    expect(h.spoken).toEqual({ polite: ['Recording', notice, 'Recovered to History'],
      alert: ['Shortcut is already in use.', 'Another shortcut is already in use.'] });
  } finally { await h.cleanup(); }
}, 60_000);

// Native gives a recording that was canceled before any speech no outcome of its own, so it settles on the earlier result.
for (const kind of ['fallback', 'ordinary']) test(`a recording canceled at once over older work brings back an ordinary result, never the fallback it replaced (${kind})`, async () => {
  for (const newer of ['starts before the result', 'starts after the result']) {
    const h = await fallbackOverlay(true);
    try {
      h.holdDelivery();
      await h.hold();
      await h.interrupt();
      await recover(h);
      await h.job('transcribing', 6);
      await h.hold();
      await h.release();
      const finish = () => h.finish(1, 7, local, kind === 'ordinary' ? { record: { fallbackFrom: undefined } } : {});
      if (newer === 'starts after the result') await finish();
      await h.hold();
      if (newer === 'starts before the result') await finish();
      void h.runtime.cancelRecording();
      await h.settle();
      await h.finish(0, 6, 'Earlier invented words', { historyOnly: true, record: { fallbackFrom: undefined } });
      await h.deliver(0);
      await h.advance(4_000);
      h.spoken.polite.length = 0;
      await h.error('Shortcut is already in use.');
      const ordinary = kind === 'ordinary';
      expect([kind, newer, h.main('data-state'), h.spoken.polite, h.target.querySelector('.detail-actions button')?.textContent])
        .toEqual([kind, newer, ordinary ? 'done' : 'idle', ordinary ? ['Transcript ready'] : [], ordinary ? 'Copy' : undefined]);
      expect(h.target.textContent).not.toContain(tag);
    } finally { await h.cleanup(); }
  }
}, 60_000);

// The same recording after the result was delivered and its History record cleared: no snapshot names the result anymore.
for (const kind of ['ordinary', 'fallback'] as const) test(`an error after older work settled announces a delivered result again after a History clear and a recording canceled at once, unless it is a fallback (${kind})`, async () => {
  const h = await fallbackOverlay(true);
  try {
    const ordinary = kind === 'ordinary';
    h.holdDelivery();
    await h.hold();
    await h.interrupt();
    await recover(h);
    await h.job('transcribing', 6);
    await h.hold();
    await h.job('transcribing', 7);
    if (!ordinary) await h.job('fallback_pending', 7);
    await h.release();
    await h.finish(1, 7, ordinary ? hosted : local, ordinary ? { record: { fallbackFrom: undefined } } : {});
    await h.deliver(0);
    await h.clearHistory();
    await h.hold();
    void h.runtime.cancelRecording();
    await h.settle();
    await h.finish(0, 6, 'Earlier invented words', { historyOnly: true, record: { fallbackFrom: undefined } });
    await h.advance(4_000);
    h.spoken.polite.length = 0;
    await h.error('Shortcut is already in use.');
    expect([h.main('data-state'), h.main('data-tone'), h.spoken])
      .toEqual([ordinary ? 'done' : 'idle', 'error', { polite: ordinary ? ['Transcript ready'] : [], alert: ['Shortcut is already in use.'] }]);
    await h.advance(4_000);
    expect([h.main('data-state'), h.main('data-tone')]).toEqual(['idle', 'idle']);
  } finally { await h.cleanup(); }
}, 60_000);

// Every order of the events that can decide the result of a dictation, while an older one may still run.
// A replacing recording has speech and goes on. A tapped one is canceled before any speech, which replaces no result.
// The clear sits before, between or after the two other moments: the older work settles, the newer dictation ends.
// Or it follows the result at once and overtakes the snapshot that names it, which then arrives as an old one.
const orders = [
  { older: 'no older work', first: 'the end', clears: ['never', 'ahead of the result', 'before the end', 'after the end'] },
  { older: 'a queued older job', first: 'the older work', clears: ['never', 'ahead of the result', 'before both', 'in between', 'after both'] },
  { older: 'a queued older job', first: 'the end', clears: ['never', 'ahead of the result', 'before both', 'in between', 'after both'] },
  { older: 'an older recovery', first: 'the older work', clears: ['never', 'ahead of the result', 'before both', 'in between', 'after both'] },
  { older: 'an older recovery', first: 'the end', clears: ['never', 'ahead of the result', 'before both', 'in between', 'after both'] }
] as const;
const cells = (['fallback', 'ordinary'] as const).flatMap(kind => orders.flatMap(({ older, first, clears }) =>
  (['delivered', 'failed', 'canceled', 'replaced', 'tapped'] as const).flatMap(end => clears.flatMap(clear =>
    (['none', 'expired', 'visible'] as const).map(error => ({ kind, older, first, end, clear, error }))))))
  // The queue starts no delivery before the older job settled, so none can succeed or fail before that.
  .filter(({ older, first, end }) => !(older === 'a queued older job' && first === 'the end' && (end === 'delivered' || end === 'failed')));

for (const cell of cells) test(`order: ${cell.kind}, ${cell.older}, ${cell.first} first, ${cell.end}, History cleared ${cell.clear}, unrelated error ${cell.error}`, async () => {
  const { kind, older, first, end, clear, error } = cell;
  const fallback = kind === 'fallback', recovery = older === 'an older recovery', running = older !== 'no older work';
  const words = fallback ? local : hosted, unrelated = 'Shortcut is already in use.', later = 'Another shortcut is already in use.';
  const h = await fallbackOverlay(true);
  const copy = () => [...h.target.querySelectorAll('.detail-actions button')].some(button => button.textContent === 'Copy');
  const look = () => ({ pill: h.pill(), tone: h.main('data-tone'), copy: copy(), state: h.main('data-state'),
    text: h.target.textContent!.includes(words), tag: h.target.textContent!.includes(tag) });
  try {
    h.holdDelivery();
    if (running) {
      await h.hold();
      if (recovery) { await h.interrupt(); await recover(h); } else await h.release();
      await h.job('transcribing', 6);
      h.spoken.polite.length = 0;
    }
    await h.hold();
    await h.job('transcribing', 7);
    if (fallback) await h.job('fallback_pending', 7);
    await h.release();
    if (fallback) await h.job('fallback_running', 7);
    const job = running ? 1 : 0;
    await h.finish(job, 7, words, { ...(!fallback && { record: ordinaryRecord }),
      ...(clear === 'ahead of the result' && { overtake: h.clearHistory }) });

    const delivery = older === 'a queued older job' ? 1 : 0;
    async function endNewer() {
      if (error !== 'none') await h.error(unrelated);
      if (error === 'expired') await h.advance(4_000);
      if (end === 'delivered') await h.deliver(delivery);
      if (end === 'failed') await h.deliver(delivery, { code: 'insertion_failed' });
      if (end === 'canceled') { void h.runtime.cancelRecording(); await h.settle(); }
      if (end === 'replaced') { await h.hold(); await h.speak(); }
      if (end === 'tapped') { await h.hold(); void h.runtime.cancelRecording(); await h.settle(); }
    }
    async function settleOlder() {
      if (!running) return;
      await h.finish(0, 6, 'Earlier invented words', { historyOnly: recovery,
        record: { providerId: defaultSettings.providerId, fallbackFrom: undefined } });
      if (!recovery) await h.deliver(0);
      // Its own message would cover the result.
      else if (first === 'the older work') await h.advance(4_000);
    }
    const [one, two] = first === 'the end' ? [endNewer, settleOlder] : [settleOlder, endNewer];
    if (clear === 'before both' || clear === 'before the end') await h.clearHistory();
    await one();
    if (clear === 'in between') await h.clearHistory();
    await two();
    if (clear === 'after both' || clear === 'after the end') await h.clearHistory();
    const atEnd = look();

    // Later moments bring nothing back: time, a delivery that settles late, a copy of the native state, another error.
    await h.advance(5_000);
    const atRest = look();
    if (end !== 'delivered' && end !== 'failed' && h.deliveries[delivery]) await h.deliver(delivery);
    await h.republish();
    await h.error(later);
    const underLaterError = look();
    await h.advance(4_000);
    expect({ atEnd, atRest, underLaterError, last: look(), spoken: h.spoken }).toEqual(expectedOrder(cell));
  } finally { await h.cleanup(); }
  expect(h.timers.size).toBe(0);
}, 60_000);

// A fallback counts as finished only once its own delivery succeeded. An ordinary result shows and announces itself as it
// did before Echo had a fallback: these values were read from the overlay of commit 927c645 in the same cells.
function expectedOrder({ kind, older, first, end, clear, error }: typeof cells[number]) {
  const ready = 'Transcript ready', recovered = 'Recovered to History';
  const fallback = kind === 'fallback', recovery = older === 'an older recovery', running = older !== 'no older work';
  // Nothing older runs anymore when the dictation ends.
  const settled = !running || first === 'the older work';
  const replaced = end === 'replaced', tapped = end === 'tapped', taken = replaced || tapped;
  const cleared = clear !== 'never', overtaken = clear === 'ahead of the result', clearedLast = clear.startsWith('after');
  const clearedBeforeEnd = cleared && !clearedLast && (settled || clear !== 'in between');
  const pasted = end === 'delivered' || end === 'failed';
  // Native changes the History record of a paste, unless the user cleared it. Then also a paste that lands fails.
  const reported = pasted && !clearedBeforeEnd;
  const failed = end === 'failed' || (end === 'delivered' && clearedBeforeEnd);
  // Each change that native sends while older work runs ends a visible error.
  const errorAtEnd = !taken && (settled ? failed || error === 'visible'
    : clear !== 'in between' && (failed || (error === 'visible' && !reported)));
  const shown = fallback && end === 'delivered' && !failed && (settled ? error !== 'visible' : clear !== 'in between');
  // A completion opens the four seconds of an ordinary result only while the native state names it.
  const completes = !fallback && !running && !overtaken;
  const readyAtEnd = completes && error === 'none' && !taken && !failed;
  // An expired error takes a finished result with it, until native sends the state again.
  const expired = settled && error === 'expired' && !reported && !clearedLast;

  const polite = ['Recording', fallback ? notice : 'Transcribing'];
  let announced = completes;
  if (announced) polite.push(ready);
  const underError = () => { if (!fallback && !announced) polite.push(ready); announced = true; };
  if (recovery && settled) polite.push(recovered);
  if (settled && error !== 'none') { underError(); announced = error === 'visible'; }
  if (settled && failed && !expired) underError();
  if (shown) polite.push(done);
  if (taken) polite.push('Recording');
  // The older work is what the overlay shows again.
  if (tapped && !settled) polite.push('Transcribing');
  if (!settled && errorAtEnd) underError();
  if (recovery && !settled && !replaced) polite.push(recovered);
  // A canceled recording that never had speech leaves its own error, except over older work.
  const native = replaced ? 'recording' : tapped && settled ? 'error' : fallback ? 'idle' : 'done';
  if (native === 'done') polite.push(ready);

  const covered = recovery && !settled && !replaced;
  const state = shown ? 'done' : !taken && expired ? 'idle' : native;
  const message = errorAtEnd || readyAtEnd || shown;
  const rest = { pill: undefined, tone: replaced ? 'active' : 'idle', copy: false, text: false, tag: false };
  return {
    atEnd: { ...rest, state, pill: covered ? recovered : shown ? `${tag} ${local}` : undefined,
      tone: errorAtEnd ? 'error' : message ? 'success' : rest.tone,
      copy: message && state === 'done' && !cleared, text: shown ? !covered : readyAtEnd && !cleared, tag: shown && !covered },
    atRest: { ...rest, state: message ? 'idle' : state },
    underLaterError: { ...rest, state: native, tone: 'error', copy: native === 'done' && !cleared },
    last: { ...rest, state: replaced ? 'recording' : 'idle' },
    spoken: { polite, alert: [...(error === 'none' ? [] : ['Shortcut is already in use.']),
      ...(failed ? [end === 'failed' ? 'Transcript could not be pasted.' : 'The transcript could not be saved.'] : []),
      'Another shortcut is already in use.'] }
  };
}

const correctionTexts = { timeout: 'AI Correction timed out', skipped: 'AI Correction skipped' } as const;

// Keep: the user can read for four seconds why the text was not corrected. A screen reader hears it once and politely, and the
// focus stays where it was.
test('a correction notice shows for four seconds', async () => {
  for (const reducedMotion of [false, true]) {
    for (const kind of ['timeout', 'skipped'] as const) {
      const h = await fallbackOverlay(reducedMotion);
      const shown = correctionTexts[kind];
      try {
        await h.hold();
        await h.job('transcribing', 7);
        await h.draft(0, hosted);
        await h.advance(1_000);
        await h.release();
        const focus = h.window.document.activeElement;
        await h.finish(0, 7, hosted, { record: ordinaryRecord, correctionNotice: kind });
        expect(h.pill()).toBe(shown);
        expect(h.target.querySelector('[data-transcription-notice]')?.classList.contains('system-message')).toBeTrue();
        await h.advance(3_800);
        expect(h.pill()).toBe(shown);
        expect(h.spoken.polite.filter(text => text === shown)).toEqual([shown]);
        expect(h.window.document.activeElement === focus).toBeTrue();
        await h.click('.matrix-shell');
        expect(h.detail()).toBe(shown);
        await h.click('.collapse-button');
        await h.advance(1_000);
        expect([h.pill(), h.main('data-tone'), h.main('data-morph-phase')]).toEqual([undefined, 'idle', 'resting']);
        expect(h.spoken.alert).toEqual([]);
      } finally { await h.cleanup(); }
      expect(h.timers.size).toBe(0);
    }
  }
}, 60_000);

// Keep: where the text came from and that it was not saved both matter more. Each keeps its own time.
test('a correction notice waits for the fallback tag and for the History error', async () => {
  for (const saved of [true, false]) {
    const h = await fallbackOverlay(true);
    try {
      await h.hold();
      await h.release();
      await h.finish(0, 7, local, { saved, correctionNotice: 'timeout', ...(!saved && { record: ordinaryRecord }) });
      const first = h.pill();
      if (saved) expect(first).toBe(`${tag} ${local}`);
      else expect([h.main('data-tone'), h.spoken.alert.length]).toEqual(['error', 1]);
      await h.advance(3_900);
      expect(h.pill()).toBe(first!);
      await h.advance(200);
      expect(h.pill()).toBe(correctionTexts.timeout);
      await h.advance(4_000);
      expect(h.pill()).toBeUndefined();
      expect(h.spoken.polite.filter(text => text === correctionTexts.timeout)).toHaveLength(1);
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Keep: a delivered fallback cannot show its tag while an older recovery runs. The correction notice waits for it even when no
// switch was announced, and has its turn also when History was cleared and the tag never shows.
test('a correction notice waits for a fallback tag that an older recovery holds back', async () => {
  const shown = correctionTexts.timeout;
  for (const cleared of [false, true]) {
    const h = await fallbackOverlay(true);
    try {
      await h.hold();
      await h.interrupt();
      await recover(h);
      await h.hold();
      await h.release();
      h.spoken.polite.length = 0;
      await h.finish(1, 7, local, { correctionNotice: 'timeout' });
      await h.advance(5_000);
      expect([cleared, h.pill(), h.spoken.polite]).toEqual([cleared, undefined, []]);
      if (cleared) await h.clearHistory();
      await h.finish(0, 6, 'Earlier invented words', { record: ordinaryRecord, historyOnly: true });
      // Without a tag to wait for, the notice starts as the older job settles. The recovery message then takes its place.
      const before = [cleared ? shown : done, 'Recovered to History'];
      expect([cleared, h.pill(), h.spoken.polite]).toEqual([cleared, 'Recovered to History', before]);
      await h.advance(4_000);
      expect([cleared, h.pill(), h.spoken.polite]).toEqual([cleared, shown, [...before, shown]]);
      await h.advance(9_000);
      expect([cleared, h.pill(), h.spoken.polite]).toEqual([cleared, undefined, [...before, shown]]);
    } finally { await h.cleanup(); }
    expect(h.timers.size).toBe(0);
  }
}, 60_000);

// Keep: the notice says that a text arrived without its correction, so there is none before the text has arrived, and none
// when it never does.
test('a correction notice needs a finished delivery', async () => {
  for (const outcome of ['pasted', 'failed', 'canceled', 'superseded'] as const) {
    const h = await fallbackOverlay(true);
    try {
      h.holdDelivery();
      await h.hold();
      await h.release();
      await h.finish(0, 7, local, { record: ordinaryRecord, correctionNotice: 'skipped' });
      await h.advance(5_000);
      expect(h.pill()).toBeUndefined();
      if (outcome === 'canceled') { void h.runtime.cancelRecording(); await h.settle(); }
      if (outcome === 'superseded') await h.hold();
      await h.deliver(0, outcome === 'failed' ? { code: 'insertion_failed' } : undefined);
      expect([outcome, h.pill()]).toEqual([outcome, outcome === 'pasted' ? correctionTexts.skipped : undefined]);
      await h.advance(9_000);
      const spoken = h.spoken.polite.filter(text => text === correctionTexts.skipped);
      expect([outcome, spoken.length]).toEqual([outcome, outcome === 'pasted' ? 1 : 0]);
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Keep: jobs overlap, so an older one can finish after the newest. Neither its text nor its recovery takes the notice of the
// newest text away, and its own notice is about a text the user has moved on from.
test('an older job that finishes last leaves the notice of the newest dictation', async () => {
  const shown = correctionTexts.timeout;
  for (const older of ['queued', 'recovery'] as const) {
    const h = await fallbackOverlay(true);
    try {
      await h.hold();
      if (older === 'recovery') {
        await h.interrupt();
        await h.click('.matrix-shell');
        await h.click('.recover-history');
        await h.click('.collapse-button');
      } else await h.release();
      await h.hold();
      await h.release();
      await h.finish(1, 7, hosted, { record: ordinaryRecord, correctionNotice: 'timeout' });
      expect([older, h.pill()]).toEqual([older, older === 'queued' ? undefined : shown]);
      await h.advance(1_000);
      await h.finish(0, 6, 'Earlier invented words', { record: ordinaryRecord, correctionNotice: 'skipped', historyOnly: older === 'recovery' });
      if (older === 'recovery') {
        expect(h.pill()).toBe('Recovered to History');
        await h.advance(4_000);
      }
      expect([older, h.pill()]).toEqual([older, shown]);
      await h.advance(4_000);
      expect([older, h.pill()]).toEqual([older, undefined]);
      // A notice that had its time does not come back.
      await h.advance(9_000);
      expect(h.spoken.polite.filter(text => text === shown)).toHaveLength(older === 'queued' ? 1 : 2);
      expect(h.spoken.polite).not.toContain(correctionTexts.skipped);
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Keep: whoever turned the model off, switched it or lost its key does not hear about it anymore, whether that happens before
// native answers, before the paste, behind another message or on screen. A later activation keeps its own notices.
test('a correction notice ends with the activation of its model', async () => {
  const shown = correctionTexts.timeout;
  for (const moment of ['before the answer', 'before the paste', 'behind an error', 'on screen'] as const) {
    const h = await fallbackOverlay(true);
    const spoken = () => h.spoken.polite.filter(text => text === shown).length;
    try {
      if (moment === 'before the paste') h.holdDelivery();
      await h.hold();
      await h.release();
      if (moment === 'before the answer') await h.endCorrection(4);
      await h.finish(0, 7, hosted, { saved: moment !== 'behind an error', record: ordinaryRecord, correctionNotice: 'timeout', correctionActivation: 4 });
      if (moment !== 'before the answer') {
        // The end of an earlier activation says nothing about this one.
        await h.endCorrection(3);
        expect([moment, h.pill() === shown]).toEqual([moment, moment === 'on screen']);
        await h.endCorrection(4);
      }
      if (moment === 'before the paste') await h.deliver(0);
      expect([moment, h.pill() === shown]).toEqual([moment, false]);
      await h.advance(9_000);
      expect([moment, spoken()]).toEqual([moment, moment === 'on screen' ? 1 : 0]);

      await h.hold();
      await h.release();
      await h.finish(1, 8, hosted, { record: ordinaryRecord, correctionNotice: 'timeout', correctionActivation: 5 });
      if (moment === 'before the paste') await h.deliver(1);
      // A late report of the earlier end leaves it alone too.
      await h.endCorrection(4);
      expect([moment, h.pill()]).toEqual([moment, shown]);
    } finally { await h.cleanup(); }
  }
}, 60_000);

test('the end of the activation of a frozen edit takes that edit and leaves the notice of a newer activation', async () => {
  const h = await fallbackOverlay();
  const edited = 'Rejected provider drafts';
  // The stop keeps only words that have been on screen.
  const node = h.window.HTMLElement.prototype;
  Object.defineProperties(node, { clientHeight: { get: () => 36 }, clientWidth: { get: () => 296 }, offsetHeight: { get: () => 18 } });
  node.getBoundingClientRect = () => ({ left: 0, top: 0, width: 40, height: 18, bottom: 18, right: 40, x: 0, y: 0, toJSON() {} }) as any;
  try {
    await h.hold();
    await h.job('transcribing', 7);
    await h.speak();
    await h.snapshot(1, hosted, { revision: 1 });
    await h.snapshot(2, edited, { revision: 1, activation: 4 });
    await h.advance(1_000);
    h.frame(1_000);
    await h.release();
    expect(h.pill()).toBe(edited);
    await h.finish(0, 7, hosted, { record: ordinaryRecord, correctionNotice: 'timeout', correctionActivation: 5 });
    expect(h.pill()).toBe(edited);
    await h.endCorrection(4);
    expect(h.pill()).toBe(correctionTexts.timeout);
    expect(h.target.textContent).not.toContain(edited);
    await h.endCorrection(5);
    expect(h.pill()).toBeUndefined();
  } finally { await h.cleanup(); }
}, 60_000);

// Keep: the user has the text although History could not note how it arrived. They hear of that error first and then why the
// text was not corrected. Neither is pasted, reported or said again.
test('a correction notice follows the error of a delivery that History could not note', async () => {
  const shown = correctionTexts.timeout;
  for (const next of ['nothing', 'a recording'] as const) {
    const h = await fallbackOverlay(true);
    try {
      h.holdDelivery();
      await h.hold();
      await h.release();
      await h.finish(0, 7, hosted, { record: ordinaryRecord, correctionNotice: 'timeout' });
      await h.clearHistory();
      await h.deliver(0);
      expect([h.main('data-tone'), h.pill()]).toEqual(['error', undefined]);
      expect(h.spoken.alert).toEqual(['The transcript could not be saved.']);
      if (next === 'a recording') await h.hold();
      await h.advance(3_900);
      expect(h.pill()).toBeUndefined();
      await h.advance(200);
      expect([next, h.pill()]).toEqual([next, next === 'nothing' ? shown : undefined]);
      await h.advance(9_000);
      expect(h.spoken.polite.filter(text => text === shown)).toHaveLength(next === 'nothing' ? 1 : 0);
      expect(h.spoken.alert).toHaveLength(1);
      for (const command of ['deliver_transcript', 'report_transcript_delivery']) {
        expect([command, h.commands.filter(name => name === command).length]).toEqual([command, 1]);
      }
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Keep: the user pressed Copy and has nothing to paste, so they see that and not the older notice, also when it still waited.
test('a failed manual Copy replaces the correction notice', async () => {
  for (const waiting of [false, true]) {
    const h = await fallbackOverlay(true);
    try {
      const answerCopy = h.holdAnswer('copy_transcript');
      await h.hold();
      await h.release();
      await h.finish(0, 7, local, { ...(!waiting && { record: ordinaryRecord }), correctionNotice: 'timeout' });
      await h.click('.matrix-shell');
      expect(h.detail()).toBe(waiting ? `Transcript ready ${tag} ${local}` : correctionTexts.timeout);
      await h.click('.detail-actions button');
      expect([waiting, h.commands.slice(-2), h.copies]).toEqual([waiting, ['get_persisted_transcript', 'copy_transcript'], [local]]);
      expect(h.spoken.alert).toEqual([]);
      await answerCopy({ code: 'clipboard_failed' });
      const failure = 'Transcript could not be copied.';
      expect([waiting, h.detail(), h.spoken.alert]).toEqual([waiting, `Error ${failure}`, [failure]]);
      await h.advance(9_000);
      expect(h.spoken.polite.filter(text => text === correctionTexts.timeout)).toHaveLength(waiting ? 0 : 1);
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Keep: a new recording ends the notice of the one before it, waiting or shown. The same notice is announced again when it is
// true again.
test('a rapid restart drops the correction notice and a repeated one is announced again', async () => {
  const h = await fallbackOverlay();
  const shown = correctionTexts.timeout;
  const announced = () => h.spoken.polite.filter(text => text === shown).length;
  try {
    await h.hold();
    await h.release();
    // The History error holds the notice back.
    await h.finish(0, 7, hosted, { saved: false, record: ordinaryRecord, correctionNotice: 'timeout' });
    expect(h.main('data-tone')).toBe('error');
    await h.hold();
    await h.advance(9_000);
    expect(announced()).toBe(0);
    await h.release();
    await h.finish(1, 8, hosted, { record: ordinaryRecord, correctionNotice: 'timeout' });
    expect([h.pill(), announced()]).toEqual([shown, 1]);
    await h.hold();
    expect(h.pill()).toBeUndefined();
    await h.release();
    await h.finish(2, 9, hosted, { record: ordinaryRecord, correctionNotice: 'timeout' });
    expect([h.pill(), announced()]).toEqual([shown, 2]);
    // An error is newer than the notice.
    await h.error('Another problem.');
    expect(h.pill()).toBeUndefined();
    // A result without a notice adds none.
    await h.hold();
    await h.release();
    await h.finish(3, 10, hosted, { record: ordinaryRecord });
    await h.advance(9_000);
    expect(announced()).toBe(2);
  } finally { await h.cleanup(); }
  expect(h.timers.size).toBe(0);
}, 60_000);

// Keep: an overlay that goes away takes a waiting notice with it.
test('disposal drops a correction notice that still waits', async () => {
  const h = await fallbackOverlay();
  try {
    await h.hold();
    await h.release();
    await h.finish(0, 7, hosted, { saved: false, record: ordinaryRecord, correctionNotice: 'timeout' });
    expect(h.main('data-tone')).toBe('error');
  } finally { await h.cleanup(); }
  expect(h.timers.size).toBe(0);
  expect(h.spoken.polite).not.toContain(correctionTexts.timeout);
}, 60_000);
