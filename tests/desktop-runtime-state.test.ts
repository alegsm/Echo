import { expect, test } from 'bun:test';
import type { EchoSnapshot, NamedResult } from '../src/lib/core/types';
import type { TranscriptRecord } from '../src/lib/core/transcript';
import { createNativeRuntimeState } from '../src/lib/runtime/desktop/native-runtime-state';

type Told = { newest?: string; owner?: string };
const label = (result?: NamedResult) => result && `${result.id} ${result.fallback ? 'fallback' : 'ordinary'}`;
const envelope = (sequence: number, id?: string, fallback = false) => ({ sequence, snapshot: { mode: 'desktop', state: 'done', activeShortcut: 'Fn',
  activeProviderId: 'groq-whisper-turbo', lastTranscript: id && { id, text: 'Invented words', ...(fallback && { fallbackFrom: 'groq-whisper-turbo' }) } as TranscriptRecord
} as EchoSnapshot });

function runtimeState(carried?: NamedResult) {
  const named: Told[] = [], states: Told[] = [];
  const state = createNativeRuntimeState({ invoke: async () => { throw new Error('unused'); }, listen: async () => () => {} },
    (newest, owner) => named.push({ newest: label(newest), owner: label(owner) }), carried);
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

// An id object in place of a string shows what the state still holds after a collection.
test('a long run keeps no names that can own no state anymore', async () => {
  const state = createNativeRuntimeState({ invoke: async () => { throw new Error('unused'); }, listen: async () => () => {} });
  const ids: WeakRef<object>[] = [], runs = 1_000;
  const id = () => { const value = new String('result'); ids.push(new WeakRef(value)); return value as string; };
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
  expect(state.getOwner()).toBe(state.getNewestResult()!);
});
