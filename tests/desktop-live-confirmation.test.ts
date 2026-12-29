import { expect, test } from 'bun:test';
import { defaultSettings } from '../src/lib/core/settings';
import type { EchoRuntimeEvent, EchoSnapshot, RepeatOutcome } from '../src/lib/core/types';
import { createDesktopRuntime } from '../src/lib/runtime/desktop/desktop-runtime';
import type { FnEvent, HotkeyClock } from '../src/lib/runtime/desktop/hotkey-controller';
import type { NativeCaptureBoundary } from '../src/lib/runtime/desktop/native-capture-client';

type Source = 'Fn' | 'Shortcut' | 'Fallback';
const sources: Source[] = ['Fn', 'Shortcut', 'Fallback'];
type Options = {
  source?: Source;
  repeat?: boolean;
  /** Native answers like a recording that is sent in finished pieces. */
  recorded?: boolean;
  /** What one reading of the clock is rounded down to. */
  grainMs?: number;
};
type Request = Record<string, string>;
type Shortcut = { state: 'Pressed' | 'Released' };

/** The whole renderer over a native side that keeps the audio of a live recording until it is confirmed. */
async function harness({ source = 'Fn', repeat = true, recorded = false, grainMs }: Options = {}) {
  /** What happened when: the microphone opens, the audio goes, and the recording ends. */
  const log: Array<[string, number]> = [];
  const calls: Array<[string, Request | undefined]> = [];
  const listeners = new Map<string, (event: { payload: unknown }) => void>();
  const held = new Map<string, Array<() => void>>();
  const refuses = new Set<string>();
  const settings = {
    ...defaultSettings, recopyOnDoubleTap: repeat, fallbackShortcut: 'Control+K',
    pushToTalkShortcut: source === 'Shortcut' ? 'Control+J' : 'Fn'
  };
  let now = 0, revision = 1, sequence = 1, sessions = 0, captures = 10;
  let recording: { intentId: string; sessionId: string; confirmed: boolean } | undefined;
  /** The newest gesture in a running recording, and the captures that were discarded before their start replied. */
  let gesture: { id: string; isNamed: boolean } | undefined;
  const discarded = new Set<string>();
  /** What the next claims answer. A `cancelled` one leaves the recording alone, as native does for a gesture it does not know. */
  let claimed: RepeatOutcome = 'pasted';
  /** The recording that native has begun to end itself, and what its end will report. */
  let ending: { intentId: string; sessionId: string; error: string } | undefined;
  /** Native closes the running recording for good, so no gesture can take it away. An `interrupted` one is offered for recovery. */
  let stopping: { interrupted: boolean } | undefined;
  /** The finished audio of a recording that native ended. It stays there beside the next recording until it is asked for. */
  let sealed: { intentId: string; sessionId: string; interrupted: boolean } | undefined;
  let fn: ((event: FnEvent) => void) | undefined;
  let shortcut: ((event: Shortcut) => void) | undefined;
  let snapshot: EchoSnapshot = {
    mode: 'desktop', state: 'idle', activeProviderId: settings.providerId, activeShortcut: 'Fn'
  };
  const publish = (state: EchoSnapshot['state']) => {
    snapshot = { ...snapshot, state };
    const envelope = { sequence: ++sequence, snapshot };
    listeners.get('echo-desktop-state')?.({ payload: envelope });
    return envelope;
  };
  const refusal = (stage: string) => ({ code: 'invalid_reservation', stage, phase: 'idle', retryable: false, activePurpose: null });
  const capture = (event: Record<string, unknown>) => listeners.get('echo-audio-capture')!({ payload: {
    elapsedMs: 200, limitMs: 600_000, artifactBytes: 0, artifactCount: 0, artifactId: null, callbackCount: 1, error: null,
    hasObservedCallback: true, lastError: null, purpose: 'push_to_talk', sampleCount: 1, sequence: ++captures, ...event
  } });
  const discard = (outcome: string) => {
    const { intentId, sessionId } = recording!;
    discarded.add(intentId);
    recording = undefined;
    publish('idle');
    capture({ intentId, sessionId, outcome, phase: 'idle', error: 'capture_cancelled', lastError: 'capture_cancelled' });
  };
  const respond = (command: string, request: Request) => {
    const own = recording?.intentId === request?.intentId
      && (request?.sessionId === undefined || recording?.sessionId === request.sessionId);
    switch (command) {
      case 'get_persisted_settings': return { revision, settings };
      case 'get_desktop_runtime_snapshot': return { sequence, snapshot };
      case 'start_audio_capture':
        // Native is still sealing the recording before this one.
        if (recording && stopping) throw { ...refusal('reserve'), code: 'microphone_busy', phase: 'stopping' };
        recording = { intentId: request.intentId, sessionId: `session-${++sessions}`, confirmed: false };
        stopping = undefined;
        log.push(['records', now]);
        publish('recording');
        return { intentId: recording.intentId, sessionId: recording.sessionId, purpose: 'push_to_talk', phase: 'recording',
          channelCount: 1, sampleRate: 48000, sampleFormat: 'f32', ...(!recorded && { liveConfirmationRequired: true }) };
      case 'confirm_live_dictation':
        if (!recording || !own || recording.confirmed || recorded) throw refusal('confirm');
        recording.confirmed = true;
        log.push(['sends', now]);
        return null;
      case 'stop_audio_capture': {
        // Native looks for finished audio of exactly this session first, and leaves what runs by then alone.
        const isSealed = sealed?.intentId === request.intentId && sealed.sessionId === request.sessionId;
        if (!own && !isSealed) throw refusal('stop');
        const isInterrupted = isSealed ? sealed!.interrupted : stopping?.interrupted;
        log.push(['stops', now]);
        if (isSealed) sealed = undefined;
        else {
          recording = undefined;
          publish('stopping');
        }
        return { artifactId: 'artifact', sessionId: request.sessionId, purpose: 'push_to_talk', mimeType: 'audio/wav',
          byteSize: 1024, channelCount: 1, durationMs: 500, sampleRate: 48000,
          ...(isInterrupted && { interrupted: true, interruption: { token: 'synthetic-offer', expiresInMs: 60_000 } }) };
      }
      case 'repeat_paste:arm':
        if (!own || stopping) return 'cancelled';
        gesture = { id: request.gestureId, isNamed: request.sessionId !== undefined };
        return 'armed';
      case 'repeat_paste:stage':
        if (!own || stopping || gesture?.id !== request.gestureId || (gesture.isNamed && !request.sessionId)) return 'cancelled';
        if (request.sessionId) {
          log.push(['closes', now]);
          return 'staged';
        }
        discard('cancelled_during_start');
        log.push(['discards', now]);
        return 'discarded';
      case 'repeat_paste:claim':
        if (stopping || gesture?.id !== request.gestureId || claimed === 'cancelled') return 'cancelled';
        gesture = undefined;
        if (own) discard('recopy_gesture');
        log.push(['repeats', now]);
        return claimed;
      case 'cancel_audio_capture':
      case 'repeat_paste':
        if (request.reason === 'repeat_revoked') return null;
        if (stopping && request.reason === 'repeat_blocked') throw refusal('recopy_cancel');
        if (own) recording = undefined;
        // A cancel that comes before that end replaces what it reports.
        if (ending?.intentId === request.intentId) ending.error = 'capture_cancelled';
        log.push([command === 'repeat_paste' ? 'repeats' : 'cancels', now]);
        publish('idle');
        return command === 'repeat_paste' ? 'pasted' : null;
      case 'transcribe_audio_artifact': {
        const transcript = { id: 'transcript', text: 'prueba', createdAt: '2026-12-01T00:00:00Z', durationMs: 500,
          providerId: settings.providerId, source: 'desktop', insertionMode: 'manual',
          audio: { mimeType: 'audio/wav', byteSize: 1024 },
          timings: { recordingMs: 500, blobReadyMs: 0, uploadMs: 0, stopToTranscriptMs: 20 } };
        return { transcript, delivery: { pasteAfterTranscription: true, restoreClipboard: true },
          // A capture that runs by now goes before the outcome of an older one.
          persistence: { saved: true }, jobSequence: 1, snapshot: publish(recording ? 'recording' : 'done') };
      }
      case 'deliver_transcript': return 'pasted';
      case 'report_transcript_delivery': return { historyRevision: 1 };
      default: throw new Error(`Unexpected native command: ${command}`);
    }
  };
  const boundary: NativeCaptureBoundary = {
    async invoke<T>(command: string, args?: Record<string, unknown>): Promise<T> {
      const request = args?.request as Request;
      calls.push([command, request]);
      // Each step of a gesture can be held or refused by itself.
      if (request?.action) command += `:${request.action}`;
      if (refuses.has(command)) {
        const late = held.get(command);
        if (late) await new Promise<void>(resolve => late.push(resolve));
        throw refusal(command);
      }
      // Native does its work when it is asked. Only its reply can come late.
      const result = JSON.parse(JSON.stringify(respond(command, request)));
      const waiting = held.get(command);
      if (waiting) await new Promise<void>(resolve => waiting.push(resolve));
      if (command === 'start_audio_capture' && discarded.has(request.intentId)) {
        throw { ...refusal('begin'), code: 'capture_cancelled' };
      }
      return result as T;
    },
    async listen<T>(name: string, listener: (event: { payload: T }) => void) {
      listeners.set(name, ({ payload }) => listener({ payload: payload as T }));
      return () => { listeners.delete(name); };
    }
  };
  const timers = new Set<{ at: number; run: () => void }>();
  const clock: HotkeyClock = {
    now: () => grainMs ? Math.floor(now / grainMs) * grainMs : now,
    schedule(run, delayMs) {
      const timer = { at: now + delayMs, run };
      timers.add(timer);
      return () => { timers.delete(timer); };
    }
  };
  const settle = async () => { for (let i = 0; i < 50; i++) await Promise.resolve(); };
  const runtime = createDesktopRuntime({
    boundary, hotkeyOwner: true, hotkeyClock: clock, syncDiagnostics: async () => {},
    hotkeyBoundary: {
      listenFn: async (listener) => { fn = listener; return () => {}; },
      register: async (_, listener) => { shortcut = listener; },
      unregister: async () => { shortcut = undefined; },
      setFnCaptureEnabled: async () => source !== 'Fallback'
    }
  });
  const events: EchoRuntimeEvent[] = [];
  runtime.subscribe(event => { events.push(event); });
  await runtime.getSnapshot();
  await settle();
  const edge = async (pressed: boolean) => {
    if (source === 'Fn') fn!({ state: pressed ? 'pressed' : 'released' });
    else shortcut!({ state: pressed ? 'Pressed' : 'Released' });
    await settle();
  };
  const advance = async (ms: number) => {
    const target = now + ms;
    for (;;) {
      const next = [...timers].sort((a, b) => a.at - b.at)[0];
      if (!next || next.at > target) break;
      now = Math.max(now, next.at);
      timers.delete(next);
      next.run();
      await settle();
    }
    now = target;
  };
  return {
    runtime, log, calls, advance, settle,
    press: () => edge(true), release: () => edge(false),
    /** Time passes and every timer is late. */
    async stall(ms: number) { now += ms; },
    /** One short press. */
    async tap() { await edge(true); await advance(100); await edge(false); },
    /** A recording of any length that one short tap started. */
    async latch(ms = 1_702) { await edge(true); await advance(100); await edge(false); await advance(ms); },
    claims(outcome: RepeatOutcome) { claimed = outcome; },
    emit(name: string, payload: unknown) { listeners.get(name)?.({ payload }); },
    capture,
    current: () => recording!,
    events,
    actions: () => calls.flatMap(([name, request]) => name === 'repeat_paste' ? [request!.action ?? 'first'] : []),
    refuse(command: string) { refuses.add(command); },
    accept(command: string) { refuses.delete(command); },
    hold(command: string) { held.set(command, []); },
    async reply(command: string) {
      const waiting = held.get(command)!;
      held.delete(command);
      for (const resolve of waiting) resolve();
      await settle();
    },
    async commit(patch: Partial<typeof settings>) {
      Object.assign(settings, patch);
      listeners.get('echo-settings-committed')!({ payload: { revision: ++revision, changedFields: Object.keys(patch) } });
      await settle();
    },
    /** Native ends the recording itself, with its audio or with an error. */
    async endsNatively(error: string | null = null) {
      const { intentId, sessionId } = recording!;
      listeners.get('echo-audio-capture')!({ payload: {
        elapsedMs: 200, limitMs: 600_000, artifactBytes: 1024, artifactCount: 1, artifactId: error ? null : 'artifact',
        callbackCount: 1, error, hasObservedCallback: true, intentId, lastError: error,
        outcome: error ? 'stream_failed' : 'artifact_created', phase: 'idle', purpose: 'push_to_talk',
        sampleCount: 1, sequence: 1, sessionId
      } });
      await settle();
    },
    /** Native has already ended the recording and says so, with a cancel or with nothing wrong. */
    async hasEnded(error: 'capture_cancelled' | null) {
      const { intentId, sessionId } = recording!;
      recording = undefined;
      publish('stopping');
      listeners.get('echo-audio-capture')!({ payload: {
        elapsedMs: 200, limitMs: 600_000, artifactBytes: 0, artifactCount: 0, artifactId: null, callbackCount: 1, error,
        hasObservedCallback: true, intentId, lastError: error, outcome: error ? 'cancelled' : 'artifact_created',
        phase: 'idle', purpose: 'push_to_talk', sampleCount: 1, sequence: 1, sessionId
      } });
      await settle();
    },
    /** Native has begun to end the recording. The overlay may not have heard of it yet. */
    async stopsNatively({ interrupted = false, isHeard = true } = {}) {
      const { intentId, sessionId } = recording!;
      stopping = { interrupted };
      publish('stopping');
      if (isHeard) capture({ intentId, sessionId, interrupted, phase: 'stopping', outcome: 'stop_requested' });
      await settle();
    },
    /** Native has finished the audio of the recording that it was ending, or found none in it. The overlay may never hear of it. */
    async seals({ isTold = true, isEmpty = false } = {}) {
      const { intentId, sessionId } = recording!, { interrupted } = stopping!;
      if (!isEmpty) sealed = { intentId, sessionId, interrupted };
      recording = stopping = undefined;
      publish(isEmpty ? 'error' : 'idle');
      if (isTold) capture({ intentId, sessionId, interrupted, phase: 'idle', outcome: 'artifact_created', artifactId: 'artifact' });
      await settle();
    },
    /** Native has let go of the recording that it was ending. */
    isOver() { recording = stopping = undefined; },
    /** The microphone goes away. Native refuses everything for the recording from now on. */
    async losesMicrophone() {
      ending = { ...recording!, error: 'device_unavailable' };
      recording = undefined;
      publish('stopping');
      await settle();
    },
    /** The stream is closed, and native says why the recording ended. */
    async reportsLoss(sessionId = ending!.sessionId) {
      const { intentId, error } = ending!;
      publish('error');
      listeners.get('echo-audio-capture')!({ payload: {
        elapsedMs: 200, limitMs: 600_000, artifactBytes: 0, artifactCount: 0, artifactId: null, callbackCount: 1, error,
        hasObservedCallback: true, intentId, interrupted: true, lastError: error, outcome: 'stop_failed', phase: 'idle',
        purpose: 'push_to_talk', sampleCount: 1, sequence: 2, sessionId
      } });
      await settle();
    },
    messages: () => events.filter(event => event.type === 'error').map(event => event.message),
    requests: (command: string) => calls.filter(([name]) => name === command).map(([, request]) => request!),
    errors: () => events.filter(event => event.type === 'error').map(event => event.code),
    repeats: () => events.filter(event => event.type === 'repeat_result').map(event => event.outcome),
    delivered: () => calls.filter(([name]) => name === 'deliver_transcript').length,
    dispose: () => runtime.dispose()
  };
}

