import { expect, test } from 'bun:test';
import type { EchoSnapshot, NamedResult } from '../src/lib/core/types';
import type { TranscriptRecord } from '../src/lib/core/transcript';
import { createNativeRuntimeState } from '../src/lib/runtime/desktop/native-runtime-state';

type Told = { newest?: string; owner?: string };
const label = (result?: NamedResult) => result && `${result.id} ${result.fallback ? 'fallback' : 'ordinary'}`;
const envelope = (sequence: number, id?: string, fallback = false) => ({ sequence, snapshot: { mode: 'desktop', state: 'done', activeShortcut: 'Fn',
  activeProviderId: 'groq-whisper-turbo', lastTranscript: id && { id, text: 'Invented words', ...(fallback && { fallbackFrom: 'groq-whisper-turbo' }) } as TranscriptRecord
} as EchoSnapshot });

function runtimeState(...carried: NamedResult[]) {
  const named: Told[] = [], states: Told[] = [];
  const state = createNativeRuntimeState({ invoke: async () => { throw new Error('unused'); }, listen: async () => () => {} },
    (newest, owner) => named.push({ newest: label(newest), owner: label(owner) }), carried.length ? { namings: carried } : undefined);
  state.subscribe((_, owner) => states.push({ owner: label(owner) }));
  return { state, named, states };
}

test('a state that names no result belongs to the last one named at or below its own sequence', () => {
  const { state, named, states } = runtimeState();
  state.apply(envelope(2, 'a', true));
  state.apply(envelope(3));
  // The answer of a canceled dictation runs ahead. It is the newest result, and not the owner of an earlier state.
  state.nameResult(envelope(9, 'b'));
  expect([label(state.getNewestResult()), label(state.getOwner())]).toEqual(['b ordinary', 'a fallback']);
  state.apply(envelope(5));
  state.apply(envelope(9, 'b'));
  state.apply(envelope(10));
  expect(states).toEqual([{ owner: 'a fallback' }, { owner: 'a fallback' }, { owner: 'a fallback' }, { owner: 'b ordinary' }, { owner: 'b ordinary' }]);
  expect(named).toEqual([{ newest: 'a fallback', owner: undefined }, { newest: 'b ordinary', owner: 'a fallback' }]);
});

test('a state that names a result belongs to it, whatever was named before or after', () => {
  const { state, named, states } = runtimeState();
  state.nameResult(envelope(9, 'c'));
  state.apply(envelope(5, 'b', true));
  state.nameResult(envelope(4, 'a'));
  expect(states).toEqual([{ owner: 'b fallback' }]);
  expect([label(state.getNewestResult()), label(state.getOwner())]).toEqual(['c ordinary', 'b fallback']);
  expect(named).toEqual([{ newest: 'c ordinary', owner: undefined }]);
});

test('a late name at or below the sequence of the state changes its owner, not the newest result or the state', () => {
  const { state, named, states } = runtimeState();
  state.apply(envelope(6));
  state.nameResult(envelope(9, 'c'));
  expect(state.getOwner()).toBeUndefined();
  expect(state.apply(envelope(5, 'b', true))).toBeFalse();
  // Named before the owner, so it owns nothing. A repeated name says nothing new.
  state.nameResult(envelope(3, 'a'));
  state.nameResult(envelope(5, 'b', true));
  // Above the state: it owns the next one only once that reaches it.
  state.nameResult(envelope(7, 'd'));
  expect(label(state.getOwner())).toBe('b fallback');
  state.apply(envelope(8));
  expect(states).toEqual([{ owner: undefined }, { owner: 'd ordinary' }]);
  expect(label(state.getNewestResult())).toBe('c ordinary');
  expect(named).toEqual([{ newest: 'c ordinary', owner: undefined }, { newest: 'c ordinary', owner: 'b fallback' }]);
  state.dispose();
  state.nameResult(envelope(20, 'e'));
  expect([label(state.getNewestResult()), label(state.getOwner())]).toEqual(['c ordinary', 'd ordinary']);
});

