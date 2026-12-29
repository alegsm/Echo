import { expect, test } from 'bun:test';
import { defaultSettings } from '../src/lib/core/settings';
import type { EchoErrorCode, EchoRuntimeEvent, EchoSnapshot, PreviewCorrections, RepeatOutcome } from '../src/lib/core/types';
import type { TranscriptRecord } from '../src/lib/core/transcript';
import { createDesktopRuntime } from '../src/lib/runtime/desktop/desktop-runtime';
import type { FnEvent, HotkeyClock } from '../src/lib/runtime/desktop/hotkey-controller';
import type { NativeCaptureBoundary } from '../src/lib/runtime/desktop/native-capture-client';
import { createOverlayController, initialOverlayState, overlayPresentation } from '../src/lib/ui/overlay/overlay-controller';

// Keep: real runtime composition from the injected native boundary through delivery and disposal.
test.each([false, true])('desktop wiring smoke (overlay owner: %s)', async (hotkeyOwner) => {
  const calls: Array<[string, Record<string, unknown> | undefined]> = [];
  const listeners = new Map<string, (event: { payload: unknown }) => void>();
  const events: EchoRuntimeEvent[] = [];
  const diagnostics: boolean[] = [];
  let revision = 1, sequence = 1;
  let settings = { ...defaultSettings };
  let snapshot: EchoSnapshot = { mode: 'desktop', state: 'idle', activeProviderId: settings.providerId, activeShortcut: 'Fn' };
  let intentId = '';
  const publish = (state: EchoSnapshot['state']) => {
    snapshot = { ...snapshot, state, ...(state === 'done' && { lastTranscript: transcript }) };
    const envelope = { sequence: ++sequence, snapshot };
    listeners.get('echo-desktop-state')?.({ payload: envelope });
    return envelope;
  };
  const finalText = ' \t🎧 Mañana\nSur_42\u2028¡Ana!\u2029 \r\n';
  const transcript: TranscriptRecord = {
    id: 'native-record', text: finalText, createdAt: '2026-11-08T00:00:00Z', durationMs: 500,
    providerId: settings.providerId, source: 'desktop', insertionMode: 'manual',
    timings: { recordingMs: 500, blobReadyMs: 0, uploadMs: 0, stopToTranscriptMs: 20 },
    audio: { mimeType: 'audio/wav', byteSize: 1024 }
  };
  const corrections = { baseOrdinal: 0, tailStart: 0, edits: [{ start: 5, end: 11 }] };
  const boundary: NativeCaptureBoundary = {
    async invoke<T>(command: string, args?: Record<string, unknown>): Promise<T> {
      calls.push([command, args]);
      let result: unknown;
      const request = args?.request as Record<string, unknown> | undefined;
      switch (command) {
        case 'get_persisted_settings': result = { revision, settings }; break;
        case 'get_desktop_runtime_snapshot': result = { sequence, snapshot }; break;
        case 'start_audio_capture':
          intentId = String(request!.intentId);
          if (hotkeyOwner) expect(listeners.has('echo-partial-transcript')).toBe(true);
          publish('recording');
          result = { intentId, sessionId: 'native-session', purpose: 'push_to_talk', phase: 'recording', channelCount: 1, sampleRate: 48000, sampleFormat: 'f32' };
          break;
        case 'stop_audio_capture':
          expect(request).toEqual({ intentId, sessionId: 'native-session' });
          publish('stopping');
          result = { artifactId: 'native-artifact', sessionId: 'native-session', purpose: 'push_to_talk', mimeType: 'audio/wav', byteSize: 1024, channelCount: 1, durationMs: 500, sampleRate: 48000 };
          break;
        case 'transcribe_audio_artifact':
          expect(request).toEqual({ intentId, sessionId: 'native-session', artifactId: 'native-artifact' });
          result = { transcript, corrections, hostedFinal: { activation: 3, tailStart: 0 }, delivery: { pasteAfterTranscription: true, restoreClipboard: false }, persistence: { saved: true }, jobSequence: 1, snapshot: publish('done') };
          break;
        case 'deliver_transcript': result = 'pasted'; break;
        case 'report_transcript_delivery': result = { historyRevision: 1, transcript: { record: transcript, revision: 1 } }; break;
        case 'provider_api_key_presence': result = { [settings.providerId]: true }; break;
        case 'cancel_audio_capture': publish('idle'); break;
        default: throw new Error(`Unexpected native command: ${command}`);
      }
      return result as T;
    },
    async listen<T>(name: string, listener: (event: { payload: T }) => void) {
      listeners.set(name, ({ payload }) => listener({ payload: payload as T }));
      return () => { listeners.delete(name); };
    }
  };
  const storageDescriptor = Object.getOwnPropertyDescriptor(globalThis, 'localStorage');
  let storageReads = 0;
  Object.defineProperty(globalThis, 'localStorage', { configurable: true, get() { storageReads++; throw new Error('Legacy storage must not be read'); } });
  const runtime = createDesktopRuntime({ boundary, hotkeyOwner,
    hotkeyBoundary: { listenFn: async () => () => {}, register: async () => {}, unregister: async () => {}, setFnCaptureEnabled: async () => {} },
    // No wall-clock scheduling is allowed in this smoke path.
    hotkeyClock: { now: () => 0, schedule() { throw new Error('Unexpected hotkey timer'); } },
    syncDiagnostics: async enabled => { diagnostics.push(enabled); }
  });
  let deliveriesBefore = -1;
  const unsubscribe = runtime.subscribe(event => {
    events.push(event);
    if (event.type === 'transcript_completed') deliveriesBefore = calls.filter(([name]) => name === 'deliver_transcript').length;
  });
  try {
    expect((await runtime.getSnapshot()).state).toBe('idle');
    expect(runtime.kind).toBe('tauri');
    expect(runtime.mode).toBe('desktop');
    expect((await runtime.getSettings()).providerId).toBe(settings.providerId);
    expect(diagnostics).toContain(false);
    expect(listeners.has('echo-partial-transcript')).toBe(hotkeyOwner);
    expect(listeners.has('echo-audio-level')).toBe(hotkeyOwner);
    expect((await runtime.startRecording()).state).toBe('recording');
    listeners.get('echo-partial-transcript')?.({ payload: { dictationId: intentId, ordinal: 0, text: 'partial' } });
    expect(events.some(event => event.type === 'partial_transcript_changed' && event.projection.text === 'partial')).toBe(hotkeyOwner);
    // Whoever subscribes later hears which company is slow right now, and nothing that is over.
    expect(listeners.has('echo-hosted-wait')).toBe(hotkeyOwner);
    const names = { intentId, sessionId: 'native-session', jobSequence: 1 };
    listeners.get('echo-stt-job')?.({ payload: { ...names, state: 'transcribing' } });
    for (const [revision, company] of [[1, 'openai'], [2, undefined], [3, 'groq'], [4, undefined]] as const) {
      listeners.get('echo-hosted-wait')?.({ payload: { ...names, revision, ...(company && { draft: { company, activation: 3 } }) } });
      const late: EchoRuntimeEvent[] = [];
      runtime.subscribe(event => late.push(event))();
      const named = [events, late].map(heard => heard.filter(event => event.type === 'hosted_wait_changed'));
      expect(named[0].at(-1)).toEqual(hotkeyOwner ? { type: 'hosted_wait_changed', company } : undefined);
      expect(named[1]).toEqual(hotkeyOwner && company ? [{ type: 'hosted_wait_changed', company }] : []);
    }
    expect(calls.some(([name]) => name === 'deliver_transcript')).toBe(false);
    await runtime.stopRecording();
    expect(events.findLast(event => event.type === 'transcript_completed')).toMatchObject({ transcript, dictationId: intentId });
    const completion = events.findLast(event => event.type === 'transcript_completed');
    expect(completion?.transcript.text).toBe(finalText);
    expect(completion?.corrections).toEqual(hotkeyOwner ? corrections : undefined);
    // Only the overlay shows a hosted answer, and it hears of it before the text goes out.
    expect(completion?.hostedFinal).toEqual(hotkeyOwner ? { activation: 3, tailStart: 0, awaitPaint: expect.any(Function), settled: expect.any(Promise) } : undefined);
    expect(deliveriesBefore).toBe(0);
    expect(calls.filter(([name]) => name === 'deliver_transcript')).toEqual([
      ['deliver_transcript', { request: { text: finalText, pasteAfterTranscription: true, restoreClipboard: false,
        proof: { intentId, sessionId: 'native-session', artifactId: 'native-artifact', transcriptId: transcript.id } } }]
    ]);
    expect(calls.find(([name]) => name === 'report_transcript_delivery')?.[1]?.request)
      .toEqual({ intentId, sessionId: 'native-session', transcriptId: transcript.id, insertionMode: 'pasted' });
    listeners.get('echo-credentials-updated')!({ payload: { providerId: settings.providerId, action: 'set' } });
    expect(events.at(-1)?.type).toBe('credentials_updated');
    expect((await runtime.getProviderApiKeyPresence())[settings.providerId]).toBe(true);
    settings = { ...settings, languageMode: 'fixed', language: 'es', favoriteLanguages: ['es', 'en'] };
    listeners.get('echo-settings-committed')!({ payload: { revision: ++revision, changedFields: ['languageMode', 'language', 'favoriteLanguages'] } });
    for (let i = 0; i < 20; i++) await Promise.resolve();
    expect(await runtime.getSettings()).toMatchObject({ languageMode: 'fixed', language: 'es', favoriteLanguages: ['es', 'en'] });
    expect(events.some(event => event.type === 'settings_changed')).toBe(true);
    expect(storageReads).toBe(0);
  } finally {
    unsubscribe();
    await runtime.dispose();
    if (storageDescriptor) Object.defineProperty(globalThis, 'localStorage', storageDescriptor);
    else Reflect.deleteProperty(globalThis, 'localStorage');
  }
  expect(listeners.size).toBe(0);
});