// Keep: a second press up to and including 500 ms after the first repeats the last text, so nothing of
// the recording may leave before that moment has passed. The microphone never waits for it.
for (const source of sources) {
  test.each([499, 500, 501])(`${source}: a second press at %d ms`, async (at) => {
    const h = await harness({ source });
    try {
      await h.tap();
      await h.advance(at - 100);
      await h.press();
      await h.release();
      await h.advance(5_000);
      if (at <= 500) {
        expect(h.log).toEqual([['records', 0], ['repeats', at]]);
        expect(h.requests('confirm_live_dictation')).toEqual([]);
        expect(h.repeats()).toEqual(['pasted']);
        expect(h.delivered()).toBe(0);
      } else {
        // This press ends the recording and can be the first of two itself, so the audio goes once no other one can follow.
        expect(h.log).toEqual([['records', 0], ['sends', 501], ['closes', 531], ['stops', 1_002]]);
        expect(h.delivered()).toBe(1);
      }
      expect(h.errors()).toEqual([]);
    } finally { await h.dispose(); }
  });

  test(`${source}: a repeat that is blocked by an earlier dictation sends nothing`, async () => {
    const h = await harness({ source });
    try {
      await h.tap();
      await h.advance(600);
      h.hold('transcribe_audio_artifact');
      await h.press();
      await h.release();
      await h.advance(501);
      const before = h.log.length;
      await h.tap();
      await h.advance(300);
      await h.press();
      await h.release();
      await h.advance(5_000);
      expect(h.log.slice(before).map(([what]) => what)).toEqual(['records', 'cancels']);
      expect(h.requests('cancel_audio_capture').at(-1)!.reason).toBe('repeat_blocked');
      expect(h.requests('confirm_live_dictation')).toHaveLength(1);
      expect(h.repeats()).toEqual(['busy']);
      await h.reply('transcribe_audio_artifact');
      expect(h.delivered()).toBe(1);
    } finally { await h.dispose(); }
  });

  test(`${source}: with repeat off nothing waits`, async () => {
    const h = await harness({ source, repeat: false });
    try {
      await h.press();
      expect(h.log).toEqual([['records', 0], ['sends', 0]]);
      await h.advance(2_000);
      expect(h.requests('confirm_live_dictation')).toHaveLength(1);
    } finally { await h.dispose(); }
  });
}

test('a held shortcut is confirmed once, for its own recording, after 500 ms', async () => {
  const h = await harness();
  try {
    await h.press();
    await h.advance(5_000);
    expect(h.log).toEqual([['records', 0], ['sends', 501]]);
    const { intentId } = h.requests('start_audio_capture')[0];
    expect(h.requests('confirm_live_dictation')).toEqual([{ intentId, sessionId: 'session-1' }]);
    await h.release();
    await h.advance(80);
    expect(h.log.at(-1)).toEqual(['stops', 5_080]);
    expect(h.delivered()).toBe(1);
  } finally { await h.dispose(); }
});

// Keep: a clock that is rounded down can still read 500 when the timer comes.
test('a coarse clock delays the confirmation until it reads more than 500 ms', async () => {
  const h = await harness({ grainMs: 20 });
  try {
    await h.press();
    await h.advance(519);
    expect(h.log).toEqual([['records', 0]]);
    await h.advance(1);
    expect(h.log).toEqual([['records', 0], ['sends', 520]]);
  } finally { await h.dispose(); }
});

test.each([[500, 'repeats'], [500.1, 'sends']] as const)(
  'with a late timer the press at %d ms decides', async (at, outcome) => {
    const h = await harness();
    try {
      await h.tap();
      await h.advance(80);
      await h.stall(at - 180);
      await h.press();
      expect(h.log).toEqual([['records', 0], [outcome, at]]);
      await h.release();
      await h.advance(5_000);
      expect(h.requests('confirm_live_dictation')).toHaveLength(outcome === 'sends' ? 1 : 0);
    } finally { await h.dispose(); }
  }
);

// Keep: a press sooner than 30 ms after the release is still the first press. From 30 ms on it is the second one.
test.each([[29, 'sends', 501], [30, 'repeats', 230]] as const)(
  'a press %d ms after the release %s at %d ms', async (gap, outcome, at) => {
    const h = await harness();
    try {
      await h.press();
      await h.advance(200);
      await h.release();
      await h.advance(gap);
      await h.press();
      await h.advance(1_000);
      expect(h.log).toEqual([['records', 0], [outcome, at]]);
      expect(h.requests('confirm_live_dictation')).toHaveLength(outcome === 'sends' ? 1 : 0);
      await h.release();
      await h.advance(5_000);
      const isRepeat = outcome === 'repeats';
      expect(h.log.slice(2)).toEqual(isRepeat ? [] : [['stops', 1_309]]);
      expect(h.repeats()).toEqual(isRepeat ? ['pasted'] : []);
      expect(h.delivered()).toBe(isRepeat ? 0 : 1);
      expect(h.errors()).toEqual([]);
    } finally { await h.dispose(); }
  }
);

// Keep: a stop is a decision too. Native hears it before the stop, so the recording is sent at all.
test.each(['release', 'button'])('a quick stop by %s confirms the recording and then stops it', async (how) => {
  const h = await harness();
  try {
    await h.press();
    await h.advance(350);
    if (how === 'release') await h.release();
    else await h.runtime.stopRecording();
    await h.advance(80);
    const at = how === 'release' ? 430 : 350;
    expect(h.log).toEqual([['records', 0], ['sends', at], ['stops', at]]);
    await h.advance(5_000);
    expect(h.requests('confirm_live_dictation')).toHaveLength(1);
    expect(h.delivered()).toBe(1);
    expect(h.errors()).toEqual([]);
  } finally { await h.dispose(); }
});

// Keep: the reply to the start and the decision come in either order, and neither waits for the other.
test.each([200, 800])('a start that replies after %d ms', async (delay) => {
  const h = await harness();
  try {
    h.hold('start_audio_capture');
    await h.press();
    await h.advance(delay);
    expect(h.log).toEqual([['records', 0]]);
    await h.reply('start_audio_capture');
    await h.advance(1_000);
    expect(h.log).toEqual([['records', 0], ['sends', Math.max(delay, 501)]]);
  } finally { await h.dispose(); }
});

test('a release before the start replied still cancels, whatever the time', async () => {
  for (const duration of [350, 700]) {
    const h = await harness();
    try {
      h.hold('start_audio_capture');
      await h.press();
      await h.advance(duration);
      await h.release();
      await h.advance(80);
      await h.reply('start_audio_capture');
      await h.advance(5_000);
      // Native is told again once its session has a name.
      expect(h.log).toEqual([['records', 0], ['cancels', duration + 80], ['cancels', duration + 80]]);
      expect(h.requests('confirm_live_dictation')).toEqual([]);
      expect(h.errors()).toEqual([]);
    } finally { await h.dispose(); }
  }
});

test('a start without a key press waits for nothing', async () => {
  const h = await harness();
  try {
    await h.runtime.startRecording();
    expect(h.log).toEqual([['records', 0], ['sends', 0]]);
    await h.runtime.stopRecording();
    expect(h.requests('confirm_live_dictation')).toHaveLength(1);
    expect(h.delivered()).toBe(1);
  } finally { await h.dispose(); }
});

test('a setting that changes during the gesture does not change what the first press waits for', async () => {
  for (const second of [300, undefined]) {
    const h = await harness();
    try {
      await h.tap();
      await h.commit({ recopyOnDoubleTap: false });
      if (second) {
        await h.advance(second - 100);
        await h.press();
      }
      await h.advance(5_000);
      expect(h.log).toEqual([['records', 0], second ? ['cancels', second] : ['sends', 501]]);
      expect(h.repeats()).toEqual(second ? ['busy'] : []);
    } finally { await h.dispose(); }
  }
  const h = await harness({ repeat: false });
  try {
    await h.tap();
    await h.commit({ recopyOnDoubleTap: true });
    expect(h.log).toEqual([['records', 0], ['sends', 0]]);
    await h.advance(200);
    await h.press();
    await h.release();
    await h.advance(5_000);
    expect(h.log.map(([what]) => what)).toEqual(['records', 'sends', 'closes', 'stops']);
    expect(h.repeats()).toEqual([]);
  } finally { await h.dispose(); }
});

