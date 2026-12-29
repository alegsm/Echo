import { expect, test } from 'bun:test';
import type { EchoSnapshot, NamedResult } from '../src/lib/core/types';
import type { TranscriptRecord } from '../src/lib/core/transcript';
import { defaultSettings } from '../src/lib/core/settings';
import { clientHarness } from './helpers/mount-svelte';

const key = 'echo-overlay-owner', words = 'Invented words';
const fallback: NamedResult = { sequence: 7, id: 'result-0', fallback: true };
const ordinary: NamedResult = { sequence: 8, id: 'result-1', fallback: false };

const envelope = (sequence: number, state: EchoSnapshot['state'], named?: Omit<NamedResult, 'sequence'>) => ({ sequence, snapshot: { mode: 'desktop', state,
  activeProviderId: defaultSettings.providerId, activeShortcut: 'Fn', lastTranscript: named && { id: named.id, text: words, createdAt: '', durationMs: 300,
    source: 'desktop', providerId: defaultSettings.providerId, providerModel: 'invented-model', insertionMode: 'manual',
    ...(named.fallback && { fallbackFrom: defaultSettings.providerId }), timings: { recordingMs: 300, blobReadyMs: 0, stopToTranscriptMs: 10, uploadMs: 0 },
    audio: { byteSize: 20, mimeType: 'audio/wav' } } as TranscriptRecord } as EchoSnapshot });

// The mounted overlay with the runtime that it creates itself, down to the native calls and events, and with its session
// storage. Only the native process and the window are simulated. At first native holds a finished state that names no result.
// The first `waits` steps of the runtime state's start each wait for the test: every read of the native state and, with `late`,
// the registration of its listener before that. An event that native sends while no listener is registered reaches nobody.
async function overlay({ stored, failing = [], waits = 0, late = false, at = 9 }: { stored?: string; failing?: string[]; waits?: number; late?: boolean; at?: number } = {}) {
  const h = await clientHarness(new URL('../src/lib/ui/overlay/OverlayApp.svelte', import.meta.url));
  const storage = h.window.sessionStorage, fails = new Set(failing);
  if (stored !== undefined) storage.setItem(key, stored);
  const access = (name: 'getItem' | 'setItem' | 'removeItem') => (...values: [string, string]) => {
    if (fails.has(name)) throw new Error('storage is unavailable');
    return storage[name](...values);
  };
  Object.defineProperty(h.window, 'sessionStorage', { configurable: true,
    value: { getItem: access('getItem'), setItem: access('setItem'), removeItem: access('removeItem') } });

  let native = envelope(at, 'done'), dictated = '', now = 0, reloads = 0;
  const handlers: ((event: object) => void)[] = [], listeners = new Map<string, (event: object) => void>();
  let settings = { ...defaultSettings, pushToTalkShortcut: 'Fn' }, revision = 1;
  const waiting: PromiseWithResolvers<void>[] = [];
  const step = async () => {
    if (!waits) return;
    waits--;
    waiting.push(Promise.withResolvers<void>());
    await waiting.at(-1)!.promise;
  };
  (h.window as any).__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: 'overlay' }, currentWebview: { label: 'overlay' } },
    transformCallback: (handler: (event: object) => void) => handlers.push(handler) - 1, unregisterCallback() {},
    async invoke(command: string, args: any) {
      switch (command) {
        case 'plugin:event|listen':
          if (late && args.event === 'echo-desktop-state') await step();
          listeners.set(args.event, handlers[args.handler]);
          return args.handler;
        case 'get_desktop_runtime_snapshot': { const value = native; await step(); return value; }
        case 'get_persisted_settings': return { revision, settings };
        case 'plugin:global-shortcut|register': throw new Error('taken');
        case 'set_fn_hotkey_capture_enabled': return true;
        case 'start_audio_capture': native = envelope(native.sequence + 1, 'recording'); return { ...args.request, sessionId: 'session' };
        case 'stop_audio_capture': return { ...args.request, artifactId: 'artifact' };
        case 'transcribe_audio_artifact':
          native = envelope(native.sequence + 1, 'done', { id: dictated, fallback: false });
          return { jobSequence: 1, transcript: native.snapshot.lastTranscript, snapshot: native, persistence: { saved: true },
            delivery: { pasteAfterTranscription: true, restoreClipboard: true } };
        case 'deliver_transcript': return 'pasted';
      }
    }
  };
  (h.window as any).__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
  h.window.location.reload = () => { reloads++; };
  const settle = async () => { for (let i = 0; i < 80; i++) { await Promise.resolve(); h.flush(); } };
  const emit = async (event: string, payload?: unknown) => { listeners.get(event)?.({ event, id: 0, payload }); await settle(); };
  const mount = async () => { h.mount(); await settle(); };
  await mount();
  return { ...h, storage, fails, reloads: () => reloads,
    /** All that the overlay shows and says: the state, the tone, both live regions and whether it offers Copy. */
    whole: () => ({ state: h.target.querySelector('main')!.getAttribute('data-state'), tone: h.target.querySelector('main')!.getAttribute('data-tone'),
      status: h.target.querySelector('[role="status"]')!.textContent, alert: h.target.querySelector('[role="alert"]')!.textContent,
      copy: [...h.target.querySelectorAll('.detail-actions button')].some(button => button.textContent === 'Copy') }),
    look: () => [h.target.querySelector('main')!.getAttribute('data-state'), h.target.querySelector('[role="status"]')!.textContent],
    stored: () => { const value = storage.getItem(key); return value === null ? null : JSON.parse(value); },
    /** Native publishes a state. An older one arrives late and is not what it holds. */
    async publish(next: typeof native) {
      if (next.sequence > native.sequence) native = next;
      await emit('echo-desktop-state', next);
    },
    /** Lets the step of the start that waits go on, or fail. */
    async answer() { waiting.shift()!.resolve(); await settle(); },
    async fail(message: string) { waiting.shift()!.reject(new Error(message)); await settle(); },
    /** The user chooses a shortcut in the dashboard that another app holds. The overlay shows that error for four seconds. */
    async conflict() {
      settings = { ...settings, pushToTalkShortcut: 'Alt+' + 'ABCDEF'[revision++] };
      await emit('echo-settings-committed', { revision });
    },
    /** The error on screen ends. */
    async expire() { h.elapse(now += 4_000); await settle(); },
    recycle: () => emit('echo-overlay-recycle'),
    /** The new document of a reload, over the same native process and the same session storage. */
    async remount() { await h.unmount(); listeners.clear(); await mount(); },
    /** The user holds the shortcut for a second, and native finishes an ordinary result. */
    async dictate(id: string) {
      dictated = id;
      await emit('echo-fn-hotkey', { state: 'pressed' });
      h.elapse(now += 1_000);
      await emit('echo-fn-hotkey', { state: 'released' });
      h.elapse(now += 1_000);
      await settle();
    } };
}

