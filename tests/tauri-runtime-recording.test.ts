import { expect, test } from 'bun:test';
import { clientHarness } from './helpers/mount-svelte';
import { defaultSettings } from '../src/lib/core/settings';
import type { EchoRuntimeEvent, EchoSnapshot } from '../src/lib/core/types';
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
    snapshot = { ...snapshot, state };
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
          result = { transcript, corrections, delivery: { pasteAfterTranscription: true, restoreClipboard: false }, persistence: { saved: true }, jobSequence: 1, snapshot: publish('done') };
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
  const unsubscribe = runtime.subscribe(event => events.push(event));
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
    expect(calls.some(([name]) => name === 'deliver_transcript')).toBe(false);
    await runtime.stopRecording();
    expect(events.findLast(event => event.type === 'transcript_completed')).toMatchObject({ transcript, dictationId: intentId });
    const completion = events.findLast(event => event.type === 'transcript_completed');
    expect(completion?.transcript.text).toBe(finalText);
    expect(completion?.corrections).toEqual(hotkeyOwner ? corrections : undefined);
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

// Re-copy runs through the real runtime, hotkey controller, delivery queue and native command
// encoding. Only the native boundary, the Fn monitor and the clock are simulated.
type RecopyOptions = {
  recopyOnDoubleTap?: boolean; copyFails?: boolean; cancelFails?: boolean; hotkeyOwner?: boolean;
  deliverFails?: 'insertion_failed' | 'clipboard_failed'; unsaved?: boolean;
  /** Simulate a delayed idle projection after native cancellation has already succeeded. */
  cancelReturnsBeforeIdle?: boolean;
  /** Moves the hotkey clock forward on every read after the first at one instant, so a second read shows. */
  readStepMs?: number;
};