// Repeat runs through the real runtime, hotkey controller, delivery queue and native command
// encoding. Only the native boundary, the Fn monitor and the clock are simulated.
type RepeatOptions = {
  recopyOnDoubleTap?: boolean; outcome?: RepeatOutcome; cancelFails?: boolean; hotkeyOwner?: boolean;
  deliverFails?: 'insertion_failed' | 'clipboard_failed'; unsaved?: boolean;
  /** Simulate a delayed idle projection after native cancellation has already succeeded. */
  cancelReturnsBeforeIdle?: boolean;
  /** Moves the hotkey clock forward on every read after the first at one instant, so a second read shows. */
  readStepMs?: number;
  /** What a hosted model makes of each result. Its state then comes with the answer only, and not as an event before it. */
  hosted?: { hostedFinal: { activation: number; tailStart: number }; corrections?: PreviewCorrections };
  /** Hears of every event before the overlay does. */
  first?: (event: EchoRuntimeEvent) => void;
};

async function repeatHarness(options: RepeatOptions = {}) {
  const log: string[] = [];
  const calls: Array<[string, Record<string, unknown> | undefined]> = [];
  const listeners = new Map<string, (event: { payload: unknown }) => void>();
  const settings = { ...defaultSettings, pushToTalkShortcut: 'Fn', recopyOnDoubleTap: options.recopyOnDoubleTap ?? true };
  let sequence = 1, overtaken = 0, settingsRevision = 1, dictations = 0, captureSequence = 0, fnListener: ((event: FnEvent) => void) | undefined;
  let snapshot: EchoSnapshot = { mode: 'desktop', state: 'idle', activeProviderId: settings.providerId, activeShortcut: 'Fn' };
  const pendingTranscriptions: Array<() => void> = [];
  let holdTranscriptions = false;
  // Held native calls wait here until the test releases them, so a test can act between them.
  const heldStarts: Array<() => void> = [], heldCancels: Array<() => void> = [], heldOperations: Array<() => void> = [];
  let holdStarts = false, holdCancels = false, heldCommand = '';
  const publish = (next: Partial<EchoSnapshot>, announced = true) => {
    snapshot = { ...snapshot, ...next };
    const envelope = { sequence: ++sequence, snapshot };
    if (announced) listeners.get('echo-desktop-state')?.({ payload: envelope });
    return envelope;
  };
  const record = (id: string, text: string): TranscriptRecord => ({
    id, text, createdAt: '2026-12-01T00:00:00Z', durationMs: 500, providerId: settings.providerId,
    source: 'desktop', insertionMode: 'manual', audio: { mimeType: 'audio/wav', byteSize: 1024 },
    timings: { recordingMs: 500, blobReadyMs: 0, uploadMs: 0, stopToTranscriptMs: 20 }
  });
  const boundary: NativeCaptureBoundary = {
    async invoke<T>(command: string, args?: Record<string, unknown>): Promise<T> {
      calls.push([command, args]);
      log.push(command);
      if (heldCommand === command) await new Promise<void>(resolve => heldOperations.push(resolve));
      const request = args?.request as Record<string, string> | undefined;
      let result: unknown;
      switch (command) {
        case 'get_persisted_settings': result = { revision: settingsRevision, settings }; break;
        case 'get_desktop_runtime_snapshot':
          result = { sequence, snapshot };
          break;
        case 'start_audio_capture':
          publish({ state: 'recording' });
          if (holdStarts) await new Promise<void>((resolve) => heldStarts.push(resolve));
          result = { intentId: request!.intentId, sessionId: `session-${request!.intentId}`, purpose: 'push_to_talk',
            phase: 'recording', channelCount: 1, sampleRate: 48000, sampleFormat: 'f32' };
          break;
        case 'stop_audio_capture':
          publish({ state: 'stopping' });
          result = { artifactId: `artifact-${request!.sessionId}`, sessionId: request!.sessionId, purpose: 'push_to_talk',
            mimeType: 'audio/wav', byteSize: 1024, channelCount: 1, durationMs: 500, sampleRate: 48000 };
          break;
        case 'transcribe_audio_artifact': {
          const transcript = record(`transcript-${++dictations}`, `Dictation ${dictations}`);
          const complete = () => ({ transcript, delivery: { pasteAfterTranscription: true, restoreClipboard: true },
            persistence: { saved: !options.unsaved }, jobSequence: dictations,
            ...options.hosted, snapshot: { ...publish({ state: 'done', lastTranscript: transcript }, !options.hosted),
              ...(overtaken && { sequence: overtaken }) } });
          if (holdTranscriptions) {
            result = await new Promise((resolve) => pendingTranscriptions.push(() => resolve(complete())));
          } else result = complete();
          break;
        }
        case 'deliver_transcript':
          if (options.deliverFails) throw Object.assign(new Error('native delivery refused'), { code: options.deliverFails });
          result = 'pasted';
          break;
        case 'report_transcript_delivery': result = { historyRevision: 1 }; break;
        case 'repeat_paste':
        case 'cancel_audio_capture':
          if (request?.reason === 'repeat_revoked') break;
          if (holdCancels) await new Promise<void>((resolve) => heldCancels.push(resolve));
          if (options.cancelFails) throw new Error('native cancel refused');
          if (!options.cancelReturnsBeforeIdle) publish({ state: 'idle' });
          if (command === 'repeat_paste') result = options.outcome ?? 'pasted';
          break;
        default: throw new Error(`Unexpected native command: ${command}`);
      }
      return result as T;
    },
    async listen<T>(name: string, listener: (event: { payload: T }) => void) {
      listeners.set(name, ({ payload }) => listener({ payload: payload as T }));
      return () => { listeners.delete(name); };
    }
  };
  let now = 0, reads = 0;
  const setNow = (value: number) => { now = value; reads = 0; };
  const timers = new Set<{ at: number; run: () => void }>();
  const clock: HotkeyClock = {
    now: () => now + (options.readStepMs ?? 0) * reads++,
    schedule(run, delayMs) {
      const timer = { at: now + delayMs, run };
      timers.add(timer);
      return () => { timers.delete(timer); };
    }
  };
  const runtime = createDesktopRuntime({
    boundary, hotkeyOwner: options.hotkeyOwner ?? true, hotkeyClock: clock, syncDiagnostics: async () => {},
    hotkeyBoundary: {
      listenFn: async (listener) => { fnListener = listener; return () => {}; },
      register: async () => {}, unregister: async () => {}, setFnCaptureEnabled: async () => true
    }
  });
  const events: EchoRuntimeEvent[] = [];
  if (options.first) runtime.subscribe(options.first);
  runtime.subscribe((event) => {
    events.push(event);
    log.push(`event:${event.type}${event.type === 'state_changed' ? `:${event.snapshot.state}` : ''}`);
  });
  const settle = async () => { for (let i = 0; i < 50; i++) await Promise.resolve(); };
  await runtime.getSnapshot();
  await settle();
  async function advance(ms: number) {
    const target = now + ms;
    for (;;) {
      const next = [...timers].sort((a, b) => a.at - b.at)[0];
      if (!next || next.at > target) break;
      setNow(next.at);
      timers.delete(next);
      next.run();
      await settle();
    }
    setNow(target);
  }
  async function edge(state: 'pressed' | 'released') {
    if (!fnListener) throw new Error('Fn monitor is not listening');
    fnListener({ state });
    await settle();
  }
  return {
    runtime, events, log, calls, advance, edge, publish, record,
    nativeEvent(name: string, payload: unknown) {
      listeners.get(name)?.({ payload: JSON.parse(JSON.stringify(payload)) });
    },
    /** Native names a later result, and the event of that overtakes the next answer. */
    supersede() {
      overtaken = ++sequence;
      publish({ state: 'done', lastTranscript: record('newer', 'Newer') });
    },
    /** How each delivery was reported to History. */
    reports: () => calls.filter(([name]) => name === 'report_transcript_delivery')
      .map(([, args]) => { const { insertionMode, errorCode } = args!.request as Record<string, unknown>; return [insertionMode, errorCode]; }),
    count: (command: string) => calls.filter(([name]) => name === command).length,
    cancelReasons: () => calls.filter(([name]) => name === 'cancel_audio_capture')
      .map(([, args]) => (args?.request as { reason: string }).reason),
    async commitSettings(patch: Partial<typeof settings>) {
      Object.assign(settings, patch);
      listeners.get('echo-settings-committed')?.({ payload: { revision: ++settingsRevision, changedFields: Object.keys(patch) } });
      await settle();
    },
    holdTranscriptions() { holdTranscriptions = true; },
    holdStarts() { holdStarts = true; },
    holdCancels() { holdCancels = true; },
    hold(command: string) { heldCommand = command; },
    results: () => events.filter(event => event.type === 'repeat_result').map(event => event.outcome),
    async releaseHeldCalls() {
      holdStarts = holdCancels = false;
      heldCommand = '';
      for (const release of [...heldStarts.splice(0), ...heldCancels.splice(0), ...heldOperations.splice(0)]) release();
      await settle();
    },
    async finishTranscriptions(count = pendingTranscriptions.length) {
      for (const finish of pendingTranscriptions.splice(0, count)) finish();
      await settle();
    },
    /** Native ends the held capture itself, as it does at the recording cap. */
    async captureEndsNatively() {
      const intentId = (calls.filter(([name]) => name === 'start_audio_capture').at(-1)![1]!.request as { intentId: string }).intentId;
      listeners.get('echo-audio-capture')?.({ payload: {
        elapsedMs: 500, limitMs: 600_000, artifactBytes: 1024, artifactCount: 1, artifactId: 'artifact-native',
        callbackCount: 1, error: null, hasObservedCallback: true, intentId, lastError: null, outcome: 'artifact_created',
        phase: 'idle', purpose: 'push_to_talk', sampleCount: 1, sequence: ++captureSequence, sessionId: `session-${intentId}`
      } });
      await settle();
    },
    fnListening: () => fnListener !== undefined,
    nativeState: () => snapshot.state,
    /** Deliver a delayed idle projection. */
    async nativeCancelSettles() { publish({ state: 'idle' }); await settle(); },
    async dictate(holdMs = 400) { await edge('pressed'); await advance(holdMs); await edge('released'); await advance(80); },
    async doubleTap() { await edge('pressed'); await advance(100); await edge('released'); await advance(200); await edge('pressed'); },
    async dispose() { await runtime.dispose(); }
  };
}

