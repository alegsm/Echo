import { expect, test } from 'bun:test';
import type { HTMLButtonElement } from 'happy-dom';
import { defaultSettings } from '../src/lib/core/settings';
import type { EchoErrorCode, EchoSnapshot, PreviewCorrections } from '../src/lib/core/types';
import { createDesktopRuntime } from '../src/lib/runtime/desktop/desktop-runtime';
import type { NativeCaptureBoundary } from '../src/lib/runtime/desktop/native-capture-client';
import { clientHarness } from './helpers/mount-svelte';

type Job = { proof: { intentId: string; artifactId: string }; resolve(value: unknown): void; reject(error: unknown): void };
type Payload = { dictationId?: string; sessionId?: string; jobSequence?: number; changedWords?: { start: number; end: number }[];
  draft?: { revision: number; activation?: number }; status?: 'retrying' | 'recovered' | 'gap'; corrections?: PreviewCorrections };

const JOB = 7;

// The mounted overlay over the real desktop runtime. Only the native process, the window and the
// clock are simulated: every timer runs at its due time. Live words come as native sends them.
async function liveOverlay(reducedMotion = false, route: Partial<EchoSnapshot> = { activeProviderId: defaultSettings.providerId }) {
  const h = await clientHarness(new URL('../src/lib/ui/overlay/OverlayApp.svelte', import.meta.url));
  h.reduced(reducedMotion);
  let now = 0;
  h.install('performance', { now: () => now });
  (h.window as any).__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: 'overlay' }, currentWebview: { label: 'overlay' } },
    invoke: async () => undefined
  };
  // Every word is on screen, so the overlay keeps the words it showed after the stop.
  const node = h.window.HTMLElement.prototype;
  Object.defineProperties(node, { clientHeight: { get: () => 36 }, clientWidth: { get: () => 296 }, offsetHeight: { get: () => 18 } });
  node.getBoundingClientRect = () => ({ left: 0, top: 0, width: 40, height: 18, bottom: 18, right: 40, x: 0, y: 0, toJSON() {} }) as any;
  const listeners = new Map<string, (payload: unknown) => void>();
  const send = (name: string, payload: unknown) => listeners.get(name)!(payload);
  const commands: string[] = [], jobs: Job[] = [];
  let stopAnswer: Promise<void> | undefined;
  let sequence = 0, captureEvents = 0, captures = 0, intent = '';
  let snapshot: Partial<EchoSnapshot> = { state: 'idle' };
  const read = () => ({ sequence, snapshot: { mode: 'desktop', activeShortcut: 'Fn', transcriptionSource: 'hosted',
    ...route, ...snapshot } });
  function change(next: Partial<EchoSnapshot>) {
    snapshot = next;
    sequence++;
    send('echo-desktop-state', read());
    return read();
  }
  const session = () => 'session-' + captures;
  const capture = (phase: string, more: object = {}) => send('echo-audio-capture', { sequence: ++captureEvents, phase,
    outcome: phase, intentId: intent, sessionId: session(), elapsedMs: 5_000, limitMs: 600_000, ...more });
  const boundary: NativeCaptureBoundary = {
    async invoke<T>(command: string, args?: Record<string, unknown>) {
      const request = args?.request as Job['proof'];
      commands.push(command);
      let value: unknown;
      switch (command) {
        case 'get_desktop_runtime_snapshot': value = read(); break;
        case 'get_persisted_settings': value = { revision: 1, settings: { ...defaultSettings, transcriptionSource: 'hosted',
          hostedFallback: { model: 'parakeet-v3-q8-0' } } }; break;
        case 'start_audio_capture':
          intent = request.intentId;
          captures++;
          value = { ...request, sessionId: session() };
          change({ state: 'recording' });
          capture('recording');
          break;
        case 'stop_audio_capture':
          await stopAnswer;
          value = { ...request, sessionId: session(), artifactId: 'artifact-' + captures };
          change({ state: 'stopping' });
          capture('stopping');
          break;
        case 'transcribe_audio_artifact':
          value = new Promise((resolve, reject) => jobs.push({ proof: request, resolve, reject }));
          break;
        case 'cancel_transcription_job': case 'cancel_audio_capture':
          value = { canceled: true, snapshot: change({ state: 'idle' }) };
          break;
        case 'deliver_transcript': value = 'pasted'; break;
        case 'report_transcript_delivery': break;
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
    syncDiagnostics: async () => {} });

  // Every text a live region takes, in order, also one that a later flush replaces.
  const spoken = { polite: [] as string[], alert: [] as string[] };
  const heard = new Map<unknown, string>();
  const due = new Map<number, number>();
  async function settle() {
    for (let i = 0; i < 60; i++) {
      await Promise.resolve();
      h.flush();
      for (const region of h.target.querySelectorAll('[role="status"], [role="alert"]')) {
        const text = region.textContent!.trim();
        if (text && heard.get(region) !== text) spoken[region.getAttribute('role') === 'alert' ? 'alert' : 'polite'].push(text);
        heard.set(region, text);
      }
    }
    for (const [id, timer] of h.timers) if (!due.has(id)) due.set(id, now + (timer.delay ?? 0));
  }
  h.mount({ createRuntime: () => runtime });
  await settle();
  const text = (selector: string) => h.target.querySelector(selector)?.textContent?.replace(/\s+/g, ' ').trim();
  return {
    ...h, commands, runtime, spoken, settle,
    pill: () => text('[data-preview-pill]'),
    detail: () => text('.detail-content'),
    tone: () => h.target.querySelector('main')!.getAttribute('data-tone'),
    words: () => [...h.target.querySelectorAll('[data-preview-word]')],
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
      h.frame(now);
      await settle();
    },
    /** The user holds the shortcut. Native confirms the gesture and starts the job at once. */
    async hold({ started = true } = {}) {
      await runtime.startRecording();
      await settle();
      if (started) await this.job('transcribing');
    },
    /** The user lets go. The recording is over once native has sealed it. */
    async release() { void runtime.stopRecording(); await settle(); },
    /** Native hears of the next stop only once the returned function runs. */
    delayStop() {
      const { promise, resolve } = Promise.withResolvers<void>();
      stopAnswer = promise;
      return async () => { resolve(); await settle(); };
    },
    async capture(phase: string, more: object = {}) { capture(phase, more); await settle(); },
    async seal() {
      change({ state: 'transcribing' });
      capture('idle', { outcome: 'artifact_created', artifactId: 'artifact-' + captures });
      await settle();
    },
    async job(state: string, more: object = {}) {
      send('echo-stt-job', { jobSequence: JOB, sessionId: session(), intentId: intent, state, error: null, ...more });
      await settle();
    },
    async live(ordinal: number, words: string, more: Payload = {}) {
      await this.regular(ordinal, words, { live: true, ...more });
    },
    async regular(ordinal: number, words: string, more: Payload & { live?: true } = {}) {
      send('echo-partial-transcript', { sessionId: session(), jobSequence: JOB, dictationId: intent, ordinal,
        text: words, changedWords: [], ...more });
      await settle();
    },
    /** Native closed a piece of speech, which regular text needs before it shows. */
    async closePiece() { capture('recording', { outcome: 'segment_closed' }); await settle(); },
    async endCorrection(activation: number) { send('echo-correction-ended', activation); await settle(); },
    async finish(words: string, record: object = {}) {
      const transcript = { id: 'result', text: words, createdAt: '', durationMs: 300, source: 'desktop',
        providerId: defaultSettings.providerId, timings: { recordingMs: 300, blobReadyMs: 0, stopToTranscriptMs: 10, uploadMs: 0 },
        audio: { byteSize: 20, mimeType: 'audio/wav' }, insertionMode: 'manual', ...record };
      const envelope = change({ state: 'done', lastTranscript: transcript as EchoSnapshot['lastTranscript'] });
      await this.job('completed');
      jobs[0].resolve({ jobSequence: JOB, transcript, snapshot: envelope, persistence: { saved: true },
        delivery: { pasteAfterTranscription: true, restoreClipboard: true } });
      await settle();
    },
    async fail(error: { code: EchoErrorCode; message: string }) {
      change({ state: 'error', lastError: error.code });
      await this.job('failed');
      jobs[0].reject({ stage: 'provider', retryable: false, ...error });
      await settle();
    },
    async click(selector: string) {
      h.target.querySelector<HTMLButtonElement>(selector)!.click();
      await settle();
    }
  };
}