async function recopyHarness(options: RecopyOptions = {}) {
  const log: string[] = [];
  const calls: Array<[string, Record<string, unknown> | undefined]> = [];
  const listeners = new Map<string, (event: { payload: unknown }) => void>();
  const settings = { ...defaultSettings, pushToTalkShortcut: 'Fn', recopyOnDoubleTap: options.recopyOnDoubleTap ?? true };
  let sequence = 1, settingsRevision = 1, dictations = 0, captureSequence = 0, fnListener: ((event: FnEvent) => void) | undefined;
  let snapshot: EchoSnapshot = { mode: 'desktop', state: 'idle', activeProviderId: settings.providerId, activeShortcut: 'Fn' };
  const pendingTranscriptions: Array<() => void> = [];
  let holdTranscriptions = false;
  // Held native calls wait here until the test releases them, so a test can act between them.
  const heldStarts: Array<() => void> = [], heldCancels: Array<() => void> = [], heldSnapshotReads: Array<() => void> = [], heldCopies: Array<() => void> = [];
  let holdStarts = false, holdCancels = false, holdSnapshotReads = false, holdCopies = false;
  const publish = (next: Partial<EchoSnapshot>) => {
    snapshot = { ...snapshot, ...next };
    const envelope = { sequence: ++sequence, snapshot };
    listeners.get('echo-desktop-state')?.({ payload: envelope });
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
      const request = args?.request as Record<string, string> | undefined;
      let result: unknown;
      switch (command) {
        case 'get_persisted_settings': result = { revision: settingsRevision, settings }; break;
        case 'get_desktop_runtime_snapshot':
          if (holdSnapshotReads) await new Promise<void>((resolve) => heldSnapshotReads.push(resolve));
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
            snapshot: publish({ state: 'done', lastTranscript: transcript }) });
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
        case 'cancel_audio_capture':
          // Allow a native cancellation round trip.
          for (let i = 0; i < 10; i++) await Promise.resolve();
          if (holdCancels) await new Promise<void>((resolve) => heldCancels.push(resolve));
          if (options.cancelFails) throw new Error('native cancel refused');
          if (!options.cancelReturnsBeforeIdle) publish({ state: 'idle' });
          break;
        case 'copy_transcript':
          if (holdCopies) await new Promise<void>((resolve) => heldCopies.push(resolve));
          if (options.copyFails) throw new Error('native clipboard refused');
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
    holdSnapshotReads() { holdSnapshotReads = true; },
    holdCopies() { holdCopies = true; },
    heldSnapshotReads: () => heldSnapshotReads.length,
    /** Answers the oldest held snapshot read and keeps holding later ones. */
    async releaseSnapshotRead() { heldSnapshotReads.shift()!(); await settle(); },
    async releaseHeldCalls() {
      holdStarts = holdCancels = holdSnapshotReads = holdCopies = false;
      for (const release of [...heldStarts.splice(0), ...heldCancels.splice(0), ...heldSnapshotReads.splice(0), ...heldCopies.splice(0)]) release();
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

// Keep: the full gesture cancels the first tap's capture, copies the delivered text and notifies after the idle snapshot.
test('a double tap inside the window cancels the first tap and copies the delivered transcript once', async () => {
  const h = await recopyHarness();
  try {
    await h.dictate();
    expect(h.count('deliver_transcript')).toBe(1);
    const transcriptions = h.count('transcribe_audio_artifact');
    await h.advance(5_000);
    const before = h.calls.length;
    await h.doubleTap();
    // No paste, delivery report or history write: the gesture issues only these native calls.
    expect([...new Set(h.calls.slice(before).map(([name]) => name))].sort())
      .toEqual(['cancel_audio_capture', 'copy_transcript', 'get_desktop_runtime_snapshot', 'start_audio_capture']);
    expect(h.calls.filter(([name]) => name === 'copy_transcript'))
      .toEqual([['copy_transcript', { request: { text: 'Dictation 1' } }]]);
    // Native settles only this reason's cancel without an error in the desktop snapshot.
    expect(h.cancelReasons()).toEqual(['recopy_gesture']);
    expect(h.count('transcribe_audio_artifact')).toBe(transcriptions);
    expect(h.count('report_transcript_delivery')).toBe(1);
    expect(h.events.filter((event) => event.type === 'transcript_recopied')).toHaveLength(1);
    expect(h.events.filter((event) => event.type === 'error')).toEqual([]);
    // The first tap shows its recording state, then the cancel's idle snapshot precedes the notice.
    // This simulated cancel publishes idle before it returns; the next test covers a delayed projection.
    const order = ['event:state_changed:recording', 'cancel_audio_capture', 'event:state_changed:idle', 'copy_transcript',
      'event:transcript_recopied']
      .map((entry) => h.log.lastIndexOf(entry));
    expect(order).toEqual([...order].sort((a, b) => a - b));
    // The gesture repeats until the window ends.
    await h.edge('released');
    await h.advance(1_000);
    await h.doubleTap();
    expect(h.count('copy_transcript')).toBe(2);
  } finally { await h.dispose(); }
});

// Keep the notice for its full 2 000 ms even if idle reaches the overlay late.
test('the overlay keeps the copy notice through a delayed idle snapshot', async () => {
  const h = await recopyHarness({ cancelReturnsBeforeIdle: true });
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
    if (event.type === 'transcript_recopied') nativeStateAtNotice.push(h.nativeState());
    controller.handleRuntimeEvent(event);
  });
  try {
    await h.dictate();
    await h.advance(5_000);
    await h.doubleTap();
    expect(h.calls.filter(([name]) => name === 'copy_transcript'))
      .toEqual([['copy_transcript', { request: { text: 'Dictation 1' } }]]);
    expect(nativeStateAtNotice).toEqual(['recording']);
    expect(h.log.slice(h.log.lastIndexOf('cancel_audio_capture'))).not.toContain('event:state_changed:idle');
    expect([overlay.copyNotice, overlayPresentation(overlay).statusTone]).toEqual(['Copied latest message', 'copied']);
    advanceOverlay(500);
    await h.nativeCancelSettles();
    expect(h.log.at(-1)).toBe('event:state_changed:idle');
    expect([overlay.copyNotice, overlayPresentation(overlay).statusTone]).toEqual(['Copied latest message', 'copied']);
    advanceOverlay(1_999);
    expect(overlay.copyNotice).toBe('Copied latest message');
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

// Keep: the window is measured from the delivery; an earlier re-copy inside it does not extend it.
// The check uses the first press's own timestamp. The clock moves on every read, so a check that read
// it again would see a press at exactly 10 000 ms as later.
test.each([[10_000, 1], [10_001, 0]])('a double tap starting %d ms after delivery copies again %d times', async (delay, copies) => {
  const h = await recopyHarness({ readStepMs: 0.1 });
  try {
    h.holdTranscriptions();
    await h.dictate();
    await h.advance(1_000);
    // The delivery settles here and is the first clock read at this instant, so the slot is armed at 1 480 ms.
    await h.finishTranscriptions();
    await h.doubleTap();
    await h.edge('released');
    expect(h.count('copy_transcript')).toBe(1);
    await h.advance(delay - 300);
    await h.doubleTap();
    await h.edge('released');
    await h.advance(80);
    expect(h.count('copy_transcript')).toBe(1 + copies);
    // Outside the window the second tap finishes the short recording as before.
    expect(h.count('transcribe_audio_artifact')).toBe(copies ? 1 : 2);
    await h.finishTranscriptions();
  } finally { await h.dispose(); }
});

// Keep: the first press binds the gesture to the re-copy slot it read, and every step after an await
// checks that binding. Disposal, a stopped recording or a newer delivery while the gesture waits for
// native state means nothing is copied. While it waits for the clipboard, the write is already sent
// and stands, so only the notice (or the error of a failing copy) is withheld; that includes native
// publishing the bound transcript's deletion, which leaves the slot in place. The window running out
// or the setting turning off after the first press does not stop a bound gesture.
const nothingCopied = 'nothing is copied and no notice shows';
const stillCopies = 'it still copies and shows the notice';
const writeStands = 'the write already sent stands and no notice shows';
test.each([
  ['a newer delivery', 'cancel', nothingCopied, 0, {}],
  ['disposal', 'cancel', nothingCopied, 0, {}],
  ['the window running out', 'cancel', stillCopies, 1, {}],
  ['the setting turning off', 'cancel', stillCopies, 1, {}],
  ['disposal', 'snapshot refresh', nothingCopied, 0, {}],
  ['a stopped recording', 'snapshot refresh', nothingCopied, 0, {}],
  ['a newer delivery', 'snapshot refresh', nothingCopied, 0, {}],
  ['disposal', 'copy', writeStands, 0, {}],
  ['a newer delivery', 'copy', writeStands, 0, {}],
  ['a stopped recording', 'copy', 'the failing write already sent stands and no error shows', 0, { copyFails: true }],
  ['the transcript\'s deletion', 'copy', writeStands, 0, {}],
  ['the transcript\'s deletion', 'copy', 'the failing write already sent stands and no error shows', 0, { copyFails: true }]
] as const)('%s during the gesture\'s %s: %s', async (interference, phase, _outcome, notices, options) => {
  const h = await recopyHarness(options);
  try {
    // Dictation 1 is delivered and opens the window; dictation 2 is still transcribing.
    h.holdTranscriptions();
    await h.dictate();
    await h.dictate();
    await h.finishTranscriptions(1);
    // The first press lands 9 700 ms into the window, so the 10 seconds can run out while the gesture waits.
    await h.advance(9_700);
    await h.edge('pressed');
    await h.advance(100);
    await h.edge('released');
    await h.advance(200);
    if (phase === 'cancel') h.holdCancels();
    if (phase === 'snapshot refresh') h.holdSnapshotReads();
    if (phase === 'copy') h.holdCopies();
    await h.edge('pressed');
    if (phase === 'cancel') expect(h.cancelReasons()).toEqual(['recopy_gesture']);
    if (phase === 'snapshot refresh') {
      // The cancel refreshes native state first. Answering it lets the gesture send its own refresh.
      expect(h.heldSnapshotReads()).toBe(1);
      await h.releaseSnapshotRead();
      expect(h.heldSnapshotReads()).toBe(1);
    }
    const copiesBefore = phase === 'copy' ? 1 : 0;
    expect(h.count('copy_transcript')).toBe(copiesBefore);
    if (interference === 'disposal') await h.dispose();
    if (interference === 'a newer delivery') {
      await h.finishTranscriptions();
      expect(h.count('deliver_transcript')).toBe(2);
    }
    if (interference === 'a stopped recording') {
      await h.edge('released');
      await h.dictate();
      expect(h.count('stop_audio_capture')).toBe(3);
    }
    // Native drops the deleted record from the snapshot but has no way to clear the renderer's slot.
    if (interference === 'the transcript\'s deletion') h.publish({ lastTranscript: undefined });
    if (interference === 'the window running out') await h.advance(1_000);
    if (interference === 'the setting turning off') await h.commitSettings({ recopyOnDoubleTap: false });
    const snapshotReads = h.count('get_desktop_runtime_snapshot');
    await h.releaseHeldCalls();
    // The cancel refreshes native state once; the gesture sends its own refresh only while still bound.
    if (phase === 'cancel') expect(h.count('get_desktop_runtime_snapshot') - snapshotReads).toBe(1 + notices);
    // The first tap's recording is cancelled in every case.
    expect(h.cancelReasons()).toEqual(['recopy_gesture']);
    expect(h.calls.filter(([name]) => name === 'copy_transcript').map(([, args]) => args))
      .toEqual(Array(Math.max(copiesBefore, notices)).fill({ request: { text: 'Dictation 1' } }));
    expect(h.events.filter((event) => event.type === 'transcript_recopied' || event.type === 'error'))
      .toEqual(Array(notices).fill({ type: 'transcript_recopied' }));
  } finally {
    await h.finishTranscriptions();
    await h.dispose();
  }
});

// Keep: a re-copy neither closes nor replaces the slot, so a second gesture started while the first
// still waits for the clipboard binds the same slot. SPEC's "two double taps inside one window: both
// copy" then holds for overlapping gestures too: two copies of the same text and two notices.
test('a second double tap while the first re-copy waits for the clipboard copies again', async () => {
  const h = await recopyHarness();
  try {
    await h.dictate();
    h.holdCopies();
    await h.doubleTap();
    await h.edge('released');
    await h.advance(100);
    await h.doubleTap();
    expect(h.cancelReasons()).toEqual(['recopy_gesture', 'recopy_gesture']);
    expect(h.count('copy_transcript')).toBe(2);
    expect(h.events.some((event) => event.type === 'transcript_recopied')).toBe(false);
    await h.releaseHeldCalls();
    expect(h.calls.filter(([name]) => name === 'copy_transcript').map(([, args]) => args))
      .toEqual(Array(2).fill({ request: { text: 'Dictation 1' } }));
    expect(h.events.filter((event) => event.type === 'transcript_recopied' || event.type === 'error'))
      .toEqual(Array(2).fill({ type: 'transcript_recopied' }));
  } finally { await h.dispose(); }
});

test('a dictation stopped for transcription closes the window before its own delivery', async () => {
  const h = await recopyHarness();
  try {
    await h.dictate();
    h.holdTranscriptions();
    await h.dictate();
    await h.doubleTap();
    expect(h.count('copy_transcript')).toBe(0);
    // Unarmed, the second tap finished a third, short dictation.
    await h.edge('released');
    await h.advance(80);
    await h.finishTranscriptions();
    expect(h.count('deliver_transcript')).toBe(3);
    // Each newer delivery replaces the slot, so the next double tap copies the newest one.
    await h.advance(1_000);
    await h.doubleTap();
    expect(h.calls.filter(([name]) => name === 'copy_transcript').map(([, args]) => args))
      .toEqual([{ request: { text: 'Dictation 3' } }]);
  } finally { await h.dispose(); }
});

test('a recording that native ends with an artifact closes the window before its own delivery', async () => {
  const h = await recopyHarness();
  try {
    await h.dictate();
    h.holdTranscriptions();
    await h.edge('pressed');
    await h.advance(400);
    await h.captureEndsNatively();
    expect(h.count('stop_audio_capture')).toBe(2);
    await h.edge('released');
    await h.advance(1_000);
    await h.doubleTap();
    expect(h.count('copy_transcript')).toBe(0);
    await h.finishTranscriptions();
  } finally { await h.dispose(); }
});

// Keep: the gesture only checks the hotkey phase, so an older dictation still transcribing does not
// block it, and it copies the transcript its window belongs to.
test('a double tap while a newer dictation transcribes copies the delivered one', async () => {
  const h = await recopyHarness();
  try {
    h.holdTranscriptions();
    await h.dictate();
    await h.dictate();
    await h.finishTranscriptions(1);
    expect(h.count('deliver_transcript')).toBe(1);
    await h.doubleTap();
    expect(h.calls.filter(([name]) => name === 'copy_transcript').map(([, args]) => args))
      .toEqual([{ request: { text: 'Dictation 1' } }]);
    await h.finishTranscriptions();
  } finally { await h.dispose(); }
});

// Keep: every settled delivery opens the window, including a failed paste and an unsaved transcript,
// and the re-copy reads the snapshot rather than history.
test.each([
  ['insertion_failed', { deliverFails: 'insertion_failed' }],
  ['clipboard_failed', { deliverFails: 'clipboard_failed' }],
  ['unsaved', { unsaved: true }]
] as const)('a %s delivery opens the window and the double tap copies it', async (_case, options) => {
  const h = await recopyHarness(options);
  try {
    await h.dictate();
    expect(h.count('deliver_transcript')).toBe(1);
    await h.doubleTap();
    expect(h.calls.filter(([name]) => name === 'copy_transcript').map(([, args]) => args))
      .toEqual([{ request: { text: 'Dictation 1' } }]);
    expect(h.events.filter((event) => event.type === 'transcript_recopied')).toHaveLength(1);
  } finally { await h.dispose(); }
});

test.each([
  ['deleted', undefined],
  ['replaced', ['other', 'Other text']],
  ['emptied', ['transcript-1', '']]
] as const)('a %s latest transcript is not copied and shows nothing', async (_case, replacement) => {
  const h = await recopyHarness();
  try {
    await h.dictate();
    h.publish({ state: 'idle', lastTranscript: replacement ? h.record(replacement[0], replacement[1]) : undefined });
    await h.doubleTap();
    expect(h.count('cancel_audio_capture')).toBe(1);
    expect(h.count('copy_transcript')).toBe(0);
    expect(h.events.filter((event) => event.type === 'transcript_recopied' || event.type === 'error')).toEqual([]);
  } finally { await h.dispose(); }
});

test('a failed copy reports clipboard_failed and no copy notice', async () => {
  const h = await recopyHarness({ copyFails: true });
  try {
    await h.dictate();
    await h.doubleTap();
    expect(h.count('copy_transcript')).toBe(1);
    expect(h.events.filter((event) => event.type === 'error'))
      .toEqual([{ type: 'error', code: 'clipboard_failed', message: 'Transcript could not be copied.' }]);
    expect(h.events.some((event) => event.type === 'transcript_recopied')).toBe(false);
  } finally { await h.dispose(); }
});

test('confirmed cancellation releases a pending start and a late success cannot cancel twice', async () => {
  const h = await recopyHarness();
  try {
    await h.dictate();
    h.holdStarts();
    await h.doubleTap();
    expect(h.cancelReasons()).toEqual(['recopy_gesture']);
    expect(h.count('copy_transcript')).toBe(1);
    await h.edge('released');
    await h.edge('released');
    await h.advance(100);
    await h.edge('pressed');
    expect(h.count('start_audio_capture')).toBe(3);
    await h.releaseHeldCalls();
    expect(h.cancelReasons()).toEqual(['recopy_gesture']);
    expect(h.count('stop_audio_capture')).toBe(1);
    expect(h.count('transcribe_audio_artifact')).toBe(1);
    expect(h.count('copy_transcript')).toBe(1);
  } finally { await h.releaseHeldCalls(); await h.dispose(); }
});

test('a gesture cannot cancel a recording already held by another start', async () => {
  const h = await recopyHarness();
  try {
    await h.dictate();
    await h.runtime.startRecording();
    await h.doubleTap();
    expect(h.cancelReasons()).toEqual([]);
    expect(h.count('copy_transcript')).toBe(0);
    expect(h.count('transcribe_audio_artifact')).toBe(1);
    expect(h.events.filter(event => event.type === 'error')).toHaveLength(1);
    expect(h.nativeState()).toBe('recording');
  } finally { await h.dispose(); }
});

// Keep: a cancel that fails may leave the first tap's recording running, so the gesture stops there.
test('a failed cancel reports its error and copies nothing', async () => {
  const h = await recopyHarness({ cancelFails: true });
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
    expect(h.cancelReasons()).toEqual(['recopy_gesture']);
    expect(h.count('stop_audio_capture')).toBe(1);
    expect(h.count('transcribe_audio_artifact')).toBe(1);
    expect(h.count('copy_transcript')).toBe(0);
    expect(h.events.filter((event) => event.type === 'error' || event.type === 'transcript_recopied'))
      .toEqual([expect.objectContaining({ type: 'error', message: 'native cancel refused' })]);
  } finally { await h.dispose(); }
});

test.each(['at start', 'after delivery'])('with the setting off %s a double tap stops and sends the short recording as before', async (when) => {
  const h = await recopyHarness({ recopyOnDoubleTap: when !== 'at start' });
  try {
    await h.dictate();
    // A committed change applies from the next press, with no restart.
    if (when === 'after delivery') await h.commitSettings({ recopyOnDoubleTap: false });
    await h.doubleTap();
    await h.edge('released');
    await h.advance(80);
    expect(h.count('copy_transcript')).toBe(0);
    expect(h.count('cancel_audio_capture')).toBe(0);
    expect(h.count('transcribe_audio_artifact')).toBe(2);
  } finally { await h.dispose(); }
});

// Keep: only the gesture's cancel asks native to drop the error; other cancels keep their reason.
test('a settings change that cancels a held recording keeps its own cancel reason', async () => {
  const h = await recopyHarness();
  try {
    await h.dictate();
    await h.edge('pressed');
    await h.commitSettings({ pushToTalkShortcut: 'Alt+Space' });
    expect(h.cancelReasons()).toEqual(['dictation_cancelled']);
    expect(h.count('copy_transcript')).toBe(0);
  } finally { await h.dispose(); }
});

test('the dashboard runtime never listens for the shortcut, so it has no gesture', async () => {
  const h = await recopyHarness({ hotkeyOwner: false });
  try {
    expect(h.fnListening()).toBe(false);
    await h.runtime.startRecording();
    await h.runtime.stopRecording();
    expect(h.count('deliver_transcript')).toBe(1);
    expect(h.count('copy_transcript')).toBe(0);
  } finally { await h.dispose(); }
});

test('serialized levels reach the intact recording orb until speech, automatic stop or disposal', async () => {
  const ui = await clientHarness(new URL('../src/lib/ui/overlay/OverlayApp.svelte', import.meta.url));
  ui.reduced(true);
  const h = await recopyHarness();
  ui.mount({ createRuntime: () => h.runtime });
  const light = () => ui.target.querySelector<import('happy-dom').HTMLElement>('.recording-level');
  async function press() {
    await h.edge('pressed');
    ui.flush();
    const start = h.calls.findLast(([name]) => name === 'start_audio_capture')!;
    const { intentId } = start[1]!.request as { intentId: string };
    const sessionId = 'session-' + intentId;
    let sequence = 0;
    return {
      publish(level: number) {
        h.nativeEvent('echo-audio-level', { intentId, sessionId, sequence: ++sequence, measuredAtMs: Date.now(), level });
        ui.flush();
      },
      partial(ordinal: number, text: string) {
        h.nativeEvent('echo-partial-transcript', { dictationId: intentId, sessionId, ordinal, text, changedWords: [] });
        ui.flush();
      }
    };
  }
  try {
    const first = await press();
    first.publish(0);
    expect(light()?.classList.contains('fixed')).toBe(true);
    await h.edge('released');
    await h.advance(80);
    first.partial(0, '  [Transcription gap]  ');
    first.publish(0.55067);
    expect(light()?.style.getPropertyValue('--level')).toBe('0.55067');
    first.partial(1, '[Transcription gap] speech');
    first.partial(2, '');
    first.publish(1);
    expect(light()).toBeNull();
    await h.captureEndsNatively();
    const second = await press();
    first.publish(1);
    expect(light()).toBeNull();
    second.publish(0.5);
    expect(light()?.style.getPropertyValue('--level')).toBe('0.5');
    h.holdTranscriptions();
    await h.captureEndsNatively();
    second.publish(1);
    await h.edge('released');
    expect(light()).toBeNull();
    await h.finishTranscriptions();
    const third = await press();
    third.publish(1);
    expect(light()).not.toBeNull();
    const disposed = h.dispose();
    third.publish(1);
    expect(light()).toBeNull();
    await disposed;
  } finally { await h.finishTranscriptions(); await ui.cleanup(); }
});