test.each(['restart', 'old delivery', 'unsaved snapshot', 'delivery error'])('repeat sends only its own capture identity after %s', async (state) => {
  const h = await repeatHarness({ unsaved: state === 'unsaved snapshot', deliverFails: state === 'delivery error' ? 'clipboard_failed' : undefined });
  try {
    if (state !== 'restart') await h.dictate();
    await h.advance(86_400_000);
    await h.commitSettings({ pasteAfterTranscription: false });
    const before = h.calls.length;
    await h.doubleTap();
    const calls = h.calls.slice(before);
    const request = calls[0][1]!.request as { intentId: string };
    expect(calls[0]).toEqual(['start_audio_capture', { request: { purpose: 'push_to_talk', intentId: request.intentId, armRepeat: true } }]);
    expect(calls.filter(([name]) => name !== 'get_desktop_runtime_snapshot').slice(1)).toEqual([
      ['repeat_paste', { request: { intentId: request.intentId, sessionId: 'session-' + request.intentId } }]
    ]);
    expect(h.results()).toEqual(['pasted']);
    expect(h.count('copy_transcript')).toBe(0);
    expect(h.count('transcribe_audio_artifact')).toBe(state === 'restart' ? 0 : 1);
  } finally { await h.dispose(); }
});

// Keep: one listener that fails, at everything from the answer on, keeps no other one from the finished text, its state or its
// error, and the text from nobody. That holds for a text that the overlay shows as for one that it may not show.
test.each(['accepted', 'refused', 'superseded'])('a listener that always fails costs a hosted text nothing when it is %s', async (display) => {
  const corrections = { tailStart: 0, edits: [{ start: 0, end: 9 }] };
  for (const outcome of ['pasted', 'unsaved', 'insertion_failed'] as const) {
    let isBroken = false;
    const heard: string[] = [];
    const h = await repeatHarness({
      hosted: { hostedFinal: { activation: 11, tailStart: 0 }, corrections },
      unsaved: outcome === 'unsaved', deliverFails: outcome === 'insertion_failed' ? outcome : undefined,
      first(event) {
        if (!isBroken) return;
        heard.push(event.type);
        throw new Error('synthetic');
      }
    });
    try {
      h.holdTranscriptions();
      await h.dictate();
      if (display === 'refused') h.nativeEvent('echo-correction-ended', 11);
      if (display === 'superseded') h.supersede();
      const before = h.events.length;
      isBroken = true;
      await h.finishTranscriptions();
      isBroken = false;
      const events = h.events.slice(before), types = events.map(event => event.type);
      const completed = events.filter(event => event.type === 'transcript_completed');
      expect([outcome, completed.length, heard.filter(type => type === 'transcript_completed').length]).toEqual([outcome, 1, 1]);
      expect([Boolean(completed[0].hostedFinal), completed[0].corrections]).toEqual(display === 'accepted' ? [true, corrections] : [false, undefined]);
      expect(types.indexOf('partial_transcript_changed')).toBeLessThan(types.indexOf('transcript_completed'));
      if (display !== 'superseded') expect(events.some(event => event.type === 'state_changed' && event.snapshot.state === 'done')).toBeTrue();
      expect(events.flatMap(event => event.type === 'error' ? [event.code] : [])).toEqual(
        { pasted: [], unsaved: ['history_write_failed'], insertion_failed: ['insertion_failed'] }[outcome] as EchoErrorCode[]);
      expect(h.count('deliver_transcript')).toBe(1);
      expect(h.reports()).toEqual({ pasted: [['pasted', undefined]], unsaved: [], insertion_failed: [['failed', 'insertion_failed']] }[outcome]);
      // Nothing of it is left in the way of the next text.
      await h.dictate();
      await h.finishTranscriptions();
      expect(h.count('deliver_transcript')).toBe(2);
    } finally { await h.dispose(); }
  }
});