test('live words show while the user speaks, are revised in place, stay after the stop and are never announced', async () => {
  for (const reducedMotion of [false, true]) {
    const h = await liveOverlay(reducedMotion);
    // With reduced motion the overlay takes every preview away at the stop, a live one too.
    const kept = reducedMotion ? undefined : 'Amber kettles';
    try {
      // Until the provider has connected and answered there is nothing but the recording itself.
      await h.hold();
      await h.advance(1_000);
      expect([h.pill(), h.tone(), h.spoken.polite]).toEqual([undefined, 'active', ['Recording']]);

      await h.live(0, 'Amber kettle');
      await h.advance(1_000);
      expect(h.pill()).toBe('Amber kettle');
      const [amber, kettle] = h.words();

      await h.live(1, 'Amber kettles whistle');
      await h.advance(1_000);
      expect(h.pill()).toBe('Amber kettles whistle');
      expect(h.words()).toHaveLength(3);
      expect(h.words()[0]).toBe(amber);
      expect(h.words()).not.toContain(kettle);
      await h.live(4, 'Amber kettles');
      await h.advance(1_000);
      expect(h.pill()).toBe('Amber kettles');

      const pill = h.target.querySelector('[data-preview-pill]')!;
      expect(pill.closest('[aria-hidden="true"]')).not.toBeNull();
      expect(h.target.querySelector('main')!.getAttribute('data-reduced-motion')).toBe(String(reducedMotion));
      if (reducedMotion) {
        expect(pill.querySelectorAll('[data-preview-caret]')).toHaveLength(0);
        expect(h.frames.size).toBe(0);
      }

      await h.release();
      await h.live(5, 'Amber kettles whistle late');
      expect([h.pill(), h.tone()]).toEqual([kept, 'loading']);
      await h.seal();
      await h.live(6, 'Amber kettles whistle later');
      expect([h.pill(), h.tone()]).toEqual([kept, 'loading']);
      expect(h.spoken.polite).toEqual(['Recording', 'Transcribing']);

      await h.finish('Amber kettles whistle on Thursdays');
      await h.live(7, 'Amber kettles whistle last');
      await h.advance(6_000);
      expect([h.pill(), h.tone()]).toEqual([undefined, 'idle']);
      expect(h.spoken).toEqual({ polite: ['Recording', 'Transcribing', 'Transcript ready'], alert: [] });
      expect(h.commands.filter(command => command === 'deliver_transcript')).toHaveLength(1);
      expect(h.commands.filter(command => command === 'transcribe_audio_artifact')).toHaveLength(1);
    } finally { await h.cleanup(); }
    expect(h.timers.size).toBe(0);
  }
}, 60_000);

