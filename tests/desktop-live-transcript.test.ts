import { expect, test } from 'bun:test';
import { createPartialTranscriptState } from '../src/lib/runtime/desktop/partial-transcript-state';

/** The state behind its three native events. Dictation "a" records in session "s" as job 7. */
async function recording() {
  const changes: unknown[] = [];
  const listeners = new Map<string, (event: { payload: unknown }) => void>();
  const state = createPartialTranscriptState(projection => changes.push(projection));
  await state.start({
    invoke: async <T>() => undefined as T,
    async listen(name, listener) {
      listeners.set(name, listener as (event: { payload: unknown }) => void);
      return () => { listeners.delete(name); };
    }
  });
  const send = (name: string, payload: unknown) => listeners.get(name)?.({ payload });
  let sequence = 0;
  const capture = (phase: string, more: object = {}) =>
    send('echo-audio-capture', { sequence: ++sequence, intentId: 'a', sessionId: 's', phase, outcome: phase, ...more });
  const job = (jobState: string, more: object = {}) =>
    send('echo-stt-job', { intentId: 'a', sessionId: 's', jobSequence: 7, state: jobState, ...more });
  const live = (ordinal: number, text: string, more: object = {}) => send('echo-partial-transcript',
    { live: true, sessionId: 's', jobSequence: 7, dictationId: 'a', ordinal, text, changedWords: [], ...more });
  state.begin('a');
  capture('recording');
  job('transcribing');
  return { state, changes, send, capture, job, live, shown: () => state.getProjection()?.text };
}

test('a live preview shows before any finished piece and replaces the one before it as a whole', async () => {
  const { changes, live } = await recording();
  live(0, 'amber kettle', { changedWords: [{ start: 6, end: 12 }] });
  expect(changes.at(-1)).toEqual({ dictationId: 'a', ordinal: 0, text: 'amber kettle',
    changedWords: [{ start: 6, end: 12 }], eligible: true, phase: 'active' });
  live(3, 'amber settles down');
  expect(changes.at(-1)).toEqual({ dictationId: 'a', ordinal: 3, text: 'amber settles down',
    changedWords: [], eligible: true, phase: 'active' });
  live(4, '');
  expect(changes.at(-1)).toMatchObject({ ordinal: 4, text: '' });
});

test('a live preview of another dictation, session or job, or an older one, changes nothing', async () => {
  const { changes, live, shown } = await recording();
  live(2, 'amber kettle');
  const accepted = changes.length;
  for (const [ordinal, more] of [
    [3, { dictationId: 'b' }], [3, { sessionId: 'other' }], [3, { sessionId: undefined }],
    [3, { jobSequence: 6 }], [3, { jobSequence: 8 }], [3, { jobSequence: undefined }], [2, {}], [1, {}]
  ] as const) live(ordinal, 'stale', more);
  expect(changes).toHaveLength(accepted);
  live(3, 'amber kettles');
  expect(shown()).toBe('amber kettles');
});

test('a live preview needs the job it names to have started', async () => {
  const { state, live, job, capture, shown } = await recording();
  state.begin('a');
  capture('recording');
  live(0, 'early');
  expect(shown()).toBe('');
  job('transcribing');
  live(0, 'amber');
  expect(shown()).toBe('amber');
});

test('the live preview stays as it is once the recording stops', async () => {
  for (const [phase, more] of [['stopping', {}], ['idle', { outcome: 'artifact_created' }],
    ['idle', { intentId: null, sessionId: null }]] as const) {
    const { changes, live, capture, shown, state } = await recording();
    live(0, 'amber');
    capture('stopping', { intentId: 'b', sessionId: 'other' });
    capture('recording');
    live(1, 'amber kettle');
    expect(shown()).toBe('amber kettle');
    capture(phase, more);
    const stopped = changes.length;
    live(2, 'amber kettle and more');
    expect([phase, changes.length, shown()]).toEqual([phase, stopped, 'amber kettle']);
    // The next recording shows its own words again.
    state.begin('b');
    capture('recording', { intentId: 'b', sessionId: 't' });
    state.apply({ dictationId: 'b', ordinal: 0, text: 'next' });
    expect(shown()).toBe('next');
  }
});

test('nothing live comes back after the dictation ended, was cleared, or moved to the local model', async () => {
  for (const end of ['completed', 'failed', 'canceled', 'fallback_pending', 'fallback_running', 'clear', 'dispose']) {
    const { state, changes, live, job } = await recording();
    live(0, 'amber');
    if (end === 'clear') state.clear('a');
    else if (end === 'dispose') state.dispose();
    else job(end);
    const ended = changes.length;
    live(1, 'late words');
    expect([end, changes.length]).toEqual([end, ended]);
  }
});

// Keep: the payloads that existed before live dictation, as native sends them, still mean the same.
test('finished pieces, local snapshots and piece states are taken as before', async () => {
  const { changes, send, capture } = await recording();
  const partial = (payload: object) => send('echo-partial-transcript', payload);
  partial({ dictationId: 'a', ordinal: 0, text: ' first ' });
  expect(changes.at(-1)).toMatchObject({ text: 'first', eligible: false });
  capture('recording', { outcome: 'segment_closed' });
  partial({ dictationId: 'a', ordinal: 1, text: ' second ', canCorrect: true });
  expect(changes.at(-1)).toMatchObject({ text: 'first second', eligible: true, canCorrect: true });
  partial({ dictationId: 'a', ordinal: 2, text: 'whole text', changedWords: [{ start: 0, end: 5 }], canCorrect: false });
  expect(changes.at(-1)).toMatchObject({ text: 'whole text', changedWords: [{ start: 0, end: 5 }], canCorrect: false });
  partial({ dictationId: 'a', ordinal: 3, text: '', status: 'gap' });
  expect(changes.at(-1)).toMatchObject({ text: 'whole text', status: 'gap', statusOrdinal: 3 });
  // A piece that finishes after the stop still counts, unlike a live preview.
  capture('stopping');
  partial({ dictationId: 'a', ordinal: 4, text: 'third' });
  expect(changes.at(-1)).toMatchObject({ text: 'whole text third' });
});