// Keep the notice for its full 2 000 ms even if idle reaches the overlay late.
test('the overlay keeps the repeat notice through a delayed idle snapshot', async () => {
  const h = await repeatHarness({ cancelReturnsBeforeIdle: true });
  // The overlay's notice timer uses the global timer API; a manual overlay clock replaces it here.
  // The runtime's own timers run on the harness's hotkey clock and are not affected.
  let overlayNow = 0;
  const overlayTimers = new Set<{ due: number; run: () => void }>();
  const globalSetTimeout = globalThis.setTimeout, globalClearTimeout = globalThis.clearTimeout;
  (globalThis as any).setTimeout = (run: () => void, delay = 0) => {
    const timer = { due: overlayNow + delay, run };
    overlayTimers.add(timer);
    return timer;
  };
  (globalThis as any).clearTimeout = (timer: { due: number; run: () => void }) => overlayTimers.delete(timer);
  const advanceOverlay = (to: number) => {
    overlayNow = to;
    for (const timer of [...overlayTimers]) if (timer.due <= overlayNow) { overlayTimers.delete(timer); timer.run(); }
  };
  const overlay = initialOverlayState();
  const controller = createOverlayController(overlay, {
    reducedMotion: true, refreshPreviewWindow() {}, clearTerminalStateTimer() {},
    showTerminalStateTemporarily() { overlay.terminalStateVisible = true; }
  });
  const nativeStateAtNotice: string[] = [];
  const unsubscribe = h.runtime.subscribe((event) => {
    if (event.type === 'repeat_result') nativeStateAtNotice.push(h.nativeState());
    controller.handleRuntimeEvent(event);
  });
  try {
    await h.dictate();
    await h.advance(5_000);
    await h.doubleTap();
    expect(h.count('repeat_paste')).toBe(1);
    expect(nativeStateAtNotice).toEqual(['recording']);
    expect(h.log.slice(h.log.lastIndexOf('repeat_paste'))).not.toContain('event:state_changed:idle');
    expect([overlay.copyNotice, overlayPresentation(overlay).statusTone]).toEqual(['Paste shortcut sent', 'copied']);
    advanceOverlay(500);
    await h.nativeCancelSettles();
    expect(h.log.at(-1)).toBe('event:state_changed:idle');
    expect([overlay.copyNotice, overlayPresentation(overlay).statusTone]).toEqual(['Paste shortcut sent', 'copied']);
    advanceOverlay(1_999);
    expect(overlay.copyNotice).toBe('Paste shortcut sent');
    advanceOverlay(2_000);
    expect(overlay.copyNotice).toBe('');
    expect(h.events.filter((event) => event.type === 'error')).toEqual([]);
  } finally {
    unsubscribe();
    controller.dispose();
    globalThis.setTimeout = globalSetTimeout; globalThis.clearTimeout = globalClearTimeout;
    await h.dispose();
  }
});