// Keep: the user sees each correction while they speak, and only in place of the speech it was made of. The words that stay
// are the same nodes. Once the user turns the model off, nothing it made is on screen, also not in the text that the stop froze.
for (const route of ['live', 'regular'] as const) for (const reducedMotion of [false, true]) {
  test(`an edit replaces its ${route} speech in place until newer speech, a stop or its end (reduced motion ${reducedMotion})`, async () => {
    const h = await liveOverlay(reducedMotion);
    const base = 'Hello, mañana en caza.', edited = 'Hello, mañana en casa.';
    const speech = (ordinal: number, revision: number, text = base) => h[route](ordinal, text, { draft: { revision } });
    const edit = (ordinal: number, revision: number, activation: number) => h[route](ordinal, edited,
      { draft: { revision, activation }, changedWords: [{ start: 17, end: 21 }] });
    const glows = () => [...h.target.querySelectorAll('.preview-replaced')].map(node => node.textContent);
    try {
      await h.hold();
      await h.closePiece();
      await speech(1, 1);
      await h.advance(1_000);
      const [hello] = h.words();
      await edit(2, 1, 10);
      await h.advance(0);
      expect([h.pill(), glows()]).toEqual([edited, reducedMotion ? [] : ['casa.']]);
      expect(h.words()[0]).toBe(hello);
      await h.advance(1_000);
      expect(glows()).toEqual([]);

      // The user pauses, says the same again, and an edit of the older speech comes late.
      await speech(4, 2);
      expect([h.pill(), glows()]).toEqual([base, []]);
      await edit(5, 1, 10);
      expect(h.pill()).toBe(base);
      await edit(5, 2, 10);
      await h.advance(0);
      expect(h.pill()).toBe(edited);
      await h.endCorrection(10);
      await h.advance(0);
      expect([h.pill(), glows()]).toEqual([base, []]);
      expect(h.words()[0]).toBe(hello);
      // An overlay that asks now is told the same.
      const told: string[] = [];
      h.runtime.subscribe(event => { if (event.type === 'partial_transcript_changed') told.push(event.projection.text); })();
      expect(told).toEqual([base]);
      await speech(7, 3);
      await edit(8, 3, 10);
      expect(h.pill()).toBe(base);

      await edit(8, 3, 11);
      await h.advance(1_000);
      expect(h.pill()).toBe(edited);
      // Native still answers the stop when this arrives.
      void h.runtime.stopRecording();
      await speech(10, 4, 'late speech');
      await edit(11, 4, 11);
      expect(h.pill()).toBe(reducedMotion ? undefined : edited);
      await h.endCorrection(10);
      expect(h.pill()).toBe(reducedMotion ? undefined : edited);
      await h.endCorrection(11);
      expect(h.pill()).toBeUndefined();
      await edit(14, 4, 12);
      expect(h.pill()).toBeUndefined();

      await h.seal();
      await h.finish(base);
      await h.advance(6_000);
      expect([h.pill(), h.tone()]).toEqual([undefined, 'idle']);
      expect(h.spoken).toEqual({ polite: ['Recording', 'Transcribing', 'Transcript ready'], alert: [] });
      for (const command of ['start_audio_capture', 'stop_audio_capture', 'transcribe_audio_artifact', 'deliver_transcript']) {
        expect(h.commands.filter(name => name === command)).toEqual([command]);
      }
    } finally { await h.cleanup(); }
    expect(h.timers.size).toBe(0);
  }, 60_000);
}