// Keep: whatever ends a recording before its decision also ends the decision, so no timer of it may
// confirm later, not even when native refused to cancel it.
test.each(['cancel', 'shortcut change', 'disposal', 'native error', 'native stop', 'repeat', 'refused repeat', 'refused cancel', 'refused start'])(
  'nothing is confirmed after a %s', async (how) => {
    const h = await harness();
    try {
      if (how === 'refused start') h.refuse('start_audio_capture');
      await h.tap();
      await h.advance(200);
      if (how === 'cancel') await h.runtime.cancelRecording();
      if (how === 'shortcut change') await h.commit({ pushToTalkShortcut: 'Control+M' });
      if (how === 'disposal') await h.runtime.dispose();
      if (how === 'native error') await h.endsNatively('device_unavailable');
      if (how === 'native stop') await h.endsNatively();
      if (how === 'refused repeat') h.refuse('repeat_paste');
      if (how.includes('repeat')) await h.press();
      if (how === 'refused cancel') {
        h.refuse('cancel_audio_capture');
        await h.runtime.cancelRecording();
      }
      await h.advance(5_000);
      expect(h.requests('confirm_live_dictation')).toEqual([]);
    } finally { await h.dispose(); }
  }
);

// Keep: a recording that starts while the time of an older press still runs has its own 500 ms.
test('a rapid restart is confirmed by its own time only', async () => {
  const h = await harness();
  try {
    await h.press();
    await h.advance(200);
    await h.runtime.cancelRecording();
    await h.release();
    await h.advance(100);
    await h.press();
    await h.advance(5_000);
    expect(h.log).toEqual([['records', 0], ['cancels', 200], ['records', 300], ['sends', 801]]);
    const { intentId } = h.requests('start_audio_capture')[1];
    expect(h.requests('confirm_live_dictation')).toEqual([{ intentId, sessionId: 'session-2' }]);
  } finally { await h.dispose(); }
});

// Keep: a recording whose confirmation failed can never be sent, so it must not go on as if it were.
test.each(['held', 'released', 'direct'])('a %s recording that cannot be confirmed is canceled and reported once', async (how) => {
  const h = await harness();
  try {
    h.refuse('confirm_live_dictation');
    if (how === 'direct') await h.runtime.startRecording();
    else await h.press();
    if (how === 'released') {
      await h.advance(350);
      await h.release();
      await h.advance(80);
    } else await h.advance(501);
    await h.settle();
    const { intentId } = h.requests('start_audio_capture')[0];
    expect(h.requests('cancel_audio_capture').filter(({ reason }) => reason !== 'repeat_revoked')).toEqual([
      { intentId, sessionId: 'session-1', reason: 'confirmation_failed' }
    ]);
    expect(h.errors()).toEqual(['capture_failed']);
    expect(h.requests('stop_audio_capture')).toEqual([]);
    expect((await h.runtime.getSnapshot()).state).toBe('idle');
    // The key is still down in one of these cases. The next press records again.
    await h.release();
    await h.advance(1_000);
    h.accept('confirm_live_dictation');
    await h.press();
    await h.advance(1_000);
    expect(h.log.slice(-2).map(([what]) => what)).toEqual(['records', 'sends']);
  } finally { await h.dispose(); }
});

test('a stop waits for the confirmation on its way and asks for no second one', async () => {
  const h = await harness();
  try {
    await h.press();
    h.hold('confirm_live_dictation');
    await h.advance(600);
    await h.release();
    await h.advance(80);
    expect(h.log).toEqual([['records', 0], ['sends', 501]]);
    await h.reply('confirm_live_dictation');
    expect(h.log).toEqual([['records', 0], ['sends', 501], ['stops', 680]]);
    expect(h.requests('confirm_live_dictation')).toHaveLength(1);
    expect(h.delivered()).toBe(1);
  } finally { await h.dispose(); }
});

test('a recording that is sent in finished pieces is never confirmed', async () => {
  const h = await harness({ recorded: true });
  try {
    await h.press();
    await h.advance(1_000);
    await h.release();
    await h.advance(80);
    await h.runtime.startRecording();
    await h.runtime.stopRecording();
    expect(h.requests('confirm_live_dictation')).toEqual([]);
    expect(h.delivered()).toBe(2);
    expect(h.errors()).toEqual([]);
  } finally { await h.dispose(); }
});

const canceled = (h: Awaited<ReturnType<typeof harness>>) =>
  h.requests('cancel_audio_capture').filter(({ reason }) => reason !== 'repeat_revoked').map(({ reason }) => reason);

/** Asks for the confirmation of a recording that native is already ending, and leaves the key as `how` says. */
async function confirmLost(h: Awaited<ReturnType<typeof harness>>, how: string) {
  await h.press();
  await h.advance(350);
  await h.losesMicrophone();
  h.refuse('confirm_live_dictation');
  if (how === 'released') await h.release();
  await h.advance(151);
  expect(h.requests('confirm_live_dictation')).toHaveLength(1);
}

// Keep: a lost microphone is what the user can do something about. The refusal it causes only hides it.
test.each(['held', 'released'])('a %s recording that loses the microphone says so, whichever answer comes first', async (how) => {
  const recorded = await harness({ recorded: true });
  await recorded.press();
  await recorded.losesMicrophone();
  await recorded.reportsLoss();
  const [reason] = recorded.messages();
  await recorded.dispose();
  expect(reason).toStartWith('Recording interrupted.');
  for (const first of ['refusal', 'loss']) {
    const h = await harness();
    try {
      if (first === 'loss') h.hold('confirm_live_dictation');
      await confirmLost(h, how);
      expect(h.messages()).toEqual([]);
      // To cancel now would make native forget the reason.
      expect(canceled(h)).toEqual([]);
      await h.reportsLoss();
      if (first === 'loss') await h.reply('confirm_live_dictation');
      expect(h.messages()).toEqual([reason]);
      await h.release();
      await h.advance(5_000);
      expect(h.messages()).toEqual([reason]);
      expect(h.requests('stop_audio_capture')).toEqual([]);
      h.accept('confirm_live_dictation');
      await h.press();
      await h.advance(1_000);
      expect(h.log.slice(-2).map(([what]) => what)).toEqual(['records', 'sends']);
    } finally { await h.dispose(); }
  }
});

// Keep: a reason that never comes must not leave the overlay waiting, and another recording cannot give it.
test.each(['held', 'released'])('a %s recording whose end native never explains fails like any refused one', async (how) => {
  const h = await harness();
  try {
    await confirmLost(h, how);
    await h.reportsLoss('session-other');
    await h.advance(1_000);
    expect([h.errors(), canceled(h)]).toEqual([[], []]);
    await h.advance(1_000);
    expect(h.errors()).toEqual(['capture_failed']);
    expect(h.messages()[0]).not.toStartWith('Recording interrupted.');
    expect(canceled(h)).toEqual(['confirmation_failed']);
  } finally { await h.dispose(); }
});

test.each(['held', 'released'])('the user can cancel a %s recording while its reason is awaited', async (how) => {
  const h = await harness();
  try {
    await confirmLost(h, how);
    await h.runtime.cancelRecording();
    await h.release();
    await h.reportsLoss();
    h.accept('confirm_live_dictation');
    await h.press();
    expect(h.log.at(-1)![0]).toBe('records');
    await h.advance(5_000);
    expect(h.errors()).toEqual([]);
    expect(h.log.at(-1)![0]).toBe('sends');
  } finally { await h.dispose(); }
});

// Keep: an end that names no fault has nothing more to say, so the next press must not wait for a reason.
test.each([null, 'capture_cancelled'] as const)('a refusal after native ended the recording with %p does not hold up the next press', async (error) => {
  const h = await harness();
  try {
    await h.press();
    await h.advance(350);
    h.hold('confirm_live_dictation');
    h.refuse('confirm_live_dictation');
    await h.release();
    await h.advance(151);
    expect(h.requests('confirm_live_dictation')).toHaveLength(1);
    await h.hasEnded(error);
    await h.reply('confirm_live_dictation');
    expect([h.errors(), canceled(h)]).toEqual([['capture_failed'], ['confirmation_failed']]);
    h.accept('confirm_live_dictation');
    await h.press();
    expect(h.log.at(-1)).toEqual(['records', 501]);
    await h.advance(1_000);
    expect(h.log.at(-1)![0]).toBe('sends');
    expect(h.errors()).toEqual(['capture_failed']);
  } finally { await h.dispose(); }
});

const finals = ['stop_audio_capture', 'transcribe_audio_artifact', 'deliver_transcript'];
type Harness = Awaited<ReturnType<typeof harness>>;
const finalRequests = (h: Harness) => finals.map(command => h.requests(command).length);
const previews = (h: Harness) => h.events.flatMap(event => event.type === 'partial_transcript_changed' ? [event.projection] : []);
const levels = (h: Harness) => h.events.flatMap(event => event.type === 'recording_level' ? [event.level] : []);
let levelSequence = 0;
const speak = (h: Harness, { intentId, sessionId }: { intentId: string; sessionId: string } = h.current(), ordinal = 0) => {
  h.emit('echo-audio-level', { intentId, sessionId, sequence: ++levelSequence, measuredAtMs: Date.now(), level: 0.5 });
  h.emit('echo-partial-transcript', { dictationId: intentId, sessionId, ordinal, text: `habla ${ordinal}` });
};

/** The next recording is an ordinary one: it shows its own words and reaches the user once. */
async function dictatesNext(h: Harness, discarded?: { intentId: string; sessionId: string }) {
  const before = finalRequests(h);
  await h.release();
  await h.advance(1_000);
  await h.press();
  const { intentId } = h.requests('start_audio_capture').at(-1)!;
  expect(h.requests('start_audio_capture').filter(request => request.intentId === intentId)).toHaveLength(1);
  speak(h);
  if (discarded) {
    // What still arrives of the recording before it takes nothing away and adds nothing.
    speak(h, discarded, 9);
    h.capture({ ...discarded, phase: 'idle', outcome: 'recopy_gesture', error: 'capture_cancelled' });
    expect(levels(h).at(-1)).toBe(0.5);
  }
  expect(previews(h).at(-1)).toMatchObject({ dictationId: intentId, text: 'habla 0', phase: 'active' });
  await h.advance(600);
  await h.release();
  await h.advance(80);
  await h.runtime.stopRecording();
  await h.advance(5_000);
  expect(finalRequests(h)).toEqual(before.map(count => count + 1));
  expect(h.requests('stop_audio_capture').at(-1)!.intentId).toBe(intentId);
}

/** What native says about a start before it answers that. Each of them names the session. */
const startEvents = {
  opening: { phase: 'opening', outcome: 'opening' },
  play_returned: { phase: 'waiting_for_first_callback', outcome: 'play_returned' },
  first_callback: { phase: 'recording', outcome: 'first_callback' }
};
const startSteps = Object.keys(startEvents) as Array<keyof typeof startEvents>;