test.each(['copied', 'clipboard_failed', 'insertion_failed', 'busy', 'history_unavailable', 'empty', 'target_unavailable', 'cancelled'] as const)(
  'the overlay receives only the native %s outcome, with no fallback', async outcome => {
    const h = await repeatHarness({ outcome });
    try {
      await h.doubleTap();
      expect(h.results()).toEqual([outcome]);
      for (const name of ['copy_transcript', 'deliver_transcript', 'stop_audio_capture', 'transcribe_audio_artifact']) expect(h.count(name)).toBe(0);
    } finally { await h.dispose(); }
  }
);

test.each(['transcribe_audio_artifact', 'deliver_transcript', 'report_transcript_delivery'])(
  'a pending %s blocks repeat even when it settles between presses', async command => {
    const h = await repeatHarness();
    try {
      await h.dictate();
      h.hold(command);
      await h.dictate();
      expect(h.count(command)).toBe(2);
      await h.edge('pressed');
      await h.advance(100);
      await h.edge('released');
      await h.releaseHeldCalls();
      await h.advance(200);
      await h.edge('pressed');
      expect(h.count('repeat_paste')).toBe(0);
      expect(h.cancelReasons()).toEqual(['repeat_blocked']);
      expect(h.results()).toEqual(['busy']);
      expect(h.count('transcribe_audio_artifact')).toBe(2);
      expect(h.count('report_transcript_delivery')).toBe(2);
      await h.edge('released');
      // A press sooner than this is a bounce of the blocked gesture.
      await h.advance(30);
      await h.doubleTap();
      expect(h.results()).toEqual(['busy', 'pasted']);
      expect(h.count('repeat_paste')).toBe(1);
    } finally { await h.releaseHeldCalls(); await h.dispose(); }
  }
);