test('a result carried over a reload owns a cleared state from its own sequence on, until a later name', () => {
  const { state, named, states } = runtimeState({ sequence: 5, id: 'a', fallback: true });
  expect([label(state.getNewestResult()), label(state.getOwner())]).toEqual(['a fallback', undefined]);
  // Native never reads a lower sequence than it sent before. If it did, the carried result would not own that state.
  state.apply(envelope(4));
  state.apply(envelope(5));
  state.apply(envelope(6));
  state.nameResult(envelope(9, 'b'));
  state.apply(envelope(8));
  state.apply(envelope(10));
  expect(states).toEqual([{ owner: undefined }, { owner: 'a fallback' }, { owner: 'a fallback' }, { owner: 'a fallback' }, { owner: 'b ordinary' }]);
  expect(named).toEqual([{ newest: 'b ordinary', owner: 'a fallback' }]);
});

test('of the owner and the newest result carried over a reload, each owns a cleared state from its own sequence on', () => {
  const { state, states } = runtimeState({ sequence: 5, id: 'a', fallback: true }, { sequence: 9, id: 'b', fallback: false });
  expect([label(state.getNewestResult()), label(state.getOwner())]).toEqual(['b ordinary', undefined]);
  state.apply(envelope(8));
  state.apply(envelope(9));
  expect(states).toEqual([{ owner: 'a fallback' }, { owner: 'b ordinary' }]);
  // Without an owner the newest result stands alone.
  const alone = runtimeState({ sequence: 9, id: 'b', fallback: true });
  alone.state.apply(envelope(8));
  alone.state.apply(envelope(10));
  expect(alone.states).toEqual([{ owner: undefined }, { owner: 'b fallback' }]);
});

test('a result carried between the owner and the newest one owns the cleared states between them', () => {
  const carried = [{ sequence: 3, id: 'a', fallback: false }, { sequence: 5, id: 'm', fallback: true }, { sequence: 9, id: 'n', fallback: false }];
  // The first state that the new runtime hears can be any of them.
  for (const [sequences, owners] of [[[6, 7, 10], ['m fallback', 'm fallback', 'n ordinary']], [[4, 6, 9], ['a ordinary', 'm fallback', 'n ordinary']]] as const) {
    const { state, named, states } = runtimeState(...carried);
    expect(state.getCarried()).toEqual({ namings: carried });
    for (const sequence of sequences) state.apply(envelope(sequence));
    // After a later state one from before it changes nothing.
    expect(state.apply(envelope(8))).toBeFalse();
    expect(states).toEqual(owners.map(owner => ({ owner })));
    expect([named, label(state.getOwner()), state.getCarried()]).toEqual([[], 'n ordinary', { sequence: sequences[2], namings: carried.slice(2) }]);
  }
});

type Envelope = ReturnType<typeof envelope>;
/** A runtime state that waits for its first read of the native state, while events already reach it. */
async function startedState(carried?: Parameters<typeof createNativeRuntimeState>[2]) {
  const told: { sequence?: number; newest?: string; owner?: string }[] = [], read = Promise.withResolvers<Envelope>();
  let hear: (event: { payload: Envelope }) => void = () => {};
  const state = createNativeRuntimeState({ invoke: () => read.promise as Promise<never>, listen: async (_, listener) => { hear = listener as unknown as typeof hear; return () => {}; } },
    (newest, owner) => told.push({ newest: label(newest), owner: label(owner) }), carried);
  const sequences = new Map<EchoSnapshot, number>();
  const receive = (next: Envelope) => { sequences.set(next.snapshot, next.sequence); return next; };
  state.subscribe((snapshot, owner) => told.push({ sequence: sequences.get(snapshot), owner: label(owner) }));
  const started = state.start();
  await Promise.resolve();
  return { state, told, hear: (next: Envelope) => hear({ payload: receive(next) }), async read(next: Envelope) { read.resolve(receive(next)); await started; },
    holds: () => ({ ...state.getCarried(), newest: label(state.getNewestResult()), owner: label(state.getOwner()) }) };
}
const max = Number.MAX_SAFE_INTEGER, a = { sequence: 5, id: 'a', fallback: true }, n = { sequence: 14, id: 'n', fallback: false };