// Keep: a double tap wins over a recording that runs already, however long it is. The first of the two presses only closes the
// microphone, so nothing of that recording is ever finished, and the second one takes its words and its level away at once.
for (const source of sources) {
  for (const recorded of [false, true]) {
    test.each([[100, 271], [100, 130], [300, 330], [300, 500]])(
      `${source}, in pieces ${recorded}: a tap of %d ms and a press after %d ms repeat over a long recording`, async (releaseAt, secondAt) => {
        for (const late of [false, true]) {
          const h = await harness({ source, recorded });
          try {
            await h.latch();
            const own = { ...h.current() };
            speak(h);
            const before = h.log.length;
            await h.press();
            await (late ? h.stall(releaseAt) : h.advance(releaseAt));
            await h.release();
            await (late ? h.stall(secondAt - releaseAt) : h.advance(secondAt - releaseAt));
            expect(levels(h)).toEqual(late ? [0.5] : [0.5, null]);
            // What native does with the second press takes its time. The overlay does not wait for it.
            h.hold('repeat_paste:claim');
            await h.press();
            expect(previews(h).at(-1)).toMatchObject({ dictationId: own.intentId, text: '', phase: 'cleared' });
            expect(levels(h)).toEqual([0.5, null]);
            expect(h.repeats()).toEqual([]);
            speak(h, own, 1);
            await h.press();
            await h.reply('repeat_paste:claim');
            await h.release();
            await h.advance(5_000);
            const closesAt = 1_802 + (source === 'Fallback' ? 0 : releaseAt) + 30;
            expect(h.log.slice(before)).toEqual([...(late ? [] : [['closes', closesAt]]), ['repeats', 1_802 + secondAt]] as typeof h.log);
            const [arm, ...rest] = h.requests('repeat_paste');
            expect(arm).toEqual({ action: 'arm', intentId: own.intentId, sessionId: own.sessionId, gestureId: expect.any(String) });
            expect(rest).toEqual([...(late ? [] : ['stage']), 'claim'].map(action => ({ ...arm, action })));
            expect(finalRequests(h)).toEqual([0, 0, 0]);
            expect(h.requests('cancel_audio_capture')).toEqual([]);
            expect(previews(h).at(-1)).toMatchObject({ text: '', phase: 'cleared' });
            expect(levels(h)).toEqual([0.5, null]);
            expect(h.repeats()).toEqual(['pasted']);
            expect(h.errors()).toEqual([]);
            await dictatesNext(h, own);
            expect(h.repeats()).toEqual(['pasted']);
          } finally { await h.dispose(); }
        }
      }
    );
  }

  // Keep: one short tap still ends hands-free recording. The microphone closes 30 ms after it, and the audio goes once no second
  // press can come, which is strictly after 500 ms. A press that comes later starts the next recording behind that stop.
  test.each([[499, true], [500, true], [501, false], [900, false]])(`${source}: a press %d ms after the one that stops repeats: %p`, async (at, repeats) => {
    for (const late of [false, true]) {
      const h = await harness({ source });
      try {
        await h.latch();
        const before = h.log.length;
        await h.press();
        await h.advance(100);
        await h.release();
        h.hold('stop_audio_capture');
        await (late ? h.stall(at - 100) : h.advance(at - 100));
        await h.press();
        const closes = late && source !== 'Fallback' ? [] : [['closes', 1_802 + (source === 'Fallback' ? 30 : 130)]];
        const stops = 1_802 + (late ? at : 501);
        expect(h.log.slice(before)).toEqual([...closes, [repeats ? 'repeats' : 'stops', repeats ? 1_802 + at : stops]] as typeof h.log);
        if (!repeats) {
          expect(h.requests('start_audio_capture')).toHaveLength(1);
          await h.reply('stop_audio_capture');
          expect(h.requests('start_audio_capture')).toHaveLength(2);
          expect(h.delivered()).toBe(1);
        }
        expect(h.repeats()).toEqual(repeats ? ['pasted'] : []);
        expect(h.requests('cancel_audio_capture')).toEqual([]);
        expect(h.errors()).toEqual([]);
      } finally { await h.dispose(); }
    }
  });

  test(`${source}: with repeat off a tap stops without a gesture and without the wait`, async () => {
    const h = await harness({ source, repeat: false });
    try {
      await h.latch();
      await h.tap();
      await h.advance(80);
      expect(h.log.at(-1)).toEqual(['stops', source === 'Fallback' ? 1_802 : 1_982]);
      expect(h.actions()).toEqual([]);
      expect(h.delivered()).toBe(1);
    } finally { await h.dispose(); }
  });

  // Keep: the gesture can also come while the microphone of a latched recording still opens. The first press then discards that
  // start, and its refusal must take neither the gesture nor the second press away.
  test.each(['repeats', 'repeats unstaged', 'is blocked', 'expires', 'explicit Stop', 'cancel', 'disposal'])(`${source}: a tap during a slow start %s`, async (how) => {
    const h = await harness({ source });
    try {
      h.hold('start_audio_capture');
      await h.latch(600);
      const { intentId } = h.requests('start_audio_capture')[0];
      const isStaged = how !== 'repeats unstaged' || source === 'Fallback';
      await h.press();
      await h.advance(100);
      await h.release();
      if (how === 'repeats unstaged') await h.stall(40); else await h.advance(40);
      expect(h.actions()).toEqual(isStaged ? ['arm', 'stage'] : ['arm']);
      if (how !== 'repeats unstaged') await h.reply('start_audio_capture');
      if (how.startsWith('repeats')) {
        await h.press();
        // The discard is the first event to name the session of this start.
        expect(h.requests('repeat_paste').at(-1)).toEqual({ action: 'claim', intentId, gestureId: expect.any(String),
          ...(isStaged && { sessionId: 'session-1' }) });
        if (how === 'repeats unstaged') await h.reply('start_audio_capture');
        expect(h.requests('cancel_audio_capture')).toEqual([]);
        expect(h.repeats()).toEqual(['pasted']);
      }
      if (how === 'is blocked') {
        // Native has nothing left to cancel and refuses. That is no failure.
        await h.commit({ recopyOnDoubleTap: false });
        h.refuse('cancel_audio_capture');
        await h.press();
      }
      if (how === 'explicit Stop') await h.runtime.stopRecording();
      if (how === 'cancel') await h.runtime.cancelRecording();
      if (how === 'disposal') return await h.dispose();
      await h.advance(5_000);
      expect(finalRequests(h)).toEqual([0, 0, 0]);
      expect(h.requests('confirm_live_dictation')).toEqual([]);
      expect(h.repeats()).toEqual(how.startsWith('repeats') ? ['pasted'] : how === 'is blocked' ? ['busy'] : []);
      expect(h.requests('cancel_audio_capture').map(({ intentId: id, sessionId }) => [id, sessionId]))
        .toEqual(how.startsWith('repeats') ? [] : [[intentId, 'session-1']]);
      expect(h.requests('start_audio_capture')).toHaveLength(1);
      expect(h.errors()).toEqual([]);
      await dictatesNext(h);
    } finally { await h.dispose(); }
  });

  // Keep: native names the session of a start while it still opens the microphone. Everything that is asked about the recording
  // from then on names it too, whether or not the closed microphone was confirmed. The start itself stays discarded.
  test.each(startSteps.flatMap(step => ['the first press', 'the stage', 'the decision', 'its answer'].map(before => [step, before] as const)))(
    `${source}: a start that says %s before %s is discarded by its session`, async (step, before) => {
      for (const how of ['repeats', 'refused', 'blocked', 'expires', 'explicit Stop', 'cancel', 'disposal']) {
        // Only a claim that is refused is followed by anything.
        if (before === 'its answer' && how !== 'refused') continue;
        const h = await harness({ source });
        try {
          h.hold('start_audio_capture');
          h.hold('repeat_paste:stage');
          // The discard of the start would name the session before the second press.
          if (before === 'its answer') h.refuse('repeat_paste:stage');
          await h.latch(600);
          const { intentId, sessionId } = h.current();
          const says = (at: string) => {
            if (at !== before) return;
            h.capture({ intentId: 'other', sessionId: 'session-other', ...startEvents[step] });
            h.capture({ intentId, sessionId, ...startEvents[step] });
            h.capture({ intentId, sessionId: 'session-other', ...startEvents[step] });
          };
          says('the first press');
          await h.press();
          says('the stage');
          await h.advance(100);
          await h.release();
          await h.advance(40);
          says('the decision');
          if (how === 'refused') { h.claims('cancelled'); h.hold('repeat_paste:claim'); }
          if (how === 'blocked') await h.commit({ recopyOnDoubleTap: false });
          if (['repeats', 'refused', 'blocked'].includes(how)) await h.press();
          says('its answer');
          if (how === 'refused') await h.reply('repeat_paste:claim');
          if (how === 'explicit Stop') void h.runtime.stopRecording();
          if (how === 'cancel') void h.runtime.cancelRecording();
          const disposing = how === 'disposal' ? h.dispose() : undefined;
          await h.advance(500);
          const named = (is: boolean) => is ? sessionId : undefined;
          const isBefore = (...steps: string[]) => steps.includes(before);
          const [arm, stage, claim] = h.requests('repeat_paste');
          expect(arm).toMatchObject({ action: 'arm', intentId });
          expect(arm.sessionId).toBe(named(isBefore('the first press'))!);
          expect(stage).toMatchObject({ action: 'stage', intentId });
          // The toggle's tap is over at once, and the stage still comes 30 ms later.
          expect(stage.sessionId).toBe(named(isBefore('the first press', 'the stage'))!);
          if (how === 'repeats' || how === 'refused') {
            expect(claim).toMatchObject({ action: 'claim', intentId });
            expect(claim.sessionId).toBe(named(!isBefore('its answer'))!);
          } else expect(claim).toBeUndefined();
          const reason = { refused: 'repeat_blocked', blocked: 'repeat_blocked', cancel: 'dictation_cancelled', disposal: 'renderer_disposed' }[how]
            ?? 'released_before_start';
          expect(h.requests('cancel_audio_capture')).toEqual(how === 'repeats' ? [] : [{ intentId, sessionId, reason }]);
          await h.reply('start_audio_capture');
          await disposing;
          await h.reply('repeat_paste:stage');
          h.accept('repeat_paste:stage');
          expect(finalRequests(h)).toEqual([0, 0, 0]);
          expect(h.requests('confirm_live_dictation')).toEqual([]);
          expect(h.requests('start_audio_capture')).toHaveLength(1);
          expect(h.errors()).toEqual([]);
          if (how === 'disposal') continue;
          h.claims('pasted');
          await dictatesNext(h);
        } finally { await h.dispose(); }
      }
    }
  );

  // Keep: whatever ends the recording between the two presses also ends the gesture. The second press belongs to it still, so it
  // neither repeats nor records.
  test.each(['explicit Stop', 'cap', 'interruption', 'lost gesture'])(`${source}: the second press after the %s starts nothing`, async (how) => {
    for (const isDown of [false, true]) {
      const h = await harness({ source });
      try {
        await h.latch();
        const { intentId, sessionId } = h.current();
        await h.press();
        await h.advance(50);
        if (!isDown) { await h.release(); await h.advance(40); }
        if (how === 'explicit Stop') await h.runtime.stopRecording();
        if (how === 'cap') h.capture({ intentId, sessionId, phase: 'idle', outcome: 'artifact_created', artifactId: 'artifact' });
        if (how === 'interruption') h.capture({ intentId, sessionId, phase: 'idle', outcome: 'stop_failed', interrupted: true, error: 'device_unavailable' });
        if (how === 'lost gesture') h.capture({ intentId, sessionId, phase: 'idle', outcome: 'stage_expired', error: 'capture_cancelled' });
        await h.settle();
        if (isDown) { await h.press(); await h.release(); }
        await h.advance(100);
        await h.press();
        await h.advance(100);
        await h.release();
        await h.advance(5_000);
        const isSent = how === 'explicit Stop' || how === 'cap';
        expect(h.requests('start_audio_capture')).toHaveLength(1);
        expect(h.requests('stop_audio_capture')).toHaveLength(isSent ? 1 : 0);
        expect(h.delivered()).toBe(isSent ? 1 : 0);
        expect(h.repeats()).toEqual([]);
        expect(h.errors()).toEqual(how === 'interruption' ? ['capture_failed'] : []);
        await h.press();
        expect(h.requests('start_audio_capture')).toHaveLength(2);
      } finally { await h.dispose(); }
    }
  });
}

/** When the overlay hears that native has begun to end the recording. The second press that native refuses for it comes first,
 * unless it is `at once`. */
const heard = ['at once', 'after the second press', 'after a third press', 'never'] as const;