test('turning repeat off between taps cancels the armed capture without delivery', async () => {
  const h = await repeatHarness();
  try {
    await h.edge('pressed');
    await h.advance(100);
    await h.edge('released');
    await h.commitSettings({ recopyOnDoubleTap: false });
    await h.advance(200);
    await h.edge('pressed');
    expect(h.count('repeat_paste')).toBe(0);
    expect(h.cancelReasons()).toEqual(['repeat_blocked']);
    expect(h.count('stop_audio_capture')).toBe(0);
    expect(h.results()).toEqual(['busy']);
  } finally { await h.dispose(); }
});

test('a tap queued behind an earlier stop reports busy without disturbing the earlier job', async () => {
  const h = await repeatHarness();
  try {
    h.hold('stop_audio_capture');
    await h.dictate();
    await h.doubleTap();
    expect(h.results()).toEqual(['busy']);
    expect(h.cancelReasons()).toEqual([]);
    await h.releaseHeldCalls();
    expect(h.count('start_audio_capture')).toBe(1);
    expect(h.count('repeat_paste')).toBe(0);
    expect(h.count('stop_audio_capture')).toBe(1);
    expect(h.count('transcribe_audio_artifact')).toBe(1);
    expect(h.count('deliver_transcript')).toBe(1);
    expect(h.count('report_transcript_delivery')).toBe(1);
  } finally { await h.releaseHeldCalls(); await h.dispose(); }
});