test('a runtime state that starts with the sequence it held before takes no state from before that, only its name', async () => {
  for (const first of [14, 15]) {
    const { told, hear, read, holds } = await startedState({ sequence: 10, namings: [a, n] });
    // Two events from before the held state, the second one of a History clear. The first names a result between the two.
    hear(envelope(8, 'm'));
    hear(envelope(9));
    expect(told).toEqual([]);
    // One at that sequence is the state again.
    hear(envelope(10));
    expect(told).toEqual([{ sequence: 10, owner: 'm ordinary' }]);
    hear(envelope(9));
    // The first read is at or above all that was carried, so that stays.
    await read(envelope(first));
    expect(told.slice(1)).toEqual([{ sequence: first, owner: 'n ordinary' }]);
    expect(holds()).toEqual({ sequence: first, namings: [n], newest: 'n ordinary', owner: 'n ordinary' });
  }
  // Without events the first read is the first state, also at the carried sequence.
  const { told, read, holds } = await startedState({ sequence: 10, namings: [a] });
  await read(envelope(10));
  expect(told).toEqual([{ sequence: 10, owner: 'a fallback' }]);
  expect(holds()).toEqual({ sequence: 10, namings: [a], newest: 'a fallback', owner: 'a fallback' });
});

test('a first read below anything carried drops all of it, and the runtime state goes on as a fresh one', async () => {
  const early = [envelope(3, 'e', true), envelope(4), envelope(2, 'd')], held = envelope(6);
  for (const [name, carried] of [
    ['the state', { sequence: max, namings: [a] }], ['the state alone', { sequence: 10, namings: [] }],
    ['a result', { sequence: 6, namings: [a, { ...n, sequence: max }] }], ['a result without a state', { namings: [a, n] }],
    ['both', { sequence: 10, namings: [a, n] }]
  ] as const) for (const [events, first, owner, sequence] of [
    // Nothing came before the read; events from before it; one that overtook its answer; a name from it.
    [[], envelope(9), undefined, 9], [early, envelope(9), 'e fallback', 9], [[...early, held], envelope(5), 'e fallback', 6],
    [[...early, held], envelope(9, 'r'), 'r ordinary', 9], [[envelope(8, 'l')], envelope(7), 'l ordinary', 8]
  ] as const) {
    const wrong = await startedState(carried), fresh = await startedState();
    for (const { hear, read } of [wrong, fresh]) { for (const event of events) hear(event); await read(first); }
    expect([name, wrong.holds()]).toEqual([name, fresh.holds()]);
    expect([name, wrong.holds()]).toMatchObject([name, { sequence, newest: owner, owner }]);
    // What its listeners heard last is that, too.
    for (const { told } of [wrong, fresh]) expect([name, told.findLast(one => one.sequence !== undefined)?.sequence, told.at(-1)?.owner]).toEqual([name, sequence, owner]);
    expect([name, wrong.told.findLast(one => 'newest' in one)?.newest]).toEqual([name, owner]);
  }
});

// An id object in place of a string shows what the state still holds after a collection.
test('a long run keeps no names that can own no state anymore', async () => {
  const state = createNativeRuntimeState({ invoke: async () => { throw new Error('unused'); }, listen: async () => () => {} });
  const ids: WeakRef<object>[] = [], runs = 1_000;
  const id = () => { const value = new String('result-' + ids.length); ids.push(new WeakRef(value)); return value as string; };
  for (let run = 0; run < runs; run++) {
    const at = run * 10;
    state.apply(envelope(at + 2, id()));
    state.nameResult(envelope(at + 9, id()));
    state.apply(envelope(at + 5));
    state.nameResult(envelope(at + 4, id()));
    state.apply(envelope(at + 10));
    if (run % 100 === 0) await new Promise(resolve => setTimeout(resolve));
  }
  await new Promise(resolve => setTimeout(resolve));
  Bun.gc(true);
  expect(ids).toHaveLength(3 * runs);
  expect(ids.filter(held => held.deref()).length).toBeLessThan(runs / 10);
  // The answer of the last run, the second of its three names, is the newest result and owns the last state.
  const last = { sequence: 10 * runs - 1, id: `result-${3 * runs - 2}`, fallback: false };
  for (const result of [state.getOwner(), state.getNewestResult()]) expect({ ...result, id: String(result?.id) }).toEqual(last);
});