// Keep: once native ends a recording itself, no key can take it away. A capped one is sent once and an interrupted one is offered,
// whenever the overlay hears of the end. No press before the outcome starts another recording in its place.
for (const source of sources) {
  test.each([false, true].flatMap(interrupted => heard.map(when => [interrupted, when] as const)))(`${source}: a second press while native stops keeps the recording, interrupted: %p, heard %s`, async (interrupted, when) => {
    for (const blocked of [false, true]) {
      const h = await harness({ source });
      try {
        await h.latch();
        const { intentId, sessionId } = h.current();
        const isHeard = when === 'at once';
        const says = () => h.capture({ intentId, sessionId, interrupted, phase: 'stopping', outcome: 'stop_requested' });
        await h.tap();
        await h.advance(50);
        if (blocked) await h.commit({ recopyOnDoubleTap: false });
        await h.stopsNatively({ interrupted, isHeard });
        await h.press();
        if (when === 'after the second press') says();
        await h.advance(20);
        await h.release();
        expect(h.requests('stop_audio_capture')).toEqual([]);
        if (isHeard) {
          // Nor does another press reach a recording that is over.
          await h.advance(600);
          await h.tap();
          await h.advance(600);
          expect(h.actions()).toEqual(['arm', 'stage']);
          expect(h.requests('cancel_audio_capture')).toEqual([]);
        }
        await h.advance(75);
        await h.press();
        if (when === 'after a third press') says();
        await h.advance(20);
        h.capture({ intentId, sessionId, interrupted, phase: 'idle', outcome: 'artifact_created', artifactId: 'artifact' });
        await h.settle();
        expect(h.requests('stop_audio_capture')).toEqual([{ sessionId, intentId }]);
        expect(h.delivered()).toBe(interrupted ? 0 : 1);
        const offer = h.events.flatMap(event => event.type === 'dictation_actions_changed' ? [event.recovery] : []).at(-1);
        expect(Boolean(offer?.interrupted)).toBe(interrupted);
        expect(h.requests('start_audio_capture')).toHaveLength(1);
        expect(h.repeats().filter(outcome => outcome !== 'cancelled')).toEqual([]);
        if (isHeard) expect(h.repeats()).toEqual([]);
        expect(h.errors()).toEqual([]);
        await h.release();
        await h.advance(3_000);
        await dictatesNext(h, { intentId, sessionId });
      } finally { await h.dispose(); }
    }
  });
}

// Keep: such a recording can also end without audio. A fault of the device is told like after any other recording, and a discard
// is none. Either way the next press records.
test.each((['device_unavailable', 'capture_cancelled'] as const).flatMap(error =>
  ['before the answer', 'after the answer', 'after a third press'].map(when => [error, when] as const)))(
  'a second press while native stops, which ends with %s %s, leaves nothing behind', async (error, when) => {
    const h = await harness();
    try {
      await h.latch();
      const { intentId, sessionId } = h.current();
      await h.tap();
      await h.advance(50);
      await h.stopsNatively({ isHeard: false });
      if (when === 'before the answer') h.hold('repeat_paste:claim');
      await h.press();
      const interrupted = error === 'device_unavailable';
      const ends = async () => {
        h.capture({ intentId, sessionId, interrupted, phase: 'stopping', outcome: 'stop_requested' });
        h.capture({ intentId, sessionId, interrupted, phase: 'idle', outcome: 'stop_failed', error, lastError: error });
        h.isOver();
        await h.settle();
      };
      if (when !== 'after a third press') await ends();
      if (when === 'before the answer') await h.reply('repeat_paste:claim');
      await h.advance(20);
      await h.release();
      if (when === 'after a third press') {
        await h.advance(75);
        await h.press();
        await ends();
        await h.release();
      }
      expect(h.errors()).toEqual(interrupted ? ['capture_failed'] : []);
      expect(finalRequests(h)).toEqual([0, 0, 0]);
      expect(h.requests('start_audio_capture')).toHaveLength(1);
      await h.advance(100);
      await h.press();
      expect(h.requests('start_audio_capture')).toHaveLength(2);
      await dictatesNext(h, { intentId, sessionId });
    } finally { await h.dispose(); }
  }
);

// Keep: native can begin to end a recording that the second press has just taken. The answer to that press says that it is
// discarded, so nothing holds up the next recording and nothing of the discarded one comes back.
test.each([['pasted', true], ['pasted', false], ['busy', true], ['busy', false]] as const)('a recording that is discarded as native stops it stays discarded after %s, before the next press: %p', async (outcome, isLate) => {
  const h = await harness();
  try {
    await h.latch();
    const own = { ...h.current() };
    const ends = () => {
      h.capture({ ...own, phase: 'stopping', outcome: 'stop_requested' });
      h.capture({ ...own, phase: 'idle', outcome: 'artifact_created', artifactId: 'artifact' });
    };
    await h.tap();
    await h.advance(50);
    h.claims(outcome);
    h.hold('repeat_paste:claim');
    // The events of the discard come after the answer.
    h.isOver();
    await h.press();
    h.capture({ ...own, phase: 'stopping', outcome: 'stop_requested' });
    await h.reply('repeat_paste:claim');
    if (isLate) ends();
    await h.release();
    await h.advance(100);
    await h.press();
    expect(h.requests('start_audio_capture')).toHaveLength(2);
    if (!isLate) ends();
    await h.settle();
    expect(finalRequests(h)).toEqual([0, 0, 0]);
    expect(h.requests('cancel_audio_capture')).toEqual([]);
    expect(h.repeats()).toEqual([outcome]);
    await dictatesNext(h);
  } finally { await h.dispose(); }
});

// Keep: only the end of exactly this recording counts, and one that native never tells must not keep the shortcut dead.
test('a refused second press waits for its own recording only, and not forever', async () => {
  for (const isTold of [true, false]) {
    const h = await harness();
    try {
      await h.latch();
      const { intentId, sessionId } = h.current();
      await h.tap();
      await h.advance(50);
      await h.stopsNatively({ isHeard: false });
      await h.press();
      await h.release();
      for (const other of [{ intentId, sessionId: 'session-other' }, { intentId: 'other', sessionId }]) {
        h.capture({ ...other, phase: 'stopping', outcome: 'stop_requested' });
        h.capture({ ...other, phase: 'idle', outcome: 'artifact_created', artifactId: 'artifact-other' });
      }
      await h.advance(1_900);
      expect(h.requests('stop_audio_capture')).toEqual([]);
      // Once native has said that it stops, its outcome follows, however long the sealing takes.
      if (isTold) h.capture({ intentId, sessionId, phase: 'stopping', outcome: 'stop_requested' });
      await h.tap();
      expect(h.requests('start_audio_capture')).toHaveLength(1);
      await h.advance(isTold ? 5_000 : 100);
      if (!isTold) h.isOver();
      await h.press();
      expect(h.requests('start_audio_capture')).toHaveLength(isTold ? 1 : 2);
      if (isTold) {
        h.capture({ intentId, sessionId, phase: 'idle', outcome: 'artifact_created', artifactId: 'artifact' });
        await h.settle();
        expect(finalRequests(h)).toEqual([1, 1, 1]);
      }
      expect(h.errors()).toEqual([]);
      await dictatesNext(h);
    } finally { await h.dispose(); }
  }
});

/** Native ends a hands-free recording by itself and refuses the second press for it. The overlay hears nothing of the end and
 * gives the keys back after a while. */
async function outwaits(h: Harness, interrupted = false) {
  await h.latch();
  const own = { intentId: h.current().intentId, sessionId: h.current().sessionId };
  await h.tap();
  await h.advance(50);
  await h.stopsNatively({ interrupted, isHeard: false });
  await h.press();
  await h.release();
  await h.advance(2_100);
  expect(finalRequests(h)).toEqual([0, 0, 0]);
  return own;
}
const recoveries = (h: Harness) => h.events.flatMap(event => event.type === 'dictation_actions_changed' ? [event.recovery] : []);
const ended = (own: { intentId: string; sessionId: string }, interrupted: boolean) =>
  ({ ...own, interrupted, phase: 'idle', outcome: 'artifact_created', artifactId: 'artifact' });

for (const source of sources) {
  // Keep: a recording that native ended by itself is the user's, however late the overlay hears of it. It is sent or offered once,
  // and the recording that runs by then goes on with its own preview, keys and repeat.
  test.each([false, true].flatMap(interrupted => [false, true].map(isHeard => [interrupted, isHeard] as const)))(
    `${source}: a late end keeps its recording beside the next one, interrupted: %p, stopping heard: %p`, async (interrupted, isHeard) => {
      const h = await harness({ source });
      try {
        const own = await outwaits(h, interrupted);
        await h.seals({ isTold: false });
        await h.latch(600);
        const next = { ...h.current() };
        expect(next.intentId).not.toBe(own.intentId);
        speak(h);
        const shown = previews(h).length, modes = h.events.filter(event => event.type === 'hands_free_changed').length;
        for (const other of [{ ...own, sessionId: 'session-other' }, { ...own, intentId: 'other' }]) h.capture(ended(other, interrupted));
        await h.settle();
        expect(h.requests('stop_audio_capture')).toEqual([]);
        if (isHeard) h.capture({ ...own, interrupted, phase: 'stopping', outcome: 'stop_requested' });
        h.capture(ended(own, interrupted));
        await h.settle();
        h.capture(ended(own, interrupted));
        await h.advance(5_000);
        expect(h.requests('stop_audio_capture')).toEqual([own]);
        expect(h.requests('transcribe_audio_artifact')).toEqual(interrupted ? [] : [{ ...own, artifactId: 'artifact' }]);
        expect(h.delivered()).toBe(interrupted ? 0 : 1);
        expect(Boolean(recoveries(h).at(-1)?.interrupted)).toBe(interrupted);
        expect(previews(h)).toHaveLength(shown);
        expect(levels(h).at(-1)).toBe(0.5);
        expect(h.events.filter(event => event.type === 'hands_free_changed')).toHaveLength(modes);
        expect(h.current()).toMatchObject(next);
        expect(h.requests('cancel_audio_capture')).toEqual([]);
        // The next recording is still the newest one, so its own double tap repeats.
        await h.tap();
        await h.advance(50);
        await h.press();
        expect(h.requests('repeat_paste').at(-1)).toMatchObject({ action: 'claim', ...{ intentId: next.intentId, sessionId: next.sessionId } });
        expect(h.repeats()).toEqual(['cancelled', 'pasted']);
        expect(h.errors()).toEqual([]);
        await dictatesNext(h, next);
      } finally { await h.dispose(); }
    }
  );

  // Keep: native can refuse the next press, because it still ends the recording before that. The refusal is about that press only.
  test.each([false, true])(`${source}: a late end keeps its recording beside a press that native refuses, interrupted: %p`, async (interrupted) => {
    for (const when of ['before the refusal', 'after the refusal']) {
      const h = await harness({ source });
      try {
        const own = await outwaits(h, interrupted);
        h.refuse('start_audio_capture');
        h.hold('start_audio_capture');
        await h.press();
        if (when === 'after the refusal') await h.reply('start_audio_capture');
        await h.seals();
        expect(h.requests('stop_audio_capture')).toEqual([own]);
        if (when === 'before the refusal') await h.reply('start_audio_capture');
        h.accept('start_audio_capture');
        await h.release();
        await h.advance(600);
        expect(h.requests('stop_audio_capture')).toEqual([own]);
        expect(h.delivered()).toBe(interrupted ? 0 : 1);
        expect(Boolean(recoveries(h).at(-1)?.interrupted)).toBe(interrupted);
        expect(h.errors()).toEqual(['capture_failed']);
        await dictatesNext(h, own);
      } finally { await h.dispose(); }
    }
  });

  // Keep: a press can queue behind the stop of the recording that native ended. The older one then keeps its place, or the newer one
  // could neither repeat nor report what goes wrong with it.
  test.each(['repeats', 'fails'])(`${source}: a recording queued behind a taken back one %s like any newest one`, async (how) => {
    const h = await harness({ source });
    try {
      await h.latch();
      const { intentId, sessionId } = h.current();
      await h.tap();
      await h.advance(50);
      await h.stopsNatively({ isHeard: false });
      await h.press();
      await h.release();
      h.hold('stop_audio_capture');
      await h.seals();
      await h.advance(100);
      await h.press();
      await h.advance(100);
      await h.release();
      expect(h.requests('start_audio_capture')).toHaveLength(1);
      await h.reply('stop_audio_capture');
      expect(h.requests('start_audio_capture')).toHaveLength(2);
      expect(h.requests('stop_audio_capture')).toEqual([{ intentId, sessionId }]);
      expect(h.delivered()).toBe(1);
      await h.advance(600);
      if (how === 'fails') h.refuse('transcribe_audio_artifact');
      await h.tap();
      await h.advance(50);
      if (how === 'repeats') await h.press(); else await h.advance(5_000);
      expect(h.repeats()).toEqual(how === 'repeats' ? ['cancelled', 'pasted'] : ['cancelled']);
      expect(h.errors()).toEqual(how === 'repeats' ? [] : ['capture_failed']);
      expect(h.delivered()).toBe(1);
      h.accept('transcribe_audio_artifact');
      await dictatesNext(h);
    } finally { await h.dispose(); }
  });

  // Keep: the event with the outcome can get lost. Once native has said that it stops, the overlay asks for the outcome of exactly
  // that recording, but only when native no longer stops anything. The answer decides, and the time alone never does.
  test.each(['a cap', 'an interruption', 'no audio', 'an interruption without audio'])(`${source}: %s whose outcome is lost is settled by native`, async (what) => {
    const interrupted = what.startsWith('an interruption'), isEmpty = what.endsWith('audio');
    for (const isClaimed of [false, true]) {
      const h = await harness({ source });
      try {
        await h.latch();
        const own = { intentId: h.current().intentId, sessionId: h.current().sessionId };
        if (isClaimed) { await h.tap(); await h.advance(50); }
        await h.stopsNatively({ interrupted, isHeard: !isClaimed });
        await h.press();
        await h.release();
        if (isClaimed) h.capture({ ...own, interrupted, phase: 'stopping', outcome: 'stop_requested' });
        // However long native takes, nothing is asked of a recording that it still ends.
        await h.advance(9_000);
        await h.tap();
        expect(h.requests('stop_audio_capture')).toEqual([]);
        expect(h.requests('start_audio_capture')).toHaveLength(1);
        await h.seals({ isTold: false, isEmpty });
        await h.advance(2_000);
        expect(h.requests('stop_audio_capture')).toEqual([own]);
        // What comes after all is about a recording that is settled.
        h.capture(ended(own, interrupted));
        await h.advance(5_000);
        expect(h.requests('stop_audio_capture')).toEqual([own]);
        const isSent = !interrupted && !isEmpty;
        expect(h.requests('transcribe_audio_artifact')).toEqual(isSent ? [{ ...own, artifactId: 'artifact' }] : []);
        expect(h.delivered()).toBe(isSent ? 1 : 0);
        expect(recoveries(h).some(offer => offer?.interrupted)).toBe(interrupted && !isEmpty);
        expect(h.errors()).toEqual(isEmpty ? ['capture_failed'] : []);
        if (isEmpty) expect(h.messages()[0].startsWith('Recording interrupted.')).toBe(interrupted);
        expect(h.requests('cancel_audio_capture').filter(({ reason }) => reason !== 'repeat_blocked')).toEqual([]);
        await dictatesNext(h, own);
      } finally { await h.dispose(); }
    }
  });
}