test('native automatic stop and overlapping work block repeat without a third transcription', async () => {
  const h = await repeatHarness();
  try {
    h.holdTranscriptions();
    await h.dictate();
    await h.edge('pressed');
    await h.advance(400);
    await h.captureEndsNatively();
    await h.edge('released');
    await h.finishTranscriptions(1);
    expect(h.count('deliver_transcript')).toBe(1);
    await h.doubleTap();
    expect(h.results()).toEqual(['busy']);
    expect(h.count('repeat_paste')).toBe(0);
    expect(h.count('transcribe_audio_artifact')).toBe(2);
    await h.finishTranscriptions();
    expect(h.count('deliver_transcript')).toBe(2);
  } finally { await h.dispose(); }
});

test.each(['settle', 'dispose', 'reconfigure'])('a second gesture during native repeat cannot replay or record on %s', async ending => {
  const h = await repeatHarness();
  try {
    h.holdCancels();
    await h.doubleTap();
    await h.edge('released');
    await h.doubleTap();
    expect(h.count('start_audio_capture')).toBe(1);
    expect(h.count('repeat_paste')).toBe(1);
    if (ending === 'dispose') await h.dispose();
    if (ending === 'reconfigure') await h.commitSettings({ pushToTalkShortcut: 'Alt+Space' });
    await h.releaseHeldCalls();
    expect(h.cancelReasons()).toEqual(ending === 'settle' ? [] : ['repeat_revoked']);
    expect(h.results()).toEqual(ending === 'settle' ? ['pasted'] : []);
    expect(h.count('transcribe_audio_artifact')).toBe(0);
  } finally { await h.releaseHeldCalls(); await h.dispose(); }
});

test('confirmed cancellation releases a pending start and a late success cannot cancel twice', async () => {
  const h = await repeatHarness();
  try {
    await h.dictate();
    h.holdStarts();
    await h.doubleTap();
    expect(h.cancelReasons()).toEqual([]);
    expect(h.count('repeat_paste')).toBe(1);
    expect(h.calls.find(([name]) => name === 'repeat_paste')![1]!.request).toEqual({ intentId: expect.any(String), sessionId: undefined });
    await h.edge('released');
    await h.edge('released');
    await h.advance(100);
    await h.edge('pressed');
    expect(h.count('start_audio_capture')).toBe(3);
    await h.releaseHeldCalls();
    expect(h.cancelReasons()).toEqual([]);
    expect(h.count('stop_audio_capture')).toBe(1);
    expect(h.count('transcribe_audio_artifact')).toBe(1);
    expect(h.count('repeat_paste')).toBe(1);
    // The next hold is an ordinary dictation: its own recording is transcribed, delivered and reported once.
    const { intentId } = h.calls.findLast(([name]) => name === 'start_audio_capture')![1]!.request as { intentId: string };
    const before = h.calls.length;
    await h.advance(400);
    await h.edge('released');
    await h.advance(80);
    const next = (command: string) => h.calls.slice(before).filter(([name]) => name === command).map(([, args]) => args!.request);
    expect(next('stop_audio_capture')).toEqual([expect.objectContaining({ sessionId: `session-${intentId}` })]);
    expect(next('transcribe_audio_artifact')).toEqual([expect.objectContaining({ artifactId: `artifact-session-${intentId}` })]);
    expect(next('deliver_transcript')).toEqual([expect.objectContaining({ text: 'Dictation 2' })]);
    expect(next('report_transcript_delivery')).toEqual([expect.objectContaining({ insertionMode: 'pasted' })]);
    await h.advance(1_000);
    expect(h.count('start_audio_capture')).toBe(3);
    expect(h.count('report_transcript_delivery')).toBe(2);
    expect(h.count('repeat_paste')).toBe(1);
    expect(h.cancelReasons()).toEqual([]);
    expect(h.results()).toEqual(['pasted']);
    expect(h.events.filter((event) => event.type === 'error')).toEqual([]);
  } finally { await h.releaseHeldCalls(); await h.dispose(); }
});

test('a gesture cannot cancel a recording already held by another start', async () => {
  const h = await repeatHarness();
  try {
    await h.dictate();
    await h.runtime.startRecording();
    await h.doubleTap();
    expect(h.cancelReasons()).toEqual([]);
    expect(h.count('copy_transcript')).toBe(0);
    expect(h.count('transcribe_audio_artifact')).toBe(1);
    expect(h.results()).toEqual(['cancelled']);
    expect(h.count('repeat_paste')).toBe(0);
    expect(h.nativeState()).toBe('recording');
  } finally { await h.dispose(); }
});

