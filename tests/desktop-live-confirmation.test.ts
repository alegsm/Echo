import { expect, test } from 'bun:test';
import { defaultSettings } from '../src/lib/core/settings';
import type { EchoRuntimeEvent, EchoSnapshot } from '../src/lib/core/types';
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
  let now = 0, revision = 1, sequence = 1, sessions = 0;
  let recording: { intentId: string; sessionId: string; confirmed: boolean } | undefined;
  /** The recording that native has begun to end itself, and what its end will report. */
  let ending: { intentId: string; sessionId: string; error: string } | undefined;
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
  const respond = (command: string, request: Request) => {
    const own = recording?.intentId === request?.intentId
      && (request?.sessionId === undefined || recording?.sessionId === request.sessionId);
    switch (command) {
      case 'get_persisted_settings': return { revision, settings };
      case 'get_desktop_runtime_snapshot': return { sequence, snapshot };
      case 'start_audio_capture':
        recording = { intentId: request.intentId, sessionId: `session-${++sessions}`, confirmed: false };
        log.push(['records', now]);
        publish('recording');
        return { intentId: recording.intentId, sessionId: recording.sessionId, purpose: 'push_to_talk', phase: 'recording',
          channelCount: 1, sampleRate: 48000, sampleFormat: 'f32', ...(!recorded && { liveConfirmationRequired: true }) };
      case 'confirm_live_dictation':
        if (!recording || !own || recording.confirmed || recorded) throw refusal('confirm');
        recording.confirmed = true;
        log.push(['sends', now]);
        return null;
      case 'stop_audio_capture':
        if (!own) throw refusal('stop');
        recording = undefined;
        log.push(['stops', now]);
        publish('stopping');
        return { artifactId: 'artifact', sessionId: request.sessionId, purpose: 'push_to_talk', mimeType: 'audio/wav',
          byteSize: 1024, channelCount: 1, durationMs: 500, sampleRate: 48000 };
      case 'cancel_audio_capture':
      case 'repeat_paste':
        if (request.reason === 'repeat_revoked') return null;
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
          persistence: { saved: true }, jobSequence: 1, snapshot: publish('done') };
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
      if (refuses.has(command)) {
        const late = held.get(command);
        if (late) await new Promise<void>(resolve => late.push(resolve));
        throw refusal(command);
      }
      // Native does its work when it is asked. Only its reply can come late.
      const result = JSON.parse(JSON.stringify(respond(command, request)));
      const waiting = held.get(command);
      if (waiting) await new Promise<void>(resolve => waiting.push(resolve));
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
        // The toggle stops with the press, the others with the release.
        const stops = source === 'Fallback' ? 501 : 581;
        expect(h.log).toEqual([['records', 0], ['sends', 501], ['stops', stops]]);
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
      await h.advance(100);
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
    expect(h.log.map(([what]) => what)).toEqual(['records', 'sends', 'stops']);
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
