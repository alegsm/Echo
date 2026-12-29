import { expect, test } from 'bun:test';
import type { EchoSnapshot, NamedResult } from '../src/lib/core/types';
import type { TranscriptRecord } from '../src/lib/core/transcript';
import { createNativeRuntimeState } from '../src/lib/runtime/desktop/native-runtime-state';

type Told = { newest?: string; owner?: string };
const label = (result?: NamedResult) => result && `${result.id} ${result.fallback ? 'fallback' : 'ordinary'}`;
const envelope = (sequence: number, id?: string, fallback = false) => ({ sequence, snapshot: { mode: 'desktop', state: 'done', activeShortcut: 'Fn',
  activeProviderId: 'groq-whisper-turbo', lastTranscript: id && { id, text: 'Invented words', ...(fallback && { fallbackFrom: 'groq-whisper-turbo' }) } as TranscriptRecord
} as EchoSnapshot });

const max = Number.MAX_SAFE_INTEGER, idle = () => new Promise(resolve => setTimeout(resolve));

function runtimeState(...carried: NamedResult[]) {
  const named: Told[] = [], states: Told[] = [], reads = [envelope(max)];
  // Native is past all that was carried, which is what the check reads. The first read never answers.
  const state = createNativeRuntimeState({ invoke: () => (reads.length ? Promise.resolve(reads.pop()) : new Promise(() => {})) as Promise<never>, listen: async () => () => {} },
    (newest, owner) => named.push({ newest: label(newest), owner: label(owner) }), carried.length ? { namings: carried } : undefined);
  state.subscribe((_, owner) => states.push({ owner: label(owner) }));
  return { state, named, states };
}
/** A runtime state that has checked these results. */
async function checkedState(...carried: NamedResult[]) {
  const checked = runtimeState(...carried);
  void checked.state.start();
  await idle();
  return checked;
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

test('a result carried over a reload owns a cleared state from its own sequence on, until a later name', async () => {
  const { state, named, states } = await checkedState({ sequence: 5, id: 'a', fallback: true });
  expect([label(state.getNewestResult()), label(state.getOwner())]).toEqual(['a fallback', undefined]);
  // Native never reads a lower sequence than it sent before. If it did, the carried result would not own that state.
  state.apply(envelope(4));
  state.apply(envelope(5));
  state.apply(envelope(6));
  state.nameResult(envelope(9, 'b'));
  state.apply(envelope(8));
  state.apply(envelope(10));
  expect(states).toEqual([{ owner: undefined }, { owner: 'a fallback' }, { owner: 'a fallback' }, { owner: 'a fallback' }, { owner: 'b ordinary' }]);
  expect(named).toEqual([{ newest: 'a fallback', owner: undefined }, { newest: 'b ordinary', owner: 'a fallback' }]);
});

test('of the owner and the newest result carried over a reload, each owns a cleared state from its own sequence on', async () => {
  const { state, states } = await checkedState({ sequence: 5, id: 'a', fallback: true }, { sequence: 9, id: 'b', fallback: false });
  expect([label(state.getNewestResult()), label(state.getOwner())]).toEqual(['b ordinary', undefined]);
  state.apply(envelope(8));
  state.apply(envelope(9));
  expect(states).toEqual([{ owner: 'a fallback' }, { owner: 'b ordinary' }]);
  // Without an owner the newest result stands alone.
  const alone = await checkedState({ sequence: 9, id: 'b', fallback: true });
  alone.state.apply(envelope(8));
  alone.state.apply(envelope(10));
  expect(alone.states).toEqual([{ owner: undefined }, { owner: 'b fallback' }]);
});

test('a result carried between the owner and the newest one owns the cleared states between them', async () => {
  const carried = [{ sequence: 3, id: 'a', fallback: false }, { sequence: 5, id: 'm', fallback: true }, { sequence: 9, id: 'n', fallback: false }];
  // The first state that the new runtime hears can be any of them.
  for (const [sequences, owners] of [[[6, 7, 10], ['m fallback', 'm fallback', 'n ordinary']], [[4, 6, 9], ['a ordinary', 'm fallback', 'n ordinary']]] as const) {
    const { state, named, states } = await checkedState(...carried);
    expect(state.getCarried()).toEqual({ namings: carried });
    for (const sequence of sequences) state.apply(envelope(sequence));
    // After a later state one from before it changes nothing.
    expect(state.apply(envelope(8))).toBeFalse();
    expect(states).toEqual(owners.map(owner => ({ owner })));
    expect([named, label(state.getOwner()), state.getCarried()]).toEqual([[{ newest: 'n ordinary', owner: undefined }], 'n ordinary', { sequence: sequences[2], namings: carried.slice(2) }]);
  }
});

type Envelope = ReturnType<typeof envelope>;
/** A runtime state at its start. The test answers each read of the native state, and an event that comes before the runtime
 * state listens reaches nobody. With a `check` that first read of a carried value is settled already. */
async function startedState(carried?: Parameters<typeof createNativeRuntimeState>[2], check?: Envelope | Error) {
  const told: { sequence?: number; newest?: string; owner?: string }[] = [], calls: string[] = [], reads: PromiseWithResolvers<Envelope>[] = [];
  let hear: ((event: { payload: Envelope }) => void) | undefined;
  const state = createNativeRuntimeState({
    invoke() { calls.push('read'); reads.push(Promise.withResolvers<Envelope>()); return reads.at(-1)!.promise as Promise<never>; },
    async listen(_, listener) { calls.push('listen'); hear = listener as unknown as typeof hear; return () => { calls.push('unlisten'); hear = undefined; }; }
  }, (newest, owner) => told.push({ newest: label(newest), owner: label(owner) }), carried);
  state.subscribe((_, owner) => told.push({ sequence: state.getCarried().sequence, owner: label(owner) }));
  const ended = state.start().then(() => 'started', (reason: unknown) => reason);
  /** Settles the oldest read that waits, or a later one. */
  const settle = async (next: Envelope | Error, at = 0) => {
    const [read] = reads.splice(at, 1);
    if (next instanceof Error) read.reject(next); else read.resolve(next);
    await idle();
  };
  await idle();
  if (check) await settle(check);
  return { state, told, calls, ended, settle, hear: (next: Envelope) => hear?.({ payload: next }),
    holds: () => ({ ...state.getCarried(), newest: label(state.getNewestResult()), owner: label(state.getOwner()) }) };
}
const a = { sequence: 5, id: 'a', fallback: true }, n = { sequence: 14, id: 'n', fallback: false }, failure = new Error('invented failure');
const nothing = { sequence: undefined, namings: [], newest: undefined, owner: undefined };

test('a runtime state that starts with the sequence it held before takes no state from before that, only its name', async () => {
  // Native is at the highest carried sequence or past it, or the check fails. Its own answer is no state and names nothing.
  for (const [check, first] of [[envelope(14, 'x'), 14], [envelope(15, 'x'), 15], [failure, 14], [failure, 15]] as const) {
    const { state, told, calls, ended, settle, hear, holds } = await startedState({ sequence: 10, namings: [a, n] });
    // Until the check settles nothing listens, and the runtime state holds and tells nothing of the value.
    hear(envelope(12, 'l'));
    expect([calls, told, state.getSnapshot(), holds()]).toEqual([['read'], [], undefined, nothing]);
    await settle(check);
    expect([calls, told.splice(0), state.getSnapshot()]).toEqual([['read', 'listen', 'read'], [{ newest: 'n ordinary', owner: undefined }], undefined]);
    expect(holds()).toEqual({ sequence: undefined, namings: [a, n], newest: 'n ordinary', owner: undefined });
    // Two events from before the held state, the second one of a History clear. The first names a result between the two.
    hear(envelope(8, 'm'));
    hear(envelope(9));
    expect(told).toEqual([]);
    // One at that sequence is the state again.
    hear(envelope(10));
    expect(told).toEqual([{ sequence: 10, owner: 'm ordinary' }]);
    hear(envelope(9));
    await settle(envelope(first));
    expect([await ended, told.slice(1)]).toEqual(['started', [{ sequence: first, owner: 'n ordinary' }]]);
    expect(holds()).toEqual({ sequence: first, namings: [n], newest: 'n ordinary', owner: 'n ordinary' });
    expect([calls, state.getSnapshot()]).toEqual([['read', 'listen', 'read'], envelope(first).snapshot]);
  }
  // Without events the first read is the first state, also at the carried sequence.
  const { told, settle, holds } = await startedState({ sequence: 10, namings: [a] }, envelope(10));
  await settle(envelope(10));
  expect(told).toEqual([{ newest: 'a fallback', owner: undefined }, { sequence: 10, owner: 'a fallback' }]);
  expect(holds()).toEqual({ sequence: 10, namings: [a], newest: 'a fallback', owner: 'a fallback' });
  // A value without a result has nothing to tell.
  expect((await startedState({ sequence: 10, namings: [] }, envelope(10))).told).toEqual([]);
});

test('a check below anything carried forgets all of it, and the runtime state then does what one without a value does, call for call', async () => {
  const early = [envelope(3, 'e', true), envelope(4), envelope(2, 'd')], held = envelope(6);
  for (const [name, carried] of [
    ['the state', { sequence: max, namings: [a] }], ['the state alone', { sequence: 10, namings: [] }],
    ['a result', { sequence: 6, namings: [a, { ...n, sequence: 10 }] }], ['a result without a state', { namings: [a, n] }],
    ['both', { sequence: 10, namings: [a, n] }]
  ] as const) for (const [events, first, owner, sequence] of [
    // Nothing came before the read; events from before it; one that overtook its answer; a name from it.
    [[], envelope(9), undefined, 9], [early, envelope(9), 'e fallback', 9], [[...early, held], envelope(5), 'e fallback', 6],
    [[...early, held], envelope(9, 'r'), 'r ordinary', 9], [[envelope(8, 'l')], envelope(7), 'l ordinary', 8]
  ] as const) {
    const wrong = await startedState(carried), fresh = await startedState();
    const same = (when: string) => expect([name, when, wrong.told, wrong.holds(), wrong.state.getSnapshot(), wrong.calls.slice(1)])
      .toEqual([name, when, fresh.told, fresh.holds(), fresh.state.getSnapshot(), fresh.calls]);
    expect([name, wrong.calls, wrong.told, wrong.holds()]).toEqual([name, ['read'], [], nothing]);
    // The answer of the check names a result, and that is not told either.
    await wrong.settle(envelope(9, 'x'));
    expect(fresh.calls).toEqual(['listen', 'read']);
    same('after the check');
    for (const event of events) { for (const { hear } of [wrong, fresh]) hear(event); same('after the event at ' + event.sequence); }
    for (const { settle } of [wrong, fresh]) await settle(first);
    same('after the first read');
    expect([name, wrong.holds(), await wrong.ended]).toMatchObject([name, { sequence, newest: owner, owner }, 'started']);
  }
});

test('a check that fails leaves the value in place for good, and the start then fails only with its first read', async () => {
  const read = new Error('another invented failure');
  const { state, told, ended, settle, hear, holds } = await startedState({ sequence: 10, namings: [a, n] }, failure);
  // An answer below the value is no state, and removes nothing.
  await settle(envelope(9, 'm'));
  expect([await ended, told, state.getSnapshot()]).toEqual(['started', [{ newest: 'n ordinary', owner: undefined }], undefined]);
  expect(holds()).toEqual({ sequence: undefined, namings: [a, { sequence: 9, id: 'm', fallback: false }, n], newest: 'n ordinary', owner: undefined });
  hear(envelope(12));
  expect(told.slice(1)).toEqual([{ sequence: 12, owner: 'm ordinary' }]);

  const failed = await startedState({ sequence: 10, namings: [a, n] }, failure);
  await failed.settle(read);
  expect(await failed.ended).toBe(read);
  expect(failed.holds()).toMatchObject({ namings: [a, n], newest: 'n ordinary' });
});

// An answer to a command of this runtime is as late as the check, so the first one decides in its place, before it counts itself.
test('the first answer that comes before the check settles decides on the value, and the check changes nothing after it', async () => {
  const carried = { sequence: 10, namings: [a, n] };
  type State = Awaited<ReturnType<typeof startedState>>;
  for (const [name, take] of [
    ['a dictation', ({ state }: State, next: Envelope) => { state.apply(next); }],
    ['a canceled dictation', ({ state }: State, next: Envelope) => { state.nameResult(next); }],
    ['a read', async ({ state, settle }: State, next: Envelope) => { const done = state.refresh(); await settle(next, 1); await done; }]
  ] as const) for (const [verdict, at, sure, others] of [['true', 16, envelope(16), [envelope(9), failure]], ['false', 13, envelope(9), [envelope(16), failure]]] as const)
    for (const other of others) for (const next of [envelope(at, 'r'), envelope(at)]) {
      const early = await startedState(carried), usual = await startedState(carried, sure);
      const told = [name, verdict, next.snapshot.lastTranscript?.id, other];
      const same = () => expect([...told, early.told, early.holds(), early.state.getSnapshot()]).toEqual([...told, usual.told, usual.holds(), usual.state.getSnapshot()]);
      for (const state of [early, usual]) await take(state, next);
      same();
      if (verdict === 'true') expect(early.told[0]).toEqual({ newest: 'n ordinary', owner: undefined });
      else expect(early.holds().namings).toEqual(next.snapshot.lastTranscript ? [{ sequence: at, id: 'r', fallback: false }] : []);
      await early.settle(other);
      same();
      expect(early.calls.slice(-2)).toEqual(['listen', 'read']);
      for (const state of [early, usual]) { state.hear(envelope(9, 'late')); await state.settle(envelope(17)); }
      same();
    }
  // A read that fails is no answer.
  const { state, settle, told, holds } = await startedState(carried), refreshed = state.refresh().catch((error: unknown) => error);
  await settle(failure, 1);
  expect([await refreshed, holds()]).toEqual([failure, nothing]);
  await settle(envelope(9));
  expect([told, holds()]).toEqual([[], nothing]);
});

/** Weak references to the snapshots of events, to see which of them something still holds. Each event has its own snapshot. */
function watched(hear: (next: Envelope) => void) {
  const snapshots: WeakRef<object>[] = [];
  return { snapshots, hear(sequence: number, id?: string) { const next = envelope(sequence, id); snapshots.push(new WeakRef(next.snapshot)); hear(next); },
    async kept() { await idle(); Bun.gc(true); return snapshots.filter(held => held.deref()).length; } };
}

test('a runtime state with a carried value keeps no event after its first read has failed', async () => {
  const { state, told, hear, ended, settle, holds } = await startedState({ sequence: 10, namings: [a, n] }, envelope(14)), events = watched(hear);
  for (const [sequence, id] of [[8, 'm'], [9], [11], [10]] as const) events.hear(sequence, id);
  // The caller gets that very failure, and what was carried stays.
  await settle(failure);
  expect(await ended).toBe(failure);
  expect(told).toEqual([{ newest: 'n ordinary', owner: undefined }, { sequence: 11, owner: 'm ordinary' }]);
  expect(holds()).toEqual({ sequence: 11, namings: [{ sequence: 8, id: 'm', fallback: false }, n], newest: 'n ordinary', owner: 'm ordinary' });
  // Of all the snapshots only that of the state is still needed.
  for (let sequence = 12; sequence < 512; sequence++) events.hear(sequence, sequence % 3 ? undefined : 'result-' + sequence);
  expect(state.getCarried().sequence).toBe(511);
  expect(events.snapshots).toHaveLength(504);
  expect(await events.kept()).toBeLessThan(50);
});

test('a runtime state that is disposed while its check waits listens to nothing and tells nothing, and one disposed later keeps no event', async () => {
  for (const check of [envelope(41, 'r'), envelope(3, 'r'), failure]) {
    const { state, told, calls, ended, settle, holds } = await startedState({ sequence: 10, namings: [a] });
    state.dispose();
    await settle(check);
    state.nameResult(envelope(42, 's'));
    expect([await ended, calls, told, state.getSnapshot(), holds()]).toEqual(['started', ['read'], [], undefined, nothing]);
  }
  const { state, hear, settle, calls } = await startedState({ sequence: 10, namings: [a] }, envelope(10)), events = watched(hear);
  for (let sequence = 11; sequence < 41; sequence++) events.hear(sequence, 'result-' + sequence);
  state.dispose();
  expect(await events.kept()).toBeLessThan(5);
  await settle(envelope(41));
  expect([calls, state.getCarried().sequence]).toEqual([['read', 'listen', 'read', 'unlisten'], 40]);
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

test('a state says that the next recording is live only when native said so', () => {
  const { state } = runtimeState();
  const seen: unknown[] = [];
  state.subscribe(snapshot => seen.push(snapshot.live));
  const live = envelope(2);
  live.snapshot.live = true;
  state.apply(live);
  state.apply(envelope(3));
  expect(seen).toEqual([true, undefined]);
});