// Keep: a cancel that fails may leave the first tap's recording running, so the gesture stops there.
test('a failed cancel reports its error and copies nothing', async () => {
  const h = await repeatHarness({ cancelFails: true });
  try {
    await h.dictate();
    h.holdCancels();
    await h.doubleTap();
    // An automatic stop may have won the native race while the refusal is in flight.
    await h.captureEndsNatively();
    await h.edge('released');
    await h.edge('released');
    await h.advance(100);
    await h.releaseHeldCalls();
    expect(h.count('repeat_paste')).toBe(1);
    expect(h.cancelReasons()).toEqual([]);
    expect(h.count('stop_audio_capture')).toBe(1);
    expect(h.count('transcribe_audio_artifact')).toBe(1);
    expect(h.count('copy_transcript')).toBe(0);
    expect(h.events.filter((event) => event.type === 'error' || event.type === 'repeat_result'))
      .toEqual([{ type: 'repeat_result', outcome: 'cancelled' }]);
  } finally { await h.dispose(); }
});

test.each(['at start', 'after delivery'])('with the setting off %s a double tap stops and sends the short recording as before', async (when) => {
  const h = await repeatHarness({ recopyOnDoubleTap: when !== 'at start' });
  try {
    await h.dictate();
    // A committed change applies from the next press, with no restart.
    if (when === 'after delivery') await h.commitSettings({ recopyOnDoubleTap: false });
    await h.doubleTap();
    await h.edge('released');
    await h.advance(80);
    expect(h.count('copy_transcript')).toBe(0);
    expect(h.count('cancel_audio_capture')).toBe(0);
    expect(h.count('repeat_paste')).toBe(0);
    expect(h.calls.findLast(([name]) => name === 'start_audio_capture')![1]!.request).not.toHaveProperty('armRepeat');
    expect(h.count('transcribe_audio_artifact')).toBe(2);
  } finally { await h.dispose(); }
});

// Keep: only the gesture's cancel asks native to drop the error; other cancels keep their reason.
test('a settings change that cancels a held recording keeps its own cancel reason', async () => {
  const h = await repeatHarness();
  try {
    await h.dictate();
    await h.edge('pressed');
    await h.commitSettings({ pushToTalkShortcut: 'Alt+Space' });
    expect(h.cancelReasons()).toEqual(['dictation_cancelled']);
    expect(h.count('copy_transcript')).toBe(0);
  } finally { await h.dispose(); }
});

test('the dashboard runtime never listens for the shortcut, so it has no gesture', async () => {
  const h = await repeatHarness({ hotkeyOwner: false });
  try {
    expect(h.fnListening()).toBe(false);
    await h.runtime.startRecording();
    await h.runtime.stopRecording();
    expect(h.count('deliver_transcript')).toBe(1);
    expect(h.count('copy_transcript')).toBe(0);
  } finally { await h.dispose(); }
});

test('serialized levels reach the overlay light through live speech until stop or disposal', async () => {
  const h = await repeatHarness();
  // The overlay light reads this level each frame; the overlay suites cover how it paints.
  const overlay = initialOverlayState();
  const controller = createOverlayController(overlay, {
    reducedMotion: false, levelVisible: () => true, refreshPreviewWindow() {}, clearTerminalStateTimer() {},
    showTerminalStateTemporarily() {}
  });
  const unsubscribe = h.runtime.subscribe(event => controller.handleRuntimeEvent(event));
  const level = () => overlay.light.level;
  async function press() {
    await h.edge('pressed');
    const start = h.calls.findLast(([name]) => name === 'start_audio_capture')!;
    const { intentId } = start[1]!.request as { intentId: string };
    const sessionId = 'session-' + intentId;
    let sequence = 0;
    return {
      publish(value: number, session = sessionId) {
        h.nativeEvent('echo-audio-level', { intentId, sessionId: session, sequence: ++sequence, measuredAtMs: Date.now(), level: value });
      },
      partial(ordinal: number, text: string, changedWords: number[] = []) {
        h.nativeEvent('echo-partial-transcript', { dictationId: intentId, sessionId, ordinal, text, changedWords });
      }
    };
  }
  try {
    const first = await press();
    first.publish(0);
    expect(level()).toBe(0);
    await h.edge('released');
    await h.advance(80);
    first.partial(0, '  [Transcription gap]  ');
    first.publish(0.55067);
    expect(level()).toBe(0.55067);
    // The preview shows speech and a correction while the light keeps following the voice.
    first.partial(1, '[Transcription gap] speech');
    first.publish(1);
    expect(level()).toBe(1);
    first.partial(2, 'speech corrected', [1]);
    first.publish(0.4);
    expect(level()).toBe(0.4);
    first.publish(0.9, 'other-session');
    expect(level()).toBe(0.4);
    await h.captureEndsNatively();
    expect(level()).toBeNull();
    const second = await press();
    first.publish(1);
    expect(level()).toBeNull();
    second.publish(0.5);
    expect(level()).toBe(0.5);
    h.holdTranscriptions();
    await h.captureEndsNatively();
    second.publish(1);
    await h.edge('released');
    expect(level()).toBeNull();
    await h.finishTranscriptions();
    const third = await press();
    third.publish(1);
    expect(level()).toBe(1);
    const disposed = h.dispose();
    third.publish(1);
    expect(level()).toBeNull();
    await disposed;
  } finally { unsubscribe(); controller.dispose(); await h.finishTranscriptions(); }
});