test.each([false, true])('a late end whose outcome is lost is settled beside the next recording, without audio: %p', async (isEmpty) => {
  const h = await harness();
  try {
    const own = await outwaits(h);
    await h.seals({ isTold: false, isEmpty });
    await h.latch(600);
    speak(h);
    const next = { ...h.current() }, shown = previews(h).length;
    h.capture({ ...own, phase: 'stopping', outcome: 'stop_requested' });
    await h.advance(1_900);
    expect(h.requests('stop_audio_capture')).toEqual([]);
    await h.advance(200);
    h.capture(ended(own, false));
    await h.advance(3_000);
    expect(h.requests('stop_audio_capture')).toEqual([own]);
    expect(h.delivered()).toBe(isEmpty ? 0 : 1);
    expect(previews(h)).toHaveLength(shown);
    expect(h.current()).toMatchObject(next);
    // Another dictation is on screen, so the failure of this one does not take its place.
    expect(h.errors()).toEqual([]);
    await h.tap();
    await h.advance(50);
    await h.press();
    expect(h.repeats()).toEqual(['cancelled', 'pasted']);
    await dictatesNext(h, next);
  } finally { await h.dispose(); }
});

// Keep: without a word of native that it stops, nothing is asked, and nothing is sent.
test('a refused second press whose recording native never explains sends nothing by itself', async () => {
  const h = await harness();
  try {
    await outwaits(h);
    await h.seals({ isTold: false });
    await h.advance(60_000);
    expect(finalRequests(h)).toEqual([0, 0, 0]);
    expect(h.errors()).toEqual([]);
    await dictatesNext(h);
  } finally { await h.dispose(); }
});

// Keep: a fault that comes late is told as well, unless another dictation is on by then.
test.each([false, true])('a device fault that is heard late is told, beside another recording: %p', async (isBeside) => {
  const h = await harness();
  try {
    const own = await outwaits(h, true);
    h.isOver();
    if (isBeside) { await h.latch(600); speak(h); }
    const shown = previews(h).length;
    h.capture({ ...own, interrupted: true, phase: 'idle', outcome: 'stop_failed', error: 'device_unavailable', lastError: 'device_unavailable' });
    await h.settle();
    expect(h.errors()).toEqual(isBeside ? [] : ['capture_failed']);
    if (isBeside) expect(previews(h)).toHaveLength(shown);
    expect(finalRequests(h)).toEqual([0, 0, 0]);
    await h.advance(1_000);
    expect(h.requests('start_audio_capture')).toHaveLength(isBeside ? 2 : 1);
    if (isBeside) { await h.tap(); await h.advance(5_000); expect(finalRequests(h)).toEqual([1, 1, 1]); }
    await dictatesNext(h);
  } finally { await h.dispose(); }
});

// Keep: what the user cancels stays canceled, whichever way its end is still to come. A cancel of the next recording is about that one.
test.each(['cancel', 'cancel of the next recording', 'disposal'])('a %s after a refused second press leaves only the other recording', async (how) => {
  for (const isHeard of [false, true]) {
    const h = await harness();
    try {
      const own = await outwaits(h);
      const isNext = how === 'cancel of the next recording';
      if (isNext) { await h.seals({ isTold: false }); await h.latch(600); }
      if (isHeard) h.capture({ ...own, phase: 'stopping', outcome: 'stop_requested' });
      const { intentId, sessionId } = h.current();
      if (how === 'disposal') await h.dispose(); else await h.runtime.cancelRecording();
      expect(h.requests('cancel_audio_capture')).toEqual([
        { intentId, sessionId, reason: how === 'disposal' ? 'renderer_disposed' : 'dictation_cancelled' }]);
      if (how !== 'disposal') h.capture(ended(own, false));
      await h.settle();
      await h.advance(10_000);
      expect(finalRequests(h)).toEqual(isNext ? [1, 1, 1] : [0, 0, 0]);
      expect(h.errors()).toEqual([]);
      if (how !== 'disposal') await dictatesNext(h);
    } finally { await h.dispose(); }
  }
});

// Keep: a newer recording that is being stopped is still the one that its cancel is about.
test('a late end beside a recording that stops leaves the cancel to that one', async () => {
  const h = await harness();
  try {
    const own = await outwaits(h);
    await h.seals({ isTold: false });
    await h.latch(600);
    const { intentId, sessionId } = h.current();
    h.hold('stop_audio_capture');
    void h.runtime.stopRecording();
    await h.settle();
    h.capture({ ...own, phase: 'stopping', outcome: 'stop_requested' });
    const pending = h.events.flatMap(event => event.type === 'dictation_actions_changed' ? [event.pendingJob] : []).at(-1);
    await h.runtime.cancelRecording(pending);
    h.capture(ended(own, false));
    await h.settle();
    await h.reply('stop_audio_capture');
    expect(h.requests('cancel_audio_capture')).toEqual([{ intentId, sessionId, reason: 'dictation_cancelled' }]);
    expect(h.requests('transcribe_audio_artifact')).toEqual([{ ...own, artifactId: 'artifact' }]);
    expect(h.errors()).toEqual([]);
    await dictatesNext(h);
  } finally { await h.dispose(); }
});

// Keep: the taken back recording can be canceled while its stop is on the way, like any other one.
test('a cancel during the stop of a taken back recording sends nothing', async () => {
  const h = await harness();
  try {
    await h.latch();
    const { intentId, sessionId } = h.current();
    await h.tap();
    await h.advance(50);
    await h.stopsNatively({ isHeard: false });
    await h.press();
    await h.release();
    h.hold('stop_audio_capture');
    await h.seals();
    await h.runtime.cancelRecording();
    await h.reply('stop_audio_capture');
    await h.advance(5_000);
    expect(h.requests('cancel_audio_capture')).toEqual([{ intentId, sessionId, reason: 'dictation_cancelled' }]);
    expect(h.requests('transcribe_audio_artifact')).toEqual([]);
    expect(h.delivered()).toBe(0);
  } finally { await h.dispose(); }
});

// Keep: a refused confirmation that is answered only now is about the same end. It must not cancel what native is sealing.
test('a confirmation that is refused while native stops a recording takes nothing away', async () => {
  const h = await harness();
  try {
    h.hold('confirm_live_dictation');
    h.refuse('confirm_live_dictation');
    await h.latch();
    const { intentId, sessionId } = h.current();
    await h.tap();
    await h.advance(50);
    await h.stopsNatively({ isHeard: false });
    await h.press();
    await h.release();
    await h.reply('confirm_live_dictation');
    h.accept('confirm_live_dictation');
    expect(h.requests('cancel_audio_capture')).toEqual([]);
    h.capture({ intentId, sessionId, phase: 'idle', outcome: 'artifact_created', artifactId: 'artifact' });
    await h.settle();
    expect(finalRequests(h)).toEqual([1, 1, 1]);
    expect(h.errors()).toEqual([]);
    await dictatesNext(h);
  } finally { await h.dispose(); }
});

/** Native ends a recording while its confirmation is on the way, and refuses that. `released`: the user has stopped it by then. */
async function refusedWhileStopping(h: Harness, { released = false, interrupted = true, isHeard = true } = {}) {
  h.hold('confirm_live_dictation');
  h.refuse('confirm_live_dictation');
  await h.press();
  await h.advance(501);
  const own = { intentId: h.current().intentId, sessionId: h.current().sessionId };
  expect(h.requests('confirm_live_dictation')).toEqual([own]);
  if (released) { await h.release(); await h.advance(80); }
  await h.stopsNatively({ interrupted, isHeard });
  await h.reply('confirm_live_dictation');
  h.accept('confirm_live_dictation');
  if (!isHeard) {
    await h.advance(40);
    h.capture({ ...own, interrupted, phase: 'stopping', outcome: 'stop_requested' });
  }
  return own;
}

// Keep: native can take longer to close the microphone than the overlay waits for the reason of a refusal. Once native has said that
// it stops the recording, only its outcome settles that, whether the user still held the key or had stopped already.
test.each([false, true].flatMap(released => [true, false].flatMap(interrupted => [true, false].flatMap(isHeard =>
  [true, false].map(isTold => [released, interrupted, isHeard, isTold] as const)))))(
  'a refused confirmation leaves a slow native end alone, released: %p, interrupted: %p, stopping heard before: %p, outcome heard: %p',
  async (released, interrupted, isHeard, isTold) => {
    const h = await harness();
    try {
      const own = await refusedWhileStopping(h, { released, interrupted, isHeard });
      // A stop that the user asked for waits in native until the audio is ready.
      if (released) h.hold('stop_audio_capture');
      await h.advance(3_200);
      expect([h.errors(), canceled(h), h.requests('stop_audio_capture')]).toEqual([[], [], released ? [own] : []]);
      if (released) {
        if (isTold) h.capture(ended(own, interrupted));
        await h.reply('stop_audio_capture');
      } else await h.seals({ isTold });
      await h.advance(4_001);
      expect(h.requests('stop_audio_capture')).toEqual([own]);
      expect(h.requests('transcribe_audio_artifact')).toEqual(interrupted ? [] : [{ ...own, artifactId: 'artifact' }]);
      expect(h.delivered()).toBe(interrupted ? 0 : 1);
      expect(recoveries(h).some(offer => offer?.interrupted)).toBe(interrupted);
      expect([h.errors(), canceled(h)]).toEqual([[], []]);
      await h.release();
      await h.advance(1_000);
      await dictatesNext(h, own);
    } finally { await h.dispose(); }
  }
);