// Keep: the user let go while a local change was still struck out. The strike ends as it always did, and a correction that
// was never on screen does not come up behind it, also when native hears of the stop late.
for (const late of [false, true]) test(`a stop ends a local strike without the edit that waited behind it (native hears late ${late})`, async () => {
  const h = await liveOverlay();
  const heard = 'open git hub caza', replaced = 'open GitHub caza';
  const red = () => [...h.target.querySelectorAll('.preview-outgoing')].map(node => node.textContent);
  try {
    await h.hold();
    await h.closePiece();
    await h.regular(1, heard, { draft: { revision: 1 } });
    await h.advance(1_000);
    const caza = h.words()[3];
    await h.regular(4, replaced, { draft: { revision: 2 }, changedWords: [{ start: 5, end: 11 }],
      corrections: { tailStart: 0, baseOrdinal: 1, edits: [{ start: 5, end: 11, fromStart: 5, fromEnd: 12 }] } });
    await h.advance(20);
    expect(red()).toEqual(['git', 'hub']);
    await h.regular(5, 'open GitHub casa', { draft: { revision: 2, activation: 10 }, changedWords: [{ start: 12, end: 16 }] });
    await h.advance(20);
    const answerStop = late ? h.delayStop() : undefined;
    await h.release();
    expect([h.pill(), red()]).toEqual([heard, ['git', 'hub']]);
    for (const ms of [59, 1, 20, 100]) {
      await h.advance(ms);
      expect(h.target.textContent).not.toContain('casa');
    }
    expect(h.pill()).toBe(replaced);
    expect(h.words()[2]).toBe(caza);
    expect([...h.target.querySelectorAll('.preview-replaced')].map(node => node.textContent)).toEqual(['GitHub']);
    await answerStop?.();
    await h.endCorrection(10);
    expect(h.pill()).toBe(replaced);
    await h.advance(1_900);
    expect(h.target.textContent).not.toContain('casa');
    await h.advance(300);
    expect(h.pill()).toBeUndefined();
  } finally { await h.cleanup(); }
}, 60_000);