// What a reload stores: the sequence of the state that the overlay held, and the results its runtime knew. Native holds 9 at first.
const held = (sequence: number, ...namings: NamedResult[]) => ({ sequence, namings });
const carries = (namings: unknown, sequence: unknown = 9) => JSON.stringify({ sequence, namings });
for (const [name, stored, state, again] of [
  ['a fallback', carries([fallback]), 'idle', [fallback]],
  ['a fallback that no state was held for', JSON.stringify({ namings: [fallback] }), 'idle', [fallback]],
  ['only the state', carries([]), 'done', []],
  ['an ordinary result', carries([ordinary]), 'done', [ordinary]],
  ['a fallback and a newer ordinary result', carries([fallback, ordinary]), 'done', [ordinary]],
  ['an ordinary result and a newer fallback', carries([{ ...ordinary, sequence: 6 }, fallback]), 'idle', [fallback]]
] as const) test(`a reloaded overlay takes the carried results once, and the last one named by then owns the state: ${name}`, async () => {
  const h = await overlay({ stored });
  try {
    expect([h.look(), h.stored()]).toEqual([[state, ''], null]);
    // The runtime holds the results as they were carried: the next reload carries them on, and a later result is its own.
    await h.recycle();
    expect([h.reloads(), h.stored()]).toEqual([1, held(9, ...again)]);
    await h.remount();
    expect([h.look(), h.stored()]).toEqual([[state, ''], null]);
    await h.dictate('result-2');
    expect(h.look()).toEqual(['done', 'Transcript ready']);
  } finally { await h.cleanup(); }
}, 60_000);