// Keep: the outcome can be heard before the refusal. It proves the end as well, also if native never said that it was stopping.
test.each([true, false])('a stopped recording that native has finished is sent after a late refusal, stopping heard: %p', async (isHeard) => {
  const h = await harness();
  try {
    h.hold('confirm_live_dictation');
    h.refuse('confirm_live_dictation');
    await h.press();
    await h.advance(501);
    const own = { intentId: h.current().intentId, sessionId: h.current().sessionId };
    await h.release();
    await h.advance(80);
    await h.stopsNatively({ isHeard });
    await h.seals();
    await h.reply('confirm_live_dictation');
    h.accept('confirm_live_dictation');
    expect(finalRequests(h)).toEqual([1, 1, 1]);
    expect([h.errors(), canceled(h)]).toEqual([[], []]);
    await dictatesNext(h, own);
  } finally { await h.dispose(); }
});

// Keep: the end can come up while the overlay reads the state of native, which may still be the older one.
test.each([false, true])('native says that it stops while the overlay looks after a refusal, released: %p', async (released) => {
  const h = await harness();
  try {
    h.refuse('confirm_live_dictation');
    await h.press();
    await h.advance(400);
    h.hold('get_desktop_runtime_snapshot');
    if (released) { await h.release(); await h.advance(80); } else await h.advance(101);
    const own = { intentId: h.current().intentId, sessionId: h.current().sessionId };
    expect(h.requests('confirm_live_dictation')).toEqual([own]);
    await h.stopsNatively({ interrupted: true });
    await h.reply('get_desktop_runtime_snapshot');
    h.accept('confirm_live_dictation');
    if (!released) { await h.advance(3_200); await h.seals(); }
    await h.advance(2_000);
    expect(h.requests('stop_audio_capture')).toEqual([own]);
    expect(recoveries(h).some(offer => offer?.interrupted)).toBe(true);
    expect([h.errors(), canceled(h)]).toEqual([[], []]);
  } finally { await h.dispose(); }
});

// Keep: a press behind such a stop has its own recording. It takes nothing from the one before it.
test('a recording queued behind a stop that native refused to confirm leaves its audio alone', async () => {
  const h = await harness();
  try {
    const own = await refusedWhileStopping(h, { released: true, interrupted: false });
    await h.press();
    await h.advance(1_000);
    expect(h.requests('start_audio_capture')).toHaveLength(1);
    await h.seals();
    expect(h.requests('start_audio_capture')).toHaveLength(2);
    expect(h.requests('transcribe_audio_artifact')).toEqual([{ ...own, artifactId: 'artifact' }]);
    const next = { ...h.current() };
    speak(h);
    await h.advance(600);
    await h.release();
    await h.advance(80);
    expect(h.requests('stop_audio_capture')).toEqual([own, { intentId: next.intentId, sessionId: next.sessionId }]);
    expect(h.delivered()).toBe(2);
    expect([h.errors(), canceled(h)]).toEqual([[], []]);
    await dictatesNext(h, own);
  } finally { await h.dispose(); }
});

// Keep: such an end can also fail. Its own reason is told once, and nothing is sent.
test.each([false, true].flatMap(released => ['its reason', 'its reason soon', 'no reason', 'a cancel'].map(what => [released, what] as const)))(
  'a native end without audio after a refused confirmation, released: %p, gives %s', async (released, what) => {
    const h = await harness();
    try {
      const own = await refusedWhileStopping(h, { released });
      if (released) { h.refuse('stop_audio_capture'); h.hold('stop_audio_capture'); }
      const isSoon = what === 'its reason soon';
      await h.advance(isSoon ? 100 : 3_200);
      expect([h.errors(), canceled(h)]).toEqual([[], []]);
      const error = what === 'a cancel' ? 'capture_cancelled' : 'recording_too_short';
      if (what === 'no reason') await h.seals({ isTold: false, isEmpty: true });
      else {
        h.capture({ ...own, interrupted: true, phase: 'idle', outcome: 'stop_failed', error, lastError: error });
        h.isOver();
      }
      await h.settle();
      if (released) await h.reply('stop_audio_capture');
      await h.advance(4_001);
      const isSilent = what === 'a cancel' && !released;
      expect(h.errors()).toHaveLength(isSilent ? 0 : 1);
      if (!isSilent) expect(h.messages()[0]).toStartWith('Recording interrupted.');
      if (what.startsWith('its reason')) expect(h.messages()).toEqual(['Recording interrupted. Too short to recover.']);
      expect(h.requests('stop_audio_capture')).toHaveLength((released && !isSoon) || what === 'no reason' ? 1 : 0);
      expect(h.requests('transcribe_audio_artifact')).toEqual([]);
      if (!isSoon) expect(canceled(h)).not.toContain('confirmation_failed');
      h.accept('stop_audio_capture');
      await h.release();
      await h.advance(1_000);
      await dictatesNext(h, own);
    } finally { await h.dispose(); }
  }
);

// Keep: the end of another recording proves nothing about this one, so its refusal fails after the usual time.
test.each([false, true])('a refused confirmation is not saved by the end of another recording, released: %p', async (released) => {
  const h = await harness();
  try {
    h.hold('confirm_live_dictation');
    h.refuse('confirm_live_dictation');
    await h.press();
    await h.advance(501);
    const { intentId, sessionId } = h.current();
    if (released) { await h.release(); await h.advance(80); }
    await h.stopsNatively({ isHeard: false });
    for (const other of [{ intentId, sessionId: 'session-other' }, { intentId: 'other', sessionId }]) {
      h.capture({ ...other, phase: 'stopping', outcome: 'stop_requested' });
      h.capture(ended(other, false));
    }
    await h.reply('confirm_live_dictation');
    await h.advance(1_999);
    expect([h.errors(), canceled(h)]).toEqual([[], []]);
    await h.advance(1);
    expect([h.errors(), canceled(h)]).toEqual([['capture_failed'], ['confirmation_failed']]);
    await h.advance(5_000);
    expect(finalRequests(h)).toEqual([0, 0, 0]);
    expect(h.errors()).toEqual(['capture_failed']);
  } finally { await h.dispose(); }
});

// Keep: what the user takes back while native still ends it is neither asked for nor sent.
test.each([false, true].flatMap(released => ['cancel', 'disposal'].map(how => [released, how] as const)))(
  'a recording that native ends slowly after a refusal, released: %p, is gone after a %s', async (released, how) => {
    const h = await harness();
    try {
      const own = await refusedWhileStopping(h, { released });
      await h.advance(1_000);
      if (how === 'cancel') await h.runtime.cancelRecording(); else await h.dispose();
      h.isOver();
      if (how === 'cancel') h.capture(ended(own, true));
      await h.advance(5_000);
      expect(canceled(h)[0]).toBe(how === 'cancel' ? 'dictation_cancelled' : 'renderer_disposed');
      expect(finalRequests(h)).toEqual([0, 0, 0]);
      expect(h.errors()).toEqual([]);
      if (how === 'cancel') { await h.release(); await h.advance(1_000); await dictatesNext(h, own); }
    } finally { await h.dispose(); }
  }
);

// Keep: a tap has discarded this start before its reply, so nothing of it may be sent, even if native had sealed it by then.
test('a start that native stops after its tap is discarded and not sent', async () => {
  const h = await harness();
  try {
    h.hold('start_audio_capture');
    h.hold('repeat_paste:stage');
    await h.latch(600);
    const { intentId, sessionId } = h.current();
    h.capture({ intentId, sessionId, ...startEvents.first_callback });
    await h.tap();
    await h.advance(40);
    await h.stopsNatively({ isHeard: false });
    await h.press();
    await h.release();
    h.capture({ intentId, sessionId, phase: 'stopping', outcome: 'stop_requested' });
    await h.reply('start_audio_capture');
    await h.advance(75);
    await h.press();
    expect(h.requests('start_audio_capture')).toHaveLength(1);
    h.capture({ intentId, sessionId, phase: 'idle', outcome: 'artifact_created', artifactId: 'artifact' });
    await h.settle();
    expect(h.requests('cancel_audio_capture').at(-1)).toEqual({ intentId, sessionId, reason: 'released_before_start' });
    expect(finalRequests(h)).toEqual([0, 0, 0]);
    expect(h.requests('confirm_live_dictation')).toEqual([]);
    expect(h.errors()).toEqual([]);
    await dictatesNext(h);
  } finally { await h.dispose(); }
});

test.each(['cancel', 'disposal'])('a %s while native stops a recording whose second press was refused sends nothing', async (how) => {
  const h = await harness();
  try {
    await h.latch();
    const { intentId, sessionId } = h.current();
    await h.tap();
    await h.advance(50);
    await h.stopsNatively({ isHeard: false });
    await h.press();
    await h.release();
    h.capture({ intentId, sessionId, phase: 'stopping', outcome: 'stop_requested' });
    if (how === 'cancel') await h.runtime.cancelRecording(); else await h.dispose();
    expect(h.requests('cancel_audio_capture')).toEqual([{ intentId, sessionId, reason: how === 'cancel' ? 'dictation_cancelled' : 'renderer_disposed' }]);
    if (how === 'cancel') {
      h.capture({ intentId, sessionId, phase: 'idle', outcome: 'artifact_created', artifactId: 'artifact' });
      await h.settle();
      await dictatesNext(h, { intentId, sessionId });
    }
    expect(finalRequests(h)).toEqual(how === 'cancel' ? [1, 1, 1] : [0, 0, 0]);
  } finally { await h.dispose(); }
});

test('a press that is held or begins while native stops ends nothing and the next one records', async () => {
  for (const how of ['held', 'begins', 'held since']) {
    const h = await harness();
    try {
      if (how === 'held') { await h.press(); await h.advance(1_000); } else await h.latch();
      const { intentId, sessionId } = h.current();
      await h.stopsNatively();
      if (how !== 'held') await h.press();
      await h.advance(400);
      if (how !== 'held since') await h.release();
      await h.advance(400);
      expect([h.requests('stop_audio_capture'), h.requests('cancel_audio_capture')]).toEqual([[], []]);
      h.capture({ intentId, sessionId, phase: 'idle', outcome: 'artifact_created', artifactId: 'artifact' });
      await h.settle();
      expect(h.delivered()).toBe(1);
      expect(h.requests('start_audio_capture')).toHaveLength(1);
      await dictatesNext(h);
    } finally { await h.dispose(); }
  }
});

// Keep: a contact that bounces on the fallback shortcut is no press, also once its own press has stopped the recording.
test.each([[1_050, 1_061], [1_490, 1_505], [1_800, 1_811]])('Fallback: a stop released at %d ms that bounces at %d ms stops once and starts nothing', async (releaseAt, bounceAt) => {
  for (const late of [false, true]) {
    const h = await harness({ source: 'Fallback' });
    try {
      await h.press();
      await h.advance(100);
      await h.release();
      await h.advance(900);
      await h.press();
      await (late ? h.stall(releaseAt - 1_000) : h.advance(releaseAt - 1_000));
      await h.release();
      await (late ? h.stall(bounceAt - releaseAt) : h.advance(bounceAt - releaseAt));
      await h.press();
      await h.release();
      await h.advance(5_000);
      expect(h.log.map(([what]) => what).filter(what => what !== 'closes')).toEqual(['records', 'sends', 'stops']);
      expect(h.delivered()).toBe(1);
      expect(h.repeats()).toEqual([]);
      await h.press();
      expect(h.log.at(-1)![0]).toBe('records');
    } finally { await h.dispose(); }
  }
});