test('an edit on screen stays while native has yet to hear of the stop, with and without motion', async () => {
  for (const reducedMotion of [false, true]) {
    const h = await liveOverlay(reducedMotion);
    try {
      await h.hold();
      await h.live(1, 'amber caza', { draft: { revision: 1 } });
      await h.advance(1_000);
      await h.live(2, 'amber casa', { draft: { revision: 1, activation: 10 }, changedWords: [{ start: 6, end: 10 }] });
      await h.advance(0);
      const answerStop = h.delayStop();
      await h.release();
      await h.regular(9, '', { changedWords: undefined, status: 'recovered' });
      expect(h.pill()).toBe('amber casa');
      await answerStop();
      expect(h.pill()).toBe(reducedMotion ? undefined : 'amber casa');
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Keep: between two frames the user sees the speech, so that is what stays when they let go there.
test('an edit that no frame has shown is not what stays after the stop', async () => {
  for (const late of [false, true]) {
    const h = await liveOverlay();
    try {
      await h.hold();
      await h.live(1, 'amber caza', { draft: { revision: 1 } });
      await h.advance(1_000);
      await h.live(2, 'amber casa', { draft: { revision: 1, activation: 10 }, changedWords: [{ start: 6, end: 10 }] });
      const answerStop = late ? h.delayStop() : undefined;
      await h.release();
      expect(h.pill()).toBe('amber caza');
      await h.regular(9, '', { changedWords: undefined, status: 'recovered' });
      await answerStop?.();
      await h.advance(500);
      await h.endCorrection(10);
      expect(h.pill()).toBe('amber caza');
    } finally { await h.cleanup(); }
  }
}, 60_000);

test.each(['live', 'regular'] as const)('another capture of the same dictation takes the %s words of the first one away, and nothing of the first comes back', async route => {
  const h = await liveOverlay();
  const next = { sessionId: 'next' }, job = { ...next, jobSequence: JOB + 1 };
  try {
    await h.hold();
    await h.closePiece();
    await h[route](1, 'amber caza', { draft: { revision: 1 } });
    await h[route](2, 'amber casa', { draft: { revision: 1, activation: 10 } });
    await h.advance(1_000);
    expect(h.pill()).toBe('amber casa');
    await h.capture('recording', next);
    expect(h.pill()).toBeUndefined();
    await h[route](4, 'late', { draft: { revision: 2 } });
    await h.job('transcribing', job);
    await h.capture('recording', { ...next, outcome: 'segment_closed' });
    await h[route](1, 'cobalt caza', { ...job, draft: { revision: 1 } });
    await h.advance(1_000);
    expect(h.pill()).toBe('cobalt caza');
    // The end of the first capture and of its job come late.
    await h.capture('stopping');
    await h.capture('idle', { error: 'device_unavailable' });
    await h.job('failed');
    await h[route](2, 'late edit', { draft: { revision: 1, activation: 11 } });
    expect(h.pill()).toBe('cobalt caza');
    await h[route](2, 'cobalt casa', { ...job, draft: { revision: 1, activation: 11 } });
    expect(h.pill()).toBe('cobalt casa');
    expect([h.tone(), h.spoken.alert]).toEqual(['active', []]);
    expect(h.commands).not.toContain('cancel_audio_capture');
  } finally { await h.cleanup(); }
}, 60_000);

// Keep: a notice about one piece says nothing about whether the first speech is finished, so it may not bring text up early.
test('a notice before the first finished piece shows no draft, and the draft shows without the notice once the piece ends', async () => {
  const h = await liveOverlay();
  const retrying = 'Retrying a transcription piece…';
  try {
    await h.hold();
    await h.regular(9, '', { changedWords: undefined, status: 'retrying' });
    expect(h.pill()).toBe(retrying);
    await h.regular(1, 'amber caza', { draft: { revision: 1 } });
    await h.regular(2, 'amber casa', { draft: { revision: 1, activation: 10 } });
    await h.regular(9, '', { changedWords: undefined, status: 'recovered' });
    expect(h.pill()).toBeUndefined();
    await h.regular(10, '', { changedWords: undefined, status: 'gap' });
    expect(h.pill()).toBe('Transcription gap. Other speech is kept.');
    expect(h.target.textContent).not.toContain('amber');
    // The notice keeps its own four seconds when the piece ends beneath it.
    await h.advance(2_000);
    await h.closePiece();
    await h.advance(1_999);
    expect(h.pill()).toStartWith('Transcription gap. Other speech is kept.');
    expect(h.target.querySelector('[data-preview-clip]')!.hasAttribute('hidden')).toBeTrue();
    await h.advance(1);
    expect(h.pill()).toBe('amber casa');
  } finally { await h.cleanup(); }
}, 60_000);

test('the expanded overlay says what the recording does and shows no live words', async () => {
  const h = await liveOverlay();
  try {
    await h.click('.matrix-shell');
    await h.hold();
    expect(h.detail()).toStartWith('Listening');
    await h.live(0, 'Amber kettles');
    expect(h.detail()).toStartWith('Listening');
    expect(h.target.textContent).not.toContain('Amber');
    await h.release();
    expect(h.detail()).toStartWith('Finalizing');
    await h.seal();
    expect(h.detail()).toStartWith('Transcribing');
    await h.finish('Amber kettles whistle');
    expect(h.detail()).toBe('Transcript ready Amber kettles whistle');
    expect(h.spoken).toEqual({ polite: ['Recording', 'Transcribing', 'Transcript ready'], alert: [] });
  } finally { await h.cleanup(); }
}, 60_000);

test('live words of another recording, session or job never show', async () => {
  const h = await liveOverlay(true);
  try {
    await h.hold({ started: false });
    await h.live(0, 'Before its job');
    expect(h.pill()).toBeUndefined();
    await h.job('transcribing');
    await h.live(1, 'Amber kettles');
    for (const more of [{ dictationId: 'another' }, { sessionId: 'another' }, { jobSequence: JOB - 1 }, { jobSequence: JOB + 1 }]) {
      await h.live(2, 'Stale words', more);
      expect([more, h.pill()]).toEqual([more, 'Amber kettles']);
    }
    await h.live(0, 'Older words');
    expect(h.pill()).toBe('Amber kettles');
    await h.live(2, 'Amber kettles whistle');
    expect(h.pill()).toBe('Amber kettles whistle');
  } finally { await h.cleanup(); }
}, 60_000);

test('a live dictation that fails or is canceled takes its words with it, and only the failure alerts, once', async () => {
  const message = 'The provider could not transcribe the recording.';
  for (const canceled of [false, true]) {
    const h = await liveOverlay(true);
    try {
      await h.hold();
      await h.live(0, 'Amber kettles');
      if (canceled) {
        void h.runtime.cancelRecording();
        await h.settle();
      } else {
        await h.release();
        await h.seal();
        await h.fail({ code: 'provider_failed', message });
      }
      await h.live(1, 'Late words');
      expect(h.target.textContent).not.toContain('Amber');
      expect(h.target.textContent).not.toContain('Late');
      expect([canceled, h.spoken.alert]).toEqual([canceled, canceled ? [] : [message]]);
      expect(h.commands).not.toContain('deliver_transcript');
    } finally { await h.cleanup(); }
  }
}, 60_000);

test.each([
  ['words', [[0, 'Amber kettles']], [[1, 'Amber kettles whistle']]],
  ['words and their edits', [[1, 'Amber kettle', { draft: { revision: 1 } }], [2, 'Amber kettles', { draft: { revision: 1, activation: 10 } }]],
    [[4, 'Amber kettles whistle', { draft: { revision: 2 } }], [5, 'Amber kettles whistle', { draft: { revision: 2, activation: 10 } }]]]
] as [string, [number, string, Payload?][], [number, string, Payload?][]][])('a local fallback replaces the live %s, and none of them come back', async (_, heard, late) => {
  const notice = 'Using local fallback…', local = 'Quiet lanterns drift';
  const h = await liveOverlay(true);
  try {
    await h.hold();
    for (const words of heard) await h.live(...words);
    expect(h.pill()).toBe('Amber kettles');
    await h.job('fallback_pending');
    for (const words of late) {
      await h.live(...words);
      expect(h.pill()).toBe(notice);
    }
    await h.endCorrection(10);
    expect(h.pill()).toBe(notice);
    await h.release();
    await h.seal();
    await h.job('fallback_running');
    expect(h.pill()).toBe(notice);
    await h.finish(local, { providerId: 'local', providerModel: 'parakeet-v3-q8-0', fallbackFrom: defaultSettings.providerId });
    expect(h.pill()).toBe(`On this Mac ${local}`);
    expect(h.spoken).toEqual({ polite: ['Recording', notice, 'Transcribed on this Mac.'], alert: [] });
  } finally { await h.cleanup(); }
}, 60_000);

// Keep: what native reports as Live streams and costs more, so the overlay must not name Regular or another provider.
test.each([
  ['ElevenLabs', 'elevenlabs-scribe-v3', 'scribe_v3'], ['Deepgram', 'deepgram-nova-3', 'nova-3']
] as const)('the overlay names the mode that native reports for %s, and a live dictation shows the states it has', async (company, activeProviderId, model) => {
  const liveName = { 'scribe_v3': 'scribe_v3_live', 'nova-3': 'nova-3-live' }[model];
  const selected = { activeProviderId };
  for (const [route, name] of [
    [{ ...selected, live: true }, `${company} / ${liveName}`], [selected, `${company} / ${model}`],
    [{ ...selected, live: true, transcriptionSource: 'local', localModel: 'parakeet-v3-q8-0' }, 'Local · Parakeet v3 Q8_0']
  ] as const) {
    const h = await liveOverlay(false, route);
    try {
      await h.click('.matrix-shell');
      expect(h.target.querySelector('.idle-grid dd')!.textContent).toBe(name);
      await h.hold();
      // Connecting and the first seconds of audio look like any recording.
      await h.advance(2_000);
      expect(h.detail()).toStartWith('Listening');
      expect(h.detail()).toEndWith(`Next recording · ${name}`);
      expect(h.spoken).toEqual({ polite: ['Recording'], alert: [] });
    } finally { await h.cleanup(); }
  }
  const h = await liveOverlay(false, { ...selected, live: true });
  try {
    await h.hold();
    await h.advance(2_000);
    expect([h.pill(), h.tone(), h.spoken.polite]).toEqual([undefined, 'active', ['Recording']]);
    await h.live(0, '');
    await h.advance(500);
    expect([h.pill(), h.tone()]).toEqual([undefined, 'active']);
    await h.live(1, 'Amber kettle');
    await h.advance(1_000);
    const [amber] = h.words();
    await h.live(2, 'Amber lanterns drift', { changedWords: [{ start: 1, end: 2 }] });
    await h.advance(1_000);
    expect(h.pill()).toBe('Amber lanterns drift');
    expect(h.words()[0]).toBe(amber);
    await h.live(3, 'Stale words', { dictationId: 'another' });
    expect(h.pill()).toBe('Amber lanterns drift');
    await h.release();
    await h.seal();
    expect(h.tone()).toBe('loading');
    await h.finish('Amber lanterns drift on', { providerId: activeProviderId, providerModel: liveName });
    await h.advance(6_000);
    expect([h.pill(), h.tone()]).toEqual([undefined, 'idle']);
    expect(h.spoken).toEqual({ polite: ['Recording', 'Transcribing', 'Transcript ready'], alert: [] });
    expect(h.commands.filter(command => ['deliver_transcript', 'transcribe_audio_artifact'].includes(command))).toHaveLength(2);
  } finally { await h.cleanup(); }
}, 60_000);