// Native's sequence only rises while it runs, so none of these can be true once it answers 12.
for (const [name, stored] of [
  ['a result', carries([{ ...fallback, sequence: Number.MAX_SAFE_INTEGER }])],
  ['the state', carries([fallback], Number.MAX_SAFE_INTEGER)],
  ['only the state', carries([], 15)],
  ['the last of three results', carries([{ ...ordinary, sequence: 6 }, fallback, { ...ordinary, sequence: 15 }])],
  ['a fallback behind an ordinary result', carries([ordinary, { ...fallback, sequence: 15 }])]
] as const) test(`a carried value above the state that native holds is dropped whole, and the next ordinary result shows and announces as usual: ${name}`, async () => {
  // An event can also overtake the answer of the first read.
  for (const events of [[10], [10, 13]]) for (const heard of [false, true]) {
    const h = await overlay({ stored, waits: 2, at: 12 });
    try {
      expect([h.look(), h.stored()]).toEqual([['idle', ''], null]);
      // Before the check answers nothing listens. From there a finished state counts, whatever the value said of it.
      if (heard) await h.answer();
      for (const sequence of events) await h.publish(envelope(sequence, 'done'));
      expect(h.look()).toEqual([heard ? 'done' : 'idle', '']);
      if (!heard) await h.answer();
      await h.answer();
      expect(h.look()).toEqual(['done', '']);
      await h.dictate('result-2');
      expect(h.look()).toEqual(['done', 'Transcript ready']);
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Events and errors in one order around the check. An overlay that checks a value must go on from there as one that carries
// nothing and whose runtime state starts at that moment. An event that comes earlier reaches neither. What was carried refuses
// none of the events here, so that also holds for a value that stays.
const error = 'error', expiry = 'expiry', check = 'check', recording = 'recording', done = 'done', taken = 'Shortcut is already in use.';
const orders: [string, string[], string][] = [
  // The events reach nobody. The first read brings the result, and the error is still there unless it ended.
  ['an error, then a recording and a result that nobody hears', [error, recording, done, check], taken],
  ['the same, and the error ends before the check', [error, recording, done, expiry, check], ''],
  ['the same, and the error ends after it', [error, recording, done, check, expiry], ''],
  ['a recording that nobody hears, an error, a result', [recording, error, check, done], taken],
  // The recording ends the error before it, and none after it.
  ['an error, then a recording and a result', [error, check, recording, done], ''],
  ['the same, and the time of the error ends', [error, check, recording, done, expiry], ''],
  ['an error that ends, a recording, a result', [error, check, expiry, recording, done], ''],
  ['a recording, an error, a result', [check, recording, error, done], taken],
  ['a recording, a result, an error', [check, recording, done, error], taken],
  ['an error, a recording, a newer error, a result', [error, check, recording, error, done], taken],
  ['an error, a recording, a newer error, another recording, a result', [error, check, recording, error, recording, done], ''],
  ['an error, a recording that nobody hears, another recording, a result', [error, recording, check, recording, done], ''],
  ['an error, a recording that nobody hears, a newer error', [error, recording, check, error, done], taken]
];
/** Every look of the overlay, one after each step, after the first read and after the time of an error. */
async function looks(steps: string[], options: Parameters<typeof overlay>[0], checkFails = false, readFails = false) {
  const h = await overlay({ ...options, waits: 2, at: 10 }), seen: [string, ReturnType<typeof h.whole>][] = [];
  try {
    let sequence = 8;
    for (const step of steps) {
      if (step === error) await h.conflict();
      else if (step === expiry) await h.expire();
      else if (step === check) await (checkFails ? h.fail('invented failure of the check') : h.answer());
      else await h.publish(step === recording ? envelope(sequence++, recording) : envelope(11, done, { id: 'result-1', fallback: false }));
      seen.push([step, h.whole()]);
    }
    await (readFails ? h.fail('invented failure') : h.answer());
    seen.push(['read', h.whole()]);
    await h.expire();
    seen.push(['rest', h.whole()]);
    return seen;
  } finally { await h.cleanup(); }
}
for (const [outcome, sequence] of [['disproves', 11], ['confirms', 8], ['fails', 8]] as const) for (const readFails of [false, true])
  test(`an overlay whose check ${outcome}${outcome === 'fails' ? '' : ' the value'} goes on as one that starts then with nothing carried${readFails ? ', also when the first read fails' : ''}`, async () => {
    for (const [name, steps, alert] of orders) {
      const checking = await looks(steps, { stored: carries([], sequence) }, outcome === 'fails', readFails);
      expect([name, checking]).toEqual([name, await looks(steps, { late: true }, false, readFails)]);
      if (!readFails) expect([name, checking.at(-2)]).toEqual([name, ['read', { state: 'done', tone: alert ? 'error' : 'idle', status: alert ? 'Transcript ready' : '', alert, copy: Boolean(alert) }]]);
    }
  }, 60_000);

test('a value that the check does not disprove refuses a recording from before the state it held, and one that it disproves refuses none', async () => {
  const steps = [error, check, recording, done], left = { state: 'done', tone: 'error', status: 'Transcript ready', alert: taken, copy: true };
  for (const [name, sequence, checkFails, after] of [
    ['confirmed', 9, false, left], ['the check failed', 11, true, left], ['disproved', 11, false, { ...left, tone: 'idle', status: '', alert: '', copy: false }]
  ] as const) expect([name, (await looks(steps, { stored: carries([], sequence) }, checkFails)).at(-2)]).toEqual([name, ['read', after]]);
}, 60_000);

// Each of these would hide the finished state that native holds, or that of the next ordinary result, if it counted.
const text = carries([fallback]), earlier = { ...ordinary, sequence: 3 }, sequence = `"sequence":${fallback.sequence}`;
const malformed: [string, string][] = [
  ...['-1', '7.5', '1e100', '1e999', 'null', '"7"', '9007199254740992', 'true'].flatMap((value): [string, string][] => [
    [`the sequence ${value}`, text.replace(sequence, `"sequence":${value}`)],
    [`the last sequence ${value}`, carries([{ ...fallback, sequence: 3 }, fallback]).replace(sequence, `"sequence":${value}`)],
    [`the state sequence ${value}`, text.replace('"sequence":9', `"sequence":${value}`)]
  ]),
  ['the sequence NaN', carries([{ ...fallback, sequence: NaN }])], ['the sequence Infinity', carries([{ ...fallback, sequence: Infinity }])],
  ['no sequence', carries([{ ...fallback, sequence: undefined }])],
  ['an empty id', carries([{ ...fallback, id: '' }])], ['a number as id', carries([{ ...fallback, id: 7 }])],
  ['a number as kind', carries([{ ...fallback, fallback: 1 }])], ['no kind', carries([{ ...fallback, fallback: undefined }])],
  ['a text beside a result', carries([{ ...fallback, text: words }])], ['a further entry', carries([fallback, words])],
  ['a wrong last result', carries([fallback, { ...ordinary, id: '' }])], ['a last result of null', carries([fallback, null])],
  ['a wrong first result', carries([null, fallback])], ['a wrong result between two', carries([earlier, { ...ordinary, sequence: 5, id: '' }, fallback])],
  ['falling sequences', carries([{ ...ordinary, sequence: 6 }, { ...fallback, sequence: 5 }])],
  ['falling sequences after rising ones', carries([earlier, { ...ordinary, sequence: 6 }, { ...fallback, sequence: 5 }])],
  ['two results of one sequence', carries([fallback, { ...fallback, id: 'result-1' }])],
  ['17 results', carries(Array.from({ length: 17 }, (_, sequence) => ({ ...fallback, sequence, id: 'result-' + sequence })))],
  // The shapes of earlier builds: the owner alone, the owner and the newest result, the list alone.
  ['a result on its own', JSON.stringify(fallback)], ['the owner in a field', JSON.stringify({ owner: fallback })],
  ['the owner and the newest in two fields', JSON.stringify({ owner: earlier, newest: fallback })], ['the newest in a field', JSON.stringify({ newest: fallback })], ['a list on its own', JSON.stringify([fallback])],
  ['a further field', JSON.stringify({ ...held(9, fallback), text: words })], ['no list', '{"sequence":9}'], ['null for a list', carries(null)],
  ['a result in place of the list', carries(fallback)], ['a list in a list', carries([[fallback]])], ['no result', '{}'], ['an empty list', '[]'],
  ['an empty text', ''], ['a number', '1'], ['null', 'null'], ['half a value', '{']
];
test('a stored value that is wrong in any part counts as none, and the next ordinary result shows and announces as usual', async () => {
  for (const [name, stored] of [...malformed, ['nothing', undefined] as const]) {
    const h = await overlay({ stored, waits: 1, at: 20 });
    try {
      // Also before the first read: without a value there is no check, and the overlay listens at once.
      await h.publish(envelope(19, 'done'));
      expect([name, h.look(), h.stored()]).toEqual([name, ['done', ''], null]);
      await h.answer();
      expect([name, h.look()]).toEqual([name, ['done', '']]);
      await h.recycle();
      expect([name, h.reloads(), h.stored()]).toEqual([name, 1, held(20)]);
      await h.remount();
      await h.dictate('result-2');
      expect([name, h.look()]).toEqual([name, ['done', 'Transcript ready']]);
    } finally { await h.cleanup(); }
  }
}, 60_000);

test('a reload stores which result owns the held state, without any text', async () => {
  const late = { ...ordinary, sequence: 8 };
  for (const [name, states, stored, state] of [
    ['a state that names a fallback', [envelope(10, 'done', fallback)], held(10, { ...fallback, sequence: 10 }), 'idle'],
    ['a state after its History clear', [envelope(10, 'done', fallback), envelope(11, 'done')], held(11, { ...fallback, sequence: 10 }), 'idle'],
    ['a state whose owner was named late', [envelope(8, 'done', late)], held(9, late), 'done'],
    ['a state that nothing owns', [envelope(10, 'done')], held(10), 'done']
  ] as const) {
    const h = await overlay();
    try {
      for (const next of states) await h.publish(next);
      await h.recycle();
      expect([name, h.reloads(), h.stored()]).toEqual([name, 1, stored]);
      expect(Object.values({ ...h.storage }).join()).not.toContain('Invented');
      await h.remount();
      expect([name, h.look(), h.stored()]).toEqual([name, [state, ''], null]);
    } finally { await h.cleanup(); }
  }
}, 60_000);

test('a value that an overlay could not read is gone after its own reload, also when that carries nothing', async () => {
  for (const [name, failing, later] of [['a read', 'getItem', undefined], ['a removal', 'removeItem', undefined], ['a read', 'getItem', ordinary]] as const) {
    const h = await overlay({ stored: text, failing: [failing] });
    try {
      // Without the value the overlay starts as if no result had been named.
      expect([name, h.look(), h.stored()]).toEqual([name, ['done', ''], held(9, fallback)]);
      h.fails.clear();
      if (later) await h.publish(envelope(10, 'done', later));
      await h.recycle();
      expect([name, h.reloads(), h.stored()]).toEqual([name, 1, later ? held(10, { ...later, sequence: 10 }) : held(9)]);
      await h.remount();
      expect([name, h.look()]).toEqual([name, ['done', '']]);
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Every reload tries to remove the stored value before it writes. A store that refuses both keeps the value of an earlier
// reload, and if it works again at the next start, that value is read: its results are true, but may be out of date.
test('storage that fails at the reload never stops it, and the value of an earlier reload stays only if its removal and the write both fail', async () => {
  for (const [failing, stored] of [[['removeItem'], held(10, { ...ordinary, sequence: 10 })], [['setItem'], null], [['getItem', 'setItem', 'removeItem'], held(9, fallback)]] as const) {
    const h = await overlay({ stored: text, failing: ['getItem'] });
    try {
      h.fails.clear();
      for (const name of failing) h.fails.add(name);
      await h.publish(envelope(10, 'done', ordinary));
      await h.recycle();
      expect([failing, h.reloads(), h.stored()]).toEqual([failing, 1, stored]);
      h.fails.clear();
      await h.remount();
      expect([failing, h.look(), h.stored()]).toEqual([failing, ['done', ''], null]);
    } finally { await h.cleanup(); }
  }
}, 60_000);

test('each reload carries only its own owner', async () => {
  const h = await overlay();
  try {
    await h.publish(envelope(10, 'done', fallback));
    await h.recycle();
    expect(h.stored()).toEqual(held(10, { ...fallback, sequence: 10 }));
    await h.remount();
    expect(h.look()).toEqual(['idle', '']);
    await h.publish(envelope(12, 'done', ordinary));
    await h.publish(envelope(13, 'done'));
    await h.recycle();
    expect([h.reloads(), h.stored()]).toEqual([2, held(13, { ...ordinary, sequence: 12 })]);
    await h.remount();
    expect([h.look(), h.stored()]).toEqual([['done', ''], null]);
  } finally { await h.cleanup(); }
}, 60_000);