test('a longer press ends hands-free recording with its release, as without repeat', async () => {
  const h = await harness();
  try {
    await h.latch();
    await h.press();
    await h.advance(301);
    await h.release();
    await h.advance(80);
    expect(h.log.at(-1)).toEqual(['stops', 1_802 + 381]);
    expect(h.actions()).toEqual(['arm']);
    expect(h.delivered()).toBe(1);
  } finally { await h.dispose(); }
});

// Keep: neither of the two presses waits for the closed microphone, and what native says about it later is about nothing else.
test.each(['repeat', 'stop'])('a stage that answers during the next recording changes nothing after a %s', async (how) => {
  const h = await harness();
  try {
    await h.latch();
    h.hold('repeat_paste:stage');
    await h.tap();
    await h.advance(100);
    if (how === 'repeat') await h.press();
    await h.advance(1_000);
    await h.release();
    expect(h.log.at(-1)![0]).toBe(how === 'repeat' ? 'repeats' : 'stops');
    await h.advance(1_000);
    await h.press();
    await h.advance(1_000);
    speak(h);
    const before = [h.log.length, h.calls.length, h.events.length];
    await h.reply('repeat_paste:stage');
    await h.advance(1_000);
    expect([h.log.length, h.calls.length, h.events.length]).toEqual(before);
    await h.release();
    await h.advance(80);
    expect(h.delivered()).toBe(how === 'repeat' ? 1 : 2);
    expect(h.errors()).toEqual([]);
  } finally { await h.dispose(); }
});

// Keep: a second press that native refuses may leave the recording on. Only its own capture is canceled then, once, before the
// next one can start. One that native ended meanwhile needs nothing.
test.each(['refused', 'failed', 'ended'])('a second press that is %s leaves no microphone open', async (how) => {
  const h = await harness();
  try {
    await h.latch();
    const { intentId, sessionId } = h.current();
    await h.tap();
    await h.advance(50);
    h.claims('cancelled');
    if (how === 'failed') h.refuse('repeat_paste:claim');
    h.hold('repeat_paste:claim');
    await h.press();
    if (how === 'ended') await h.hasEnded('capture_cancelled');
    await h.reply('repeat_paste:claim');
    const cancels = h.requests('cancel_audio_capture');
    expect(cancels).toEqual(how === 'ended' ? [] : [{ intentId, sessionId, reason: 'repeat_blocked' }]);
    expect(h.repeats()).toEqual(['cancelled']);
    expect(finalRequests(h)).toEqual([0, 0, 0]);
    await dictatesNext(h);
    expect(h.requests('cancel_audio_capture')).toEqual(cancels);
  } finally { await h.dispose(); }
});

// Keep: other work decides whether the second press repeats and never whether it discards its own recording. That work goes on.
test.each(['an earlier dictation', 'an earlier dictation that ends in between', 'repeat turned off'])('%s blocks the repeat, and the recording is still discarded', async (how) => {
  const h = await harness();
  try {
    if (how.startsWith('an earlier dictation')) {
      h.hold('transcribe_audio_artifact');
      await h.press();
      await h.advance(600);
      await h.release();
      await h.advance(600);
    }
    await h.latch();
    const { intentId, sessionId } = h.current();
    await h.tap();
    await h.advance(50);
    if (how === 'an earlier dictation that ends in between') await h.reply('transcribe_audio_artifact');
    const before = finalRequests(h);
    if (how === 'repeat turned off') await h.commit({ recopyOnDoubleTap: false });
    await h.press();
    await h.release();
    await h.advance(5_000);
    expect(h.repeats()).toEqual(['busy']);
    expect(h.actions()).toEqual(['arm', 'stage']);
    expect(h.requests('cancel_audio_capture')).toEqual([{ intentId, sessionId, reason: 'repeat_blocked' }]);
    expect(finalRequests(h)).toEqual(before);
    if (how === 'an earlier dictation') {
      await h.reply('transcribe_audio_artifact');
      expect(h.delivered()).toBe(1);
    }
    await dictatesNext(h);
  } finally { await h.dispose(); }
});

// Keep: once the microphone is closed the preview stands still, whichever way the tap is decided. What came meanwhile shows like
// after any other stop once the tap has stopped the recording, and never after a repeat.
test.each([['live words', false], ['a draft', false], ['finished pieces', true]] as const)('%s arriving after the first press do not show', async (what, recorded) => {
  for (const second of [true, false]) {
    const h = await harness({ recorded });
    try {
      await h.latch();
      const own = { ...h.current() }, { intentId, sessionId } = own;
      h.capture({ intentId, sessionId, phase: 'recording', outcome: 'recording' });
      h.emit('echo-stt-job', { intentId, sessionId, jobSequence: 1, state: 'transcribing' });
      const say = (ordinal: number) => h.emit('echo-partial-transcript', {
        dictationId: intentId, sessionId, jobSequence: 1, ordinal, text: `habla ${ordinal}`,
        ...(what === 'live words' && { live: true, changedWords: [] }),
        ...(what === 'a draft' && { live: true, draft: { revision: ordinal }, changedWords: [] })
      });
      say(1);
      expect(previews(h).at(-1)).toMatchObject({ text: 'habla 1', eligible: !recorded });
      await h.tap();
      await h.advance(30);
      const shown = previews(h).length;
      say(2);
      h.capture({ intentId, sessionId, phase: 'recording', outcome: 'segment_closed' });
      say(3);
      h.emit('echo-partial-transcript', { dictationId: intentId, sessionId, jobSequence: 1, ordinal: 4, text: '', status: 'retrying' });
      expect(previews(h)).toHaveLength(shown);
      if (second) {
        await h.press();
        say(5);
        expect(previews(h).slice(shown)).toEqual([expect.objectContaining({ text: '', phase: 'cleared' })]);
        await dictatesNext(h, own);
        continue;
      }
      h.hold('stop_audio_capture');
      await h.advance(371);
      const text = { 'live words': 'habla 3', 'a draft': 'habla 1', 'finished pieces': 'habla 1 habla 2 habla 3' }[what];
      expect(previews(h).at(-1)).toMatchObject({ text, eligible: true, status: 'retrying', phase: 'active' });
      if (recorded) {
        say(5);
        expect(previews(h).at(-1)).toMatchObject({ text: `${text} habla 5` });
      }
      await h.reply('stop_audio_capture');
      expect(h.delivered()).toBe(1);
      await dictatesNext(h);
    } finally { await h.dispose(); }
  }
});

// Keep: a provider can fail in that moment too. The switch to the local model takes the words away, so it waits as well.
test.each([true, false])('a local fallback that begins after the first press shows only without a second one: %p', async (second) => {
  const h = await harness({ recorded: true });
  try {
    await h.latch();
    const { intentId, sessionId } = h.current();
    h.capture({ intentId, sessionId, phase: 'recording', outcome: 'segment_closed' });
    const job = (state: string) => h.emit('echo-stt-job', { intentId, sessionId, jobSequence: 1, state });
    job('transcribing');
    speak(h);
    await h.tap();
    await h.advance(30);
    const shown = previews(h).length;
    job('fallback_pending');
    expect(previews(h)).toHaveLength(shown);
    if (second) await h.press();
    else {
      h.hold('stop_audio_capture');
      await h.advance(371);
      expect(previews(h).at(-1)).toMatchObject({ text: '', phase: 'active', fallback: 'pending' });
      await h.reply('stop_audio_capture');
    }
    expect(previews(h).slice(shown).some(({ fallback }) => fallback)).toBe(!second);
    expect(h.delivered()).toBe(second ? 0 : 1);
  } finally { await h.dispose(); }
});

for (const source of sources) {
  // Keep: the tap that ends a recording can come while that still waits for an earlier stop. Whenever this stop is over, the
  // microphone stays closed and only the earlier recording is sent.
  test.each(['during the press', 'after the release', 'after the stage'])(`${source}: an earlier stop that ends %s opens no microphone for a tap`, async (when) => {
    for (const second of [true, false]) {
      const h = await harness({ source });
      try {
        await h.latch(600);
        h.hold('stop_audio_capture');
        void h.runtime.stopRecording();
        await h.advance(200);
        await h.latch(600);
        await h.press();
        await h.advance(20);
        if (when === 'during the press') await h.reply('stop_audio_capture');
        await h.advance(80);
        await h.release();
        await h.advance(10);
        if (when === 'after the release') await h.reply('stop_audio_capture');
        await h.advance(40);
        if (when === 'after the stage') await h.reply('stop_audio_capture');
        if (second) await h.press();
        await h.release();
        await h.advance(5_000);
        expect(h.requests('start_audio_capture')).toHaveLength(1);
        expect(finalRequests(h)).toEqual([1, 1, 1]);
        expect(h.repeats()).toEqual(second ? ['busy'] : []);
        expect(h.errors()).toEqual([]);
        await dictatesNext(h);
      } finally { await h.dispose(); }
    }
  });
}

// Keep: only a tap keeps the microphone closed. A press that turns out longer, also after a bounce, still dictates until its release.
test.each([false, true])('a queued recording starts under a longer press, bounced: %p', async (bounces) => {
  const h = await harness();
  try {
    await h.latch(600);
    h.hold('stop_audio_capture');
    void h.runtime.stopRecording();
    await h.advance(200);
    await h.latch(600);
    await h.press();
    await h.advance(100);
    if (bounces) await h.release();
    await h.reply('stop_audio_capture');
    await h.advance(20);
    if (bounces) await h.press();
    await h.advance(180);
    expect(h.requests('start_audio_capture')).toHaveLength(1);
    await h.advance(1);
    expect(h.requests('start_audio_capture')).toHaveLength(2);
    await h.advance(1_000);
    await h.release();
    await h.advance(80);
    expect(finalRequests(h)).toEqual([2, 2, 2]);
    expect(h.requests('cancel_audio_capture')).toEqual([]);
    expect(h.errors()).toEqual([]);
    await dictatesNext(h);
  } finally { await h.dispose(); }
});

// Keep: a recording whose microphone is closed still has to be decided. What takes the gesture away cancels it, and submits nothing.
test.each(['cancel', 'shortcut change', 'disposal', 'disposal during the repeat', 'shortcut change during the repeat'])(
  'a %s after the first press abandons the closed recording', async (how) => {
    const h = await harness();
    try {
      await h.latch();
      const { intentId, sessionId } = h.current();
      await h.tap();
      await h.advance(50);
      const isClaimed = how.endsWith('the repeat');
      if (isClaimed) {
        h.hold('repeat_paste:claim');
        await h.press();
      }
      if (how === 'cancel') await h.runtime.cancelRecording();
      if (how.startsWith('shortcut change')) await h.commit({ pushToTalkShortcut: 'Control+M' });
      if (how.startsWith('disposal')) await h.dispose();
      if (isClaimed) await h.reply('repeat_paste:claim');
      await h.advance(5_000);
      const reason = isClaimed ? 'repeat_revoked' : how === 'disposal' ? 'renderer_disposed' : 'dictation_cancelled';
      expect(h.requests('cancel_audio_capture')).toEqual([{ intentId, ...(!isClaimed && { sessionId }), reason }]);
      expect(finalRequests(h)).toEqual([0, 0, 0]);
      expect(h.repeats()).toEqual([]);
      expect(h.requests('start_audio_capture')).toHaveLength(1);
    } finally { await h.dispose(); }
  }
);

// Keep: the recording may still wait for the answer to its confirmation when it is discarded. That answer is then about nothing.
test('a confirmation that is refused after the second press reports nothing', async () => {
  const h = await harness();
  try {
    h.hold('confirm_live_dictation');
    h.refuse('confirm_live_dictation');
    await h.latch();
    await h.tap();
    await h.advance(50);
    await h.press();
    await h.reply('confirm_live_dictation');
    h.accept('confirm_live_dictation');
    await h.advance(5_000);
    expect(h.errors()).toEqual([]);
    expect(h.requests('cancel_audio_capture')).toEqual([]);
    expect(h.repeats()).toEqual(['pasted']);
    await dictatesNext(h);
  } finally { await h.dispose(); }
});
