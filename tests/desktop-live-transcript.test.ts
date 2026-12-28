import { expect, test } from 'bun:test';
import { createPartialTranscriptState } from '../src/lib/runtime/desktop/partial-transcript-state';

/** The state behind its three native events. Dictation "a" records in session "s" as job 7. */
async function recording() {
  const changes: unknown[] = [];
  /** The phase and session of each capture event that the runtime hears of. */
  const heard: unknown[] = [];
  const listeners = new Map<string, (event: { payload: unknown }) => void>();
  const state = createPartialTranscriptState(projection => changes.push(projection));
  await state.start({
    invoke: async <T>() => undefined as T,
    async listen(name, listener) {
      listeners.set(name, listener as (event: { payload: unknown }) => void);
      return () => { listeners.delete(name); };
    }
  }, ({ phase, sessionId }) => heard.push([phase, sessionId]));
  const send = (name: string, payload: unknown) => listeners.get(name)?.({ payload });
  let sequence = 0;
  const capture = (phase: string, more: object = {}) =>
    send('echo-audio-capture', { sequence: ++sequence, intentId: 'a', sessionId: 's', phase, outcome: phase, ...more });
  const job = (jobState: string, more: object = {}) =>
    send('echo-stt-job', { intentId: 'a', sessionId: 's', jobSequence: 7, state: jobState, ...more });
  const regular = (ordinal: number, text: string, more: object = {}) => send('echo-partial-transcript',
    { sessionId: 's', jobSequence: 7, dictationId: 'a', ordinal, text, changedWords: [], ...more });
  const live = (ordinal: number, text: string, more: object = {}) => regular(ordinal, text, { live: true, ...more });
  state.begin('a');
  capture('recording');
  job('transcribing');
  return { state, changes, heard, send, capture, job, live, regular, shown: () => state.getProjection()?.text };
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

/** The same recording on both routes. `speech` is all that was said so far, and `edit` a correction of it. */
async function drafted(route: 'live' | 'regular') {
  const h = await recording();
  const words = h[route];
  h.capture('recording', { outcome: 'segment_closed' });
  return { ...h,
    speech: (ordinal: number, revision: number, text: string, more: object = {}) => words(ordinal, text, { draft: { revision }, ...more }),
    edit: (ordinal: number, revision: number, activation: number, text = 'amber casa', more: object = {}) =>
      words(ordinal, text, { draft: { revision, activation }, changedWords: [{ start: 6, end: 10 }], ...more }) };
}

for (const route of ['live', 'regular'] as const) {
  test(`an edit shows only in place of the ${route} speech it was made of`, async () => {
    const { changes, speech, edit, shown } = await drafted(route);
    edit(2, 1, 10);
    expect(shown()).toBe('');
    speech(1, 1, 'amber caza');
    expect(changes.at(-1)).toEqual({ dictationId: 'a', ordinal: 1, text: 'amber caza', changedWords: [], eligible: true, phase: 'active' });
    edit(2, 1, 10);
    const corrected = { dictationId: 'a', ordinal: 2, text: 'amber casa', changedWords: [{ start: 6, end: 10 }], activation: 10,
      eligible: true, phase: 'active' };
    expect(changes.at(-1)).toEqual(corrected);
    const accepted = changes.length;
    edit(2, 1, 10, 'twice');
    expect(changes).toHaveLength(accepted);

    // The same words again are newer speech. A higher ordinal alone gives an older edit no right to replace them.
    speech(4, 2, 'amber caza');
    expect(changes.at(-1)).toMatchObject({ ordinal: 4, text: 'amber caza' });
    expect(changes.at(-1)).not.toHaveProperty('activation');
    edit(5, 1, 10);
    edit(5, 3, 10);
    edit(2, 2, 10);
    edit(6, 2, 10);
    speech(3, 3, 'older');
    speech(7, 2, 'no newer');
    speech(8, 1, 'older revision');
    expect([changes.length, shown()]).toEqual([accepted + 1, 'amber caza']);
    edit(5, 2, 10);
    expect(changes.at(-1)).toEqual({ ...corrected, ordinal: 5 });
  });

  test(`${route} text with a broken tag or of another recording changes nothing, and deltas never mix with it`, async () => {
    const { changes, capture, speech, edit, live, regular, shown } = await drafted(route);
    const words = route === 'live' ? live : regular;
    speech(1, 1, 'amber caza');
    const accepted = changes.length;
    for (const more of [{ dictationId: 'b' }, { sessionId: 'other' }, { sessionId: undefined }, { jobSequence: 6 },
      { jobSequence: undefined }, { changedWords: undefined }]) {
      speech(4, 2, 'stale', more);
      edit(2, 1, 10, 'stale', more);
    }
    for (const draft of [null, undefined, 1, {}, { revision: -1 }, { revision: 1.5 }, { revision: '2' }, { revision: 2, activation: null },
      { revision: 1, activation: 0 }, { revision: 1, activation: 1.5 }]) {
      words(4, 'broken', { draft });
      words(2, 'broken', { draft });
    }
    words(4, 'a delta');
    expect([changes.length, shown()]).toEqual([accepted, 'amber caza']);
    capture('recording', { intentId: 'b', sessionId: 'other' });
    edit(2, 1, 10);
    expect(shown()).toBe('amber caza');
    capture('recording');
    edit(2, 1, 10);
    expect(shown()).toBe('amber casa');
  });

  test(`the end of an activation gives the ${route} speech back and refuses every edit it made`, async () => {
    const { state, changes, speech, edit, shown } = await drafted(route);
    speech(1, 1, 'amber caza');
    edit(2, 1, 10);
    state.correctionEnded(9);
    expect(shown()).toBe('amber casa');
    state.correctionEnded(10);
    // This is what a listener that comes later is told.
    expect(state.getProjection()).toEqual({ dictationId: 'a', ordinal: 3, text: 'amber caza', changedWords: [], eligible: true, phase: 'active' });
    const restored = changes.length;
    state.correctionEnded(10);
    edit(2, 1, 11);
    speech(4, 2, 'amber caza');
    edit(5, 2, 10);
    expect([changes.length, shown()]).toEqual([restored + 1, 'amber caza']);

    // The end can overtake an edit, also one of a later recording. A newer activation stays on.
    state.correctionEnded(12);
    state.correctionEnded(3);
    edit(5, 2, 12);
    expect(shown()).toBe('amber caza');
    edit(5, 2, 13);
    expect([shown(), state.getProjection()?.activation]).toEqual(['amber casa', 13]);
  });

  test(`no ${route} text comes after the stop, and the end of an activation takes its edit away`, async () => {
    for (const stop of ['key', 'stopping', 'idle']) {
      const { state, changes, capture, speech, edit, shown } = await drafted(route);
      speech(1, 1, 'amber caza');
      edit(2, 1, 10);
      if (stop === 'key') state.stop();
      else capture(stop, { outcome: 'artifact_created' });
      const stopped = changes.length;
      speech(4, 2, 'late');
      edit(5, 2, 11, 'late');
      expect([stop, changes.length, shown()]).toEqual([stop, stopped, 'amber casa']);
      state.correctionEnded(10);
      expect([stop, shown(), state.getProjection()?.activation]).toEqual([stop, '', undefined]);
      // The next recording begins without a base, and with everything that has ended.
      state.begin('b');
      capture('recording', { intentId: 'b', sessionId: 't' });
      const next = { dictationId: 'b', sessionId: 't' };
      edit(2, 1, 11, 'early', next);
      expect(shown()).toBe('');
    }
  });

  test(`nothing of the ${route} drafts comes back after the dictation ended, fell back or started over`, async () => {
    for (const end of ['completed', 'failed', 'canceled', 'fallback_pending', 'fallback_running', 'clear', 'dispose']) {
      const { state, changes, job, speech, edit } = await drafted(route);
      speech(1, 1, 'amber caza');
      edit(2, 1, 10);
      if (end === 'clear') state.clear('a');
      else if (end === 'dispose') state.dispose();
      else job(end);
      expect([end, state.getProjection()?.activation]).toEqual([end, undefined]);
      const ended = changes.length;
      speech(4, 2, 'late');
      edit(5, 2, 10);
      edit(2, 1, 11);
      state.correctionEnded(10);
      expect([end, changes.length]).toEqual([end, ended]);
    }
    const { changes, job, speech, edit, shown } = await drafted(route);
    speech(10, 4, 'amber caza');
    edit(11, 4, 10);
    job('transcribing', { jobSequence: 8 });
    expect(changes.at(-1)).toEqual({ dictationId: 'a', ordinal: -1, text: '', eligible: true, phase: 'active' });
    speech(13, 5, 'of the first job');
    edit(11, 4, 10);
    expect(shown()).toBe('');
    speech(1, 1, 'amber', { jobSequence: 8 });
    edit(2, 1, 10, 'Amber', { jobSequence: 8 });
    expect(shown()).toBe('Amber');
  });
}

for (const route of ['live', 'regular'] as const) {
  test(`another capture of the same dictation starts without the ${route} drafts of the first, whose late events change nothing`, async () => {
    for (const released of [false, true]) {
      const { state, changes, heard, capture, job, regular, speech, edit, shown } = await drafted(route);
      speech(1, 1, 'amber caza');
      edit(2, 1, 10);
      if (released) { state.stop(); capture('stopping'); }
      heard.length = 0;
      capture('recording', { sessionId: 't' });
      expect(changes.at(-1)).toEqual({ dictationId: 'a', ordinal: -1, text: '', eligible: false, phase: 'active' });
      const replaced = changes.length;
      const late = () => {
        speech(20, 20, 'late');
        edit(2, 1, 11, 'late');
        regular(21, '', { changedWords: undefined, status: 'gap' });
        regular(22, 'a late delta', { changedWords: undefined });
        job('transcribing', { jobSequence: 9 });
        for (const end of ['fallback_pending', 'failed', 'canceled', 'completed']) job(end);
        capture('recording', { outcome: 'segment_closed' });
        capture('stopping');
        capture('idle', { error: 'device_unavailable' });
        capture('idle', { outcome: 'artifact_created' });
        // A stop that names a session nobody has heard of, or another dictation, ends neither.
        capture('stopping', { sessionId: 'unknown' });
        capture('idle', { intentId: 'b', sessionId: 'other', error: 'device_unavailable' });
        state.correctionEnded(9);
      };
      late();
      const next = { sessionId: 't', jobSequence: 8 };
      speech(1, 1, 'before its job', next);
      expect([changes.length, shown()]).toEqual([replaced, '']);

      job('transcribing', next);
      speech(1, 1, 'cobalt caza', next);
      // The piece that closed belongs to the first capture.
      expect(changes.at(-1)).toMatchObject({ ordinal: 1, text: 'cobalt caza', eligible: route === 'live' });
      const accepted = changes.length;
      late();
      edit(2, 1, 11, 'of the first job', { sessionId: 't' });
      expect(changes).toHaveLength(accepted);
      edit(2, 1, 11, 'cobalt casa', next);
      expect(changes.at(-1)).toMatchObject({ ordinal: 2, text: 'cobalt casa', activation: 11 });
      capture('stopping', { sessionId: 't' });
      speech(4, 2, 'after its stop', next);
      expect(shown()).toBe('cobalt casa');
      // The runtime would end the dictation for the first capture. It still hears of every other one.
      const others = [['stopping', 'unknown'], ['idle', 'other']];
      expect(heard).toEqual([['recording', 't'], ...others, ...others, ['stopping', 't']]);
      capture('idle', { sessionId: 't', error: 'device_unavailable' });
      expect([heard.at(-1), shown()]).toEqual([['idle', 't'], '']);
    }
  });

  test(`a ${route} base takes no text of the other route`, async () => {
    const { changes, speech, edit, live, regular, shown } = await drafted(route);
    const other = route === 'live' ? regular : live;
    speech(1, 1, 'amber caza');
    const accepted = changes.length;
    other(2, 'other edit', { draft: { revision: 1, activation: 10 } });
    other(4, 'other speech', { draft: { revision: 2 } });
    other(5, 'other edit', { draft: { revision: 2, activation: 10 } });
    expect([changes.length, shown()]).toEqual([accepted, 'amber caza']);
    edit(2, 1, 10);
    expect(shown()).toBe('amber casa');
  });
}

test('live words without drafts also go with the capture that a later one replaced', async () => {
  const { changes, heard, capture, job, live, shown } = await recording();
  live(5, 'amber kettle');
  capture('recording', { sessionId: 't' });
  expect(changes.at(-1)).toMatchObject({ ordinal: -1, text: '' });
  live(6, 'late');
  job('transcribing', { sessionId: 't', jobSequence: 8 });
  live(0, 'cobalt', { sessionId: 't', jobSequence: 8 });
  capture('idle', { error: 'device_unavailable' });
  expect([shown(), heard.at(-1)]).toEqual(['cobalt', ['recording', 't']]);
});

test('notices show at once beside drafts, and only a finished piece of the same capture makes Regular drafts eligible', async () => {
  for (const status of ['retrying', 'gap', 'recovered']) {
    const { changes, capture, job, regular } = await recording();
    const notice = (ordinal: number, more: object = {}) => regular(ordinal, '', { changedWords: undefined, status, ...more });
    const speech = (ordinal: number, revision: number, more: object = {}) => regular(ordinal, 'amber caza', { draft: { revision }, ...more });
    notice(9);
    expect(changes.at(-1)).toMatchObject({ status, statusOrdinal: 9 });
    speech(1, 1);
    expect(changes.at(-1)).toMatchObject({ text: 'amber caza', eligible: false });
    notice(10);
    expect(changes.at(-1)).toMatchObject({ text: 'amber caza', eligible: false, status, statusOrdinal: 10 });
    regular(2, 'amber casa', { draft: { revision: 1, activation: 10 } });
    expect(changes.at(-1)).toMatchObject({ text: 'amber casa', eligible: false });

    // A later job of the same capture has not finished a piece either.
    notice(11);
    job('transcribing', { jobSequence: 8 });
    expect(changes.at(-1)).toMatchObject({ ordinal: -1, eligible: false });
    notice(3, { jobSequence: 8 });
    expect(changes.at(-1)).toMatchObject({ status, statusOrdinal: 3 });
    speech(1, 1, { jobSequence: 8 });
    expect(changes.at(-1)).toMatchObject({ text: 'amber caza', eligible: false });
    notice(4, { jobSequence: 8 });
    capture('recording', { outcome: 'segment_closed' });
    // The notice has had its time, so the text comes up without it.
    expect(changes.at(-1)).toMatchObject({ text: 'amber caza', eligible: true });
    expect(changes.at(-1)).toMatchObject({ status: undefined, statusOrdinal: undefined });
    notice(5, { jobSequence: 8 });
    expect(changes.at(-1)).toMatchObject({ text: 'amber caza', eligible: true, status, statusOrdinal: 5 });
  }
});

test('the text before a segment closes stays unseen, its notices run beside it, and an edit takes no offsets of older speech', async () => {
  const { changes, state, capture, regular } = await recording();
  const words = (ordinal: number, revision: number, text: string, more: object = {}) =>
    regular(ordinal, text, { draft: { revision }, canCorrect: true, ...more });
  words(1, 1, 'amber caza');
  expect(changes.at(-1)).toMatchObject({ ordinal: 1, eligible: false });
  words(2, 1, 'amber casa', { draft: { revision: 1, activation: 10 } });
  expect(changes.at(-1)).toMatchObject({ ordinal: 2, eligible: false, activation: 10 });
  capture('recording', { outcome: 'segment_closed' });
  expect(changes.at(-1)).toMatchObject({ text: 'amber casa', eligible: true, activation: 10 });

  regular(9, '', { changedWords: undefined, status: 'retrying' });
  expect(changes.at(-1)).toMatchObject({ ordinal: 2, text: 'amber casa', activation: 10, status: 'retrying', statusOrdinal: 9 });
  state.correctionEnded(10);
  expect(changes.at(-1)).toEqual({ dictationId: 'a', ordinal: 3, text: 'amber caza', changedWords: [], canCorrect: true, eligible: true, phase: 'active' });

  // The offsets are those of the speech at 1, and the overlay shows the text at 3.
  const corrections = (baseOrdinal: number) => ({ tailStart: 0, baseOrdinal, edits: [{ start: 0, end: 5, fromStart: 0, fromEnd: 5 }] });
  words(4, 2, 'Ember caza', { corrections: corrections(1), changedWords: [{ start: 0, end: 5 }] });
  expect(changes.at(-1)).toEqual({ dictationId: 'a', ordinal: 4, text: 'Ember caza', changedWords: [{ start: 0, end: 5 }], canCorrect: true, eligible: true, phase: 'active' });
  words(7, 3, 'Amber caza', { corrections: corrections(4) });
  expect(changes.at(-1)).toMatchObject({ ordinal: 7, corrections: corrections(4) });
});

// Keep: the finished text takes the preview over only from its own dictation. The words of an older job, of a canceled one or
// of a model that is gone must not come up over newer speech.
test('the finished text claims the preview of its own session, job and activation only', async () => {
  const own = { intentId: 'a', sessionId: 's' };
  const claim = async (change: (h: Awaited<ReturnType<typeof recording>>) => void = () => {}, proof = own, job = 7, activation = 11) => {
    const h = await recording();
    h.regular(1, 'amber caza');
    h.capture('stopping');
    h.job('completed');
    change(h);
    const before = h.changes.length;
    const claimed = h.state.claimPreview(proof, job, activation);
    // The claim itself changes nothing on screen.
    expect(h.changes).toHaveLength(before);
    return claimed;
  };
  expect(await claim()).toBeTrue();
  expect(await claim(h => h.state.correctionEnded(10))).toBeTrue();
  for (const [name, claimed] of Object.entries({
    dictation: claim(undefined, { ...own, intentId: 'b' }),
    session: claim(undefined, { ...own, sessionId: 't' }),
    'older job': claim(undefined, own, 6),
    'newer job': claim(undefined, own, 8),
    activation: claim(h => h.state.correctionEnded(11)),
    canceled: claim(h => h.state.clear('a')),
    'newer dictation': claim(h => h.state.begin('b')),
    'other capture': claim(h => h.capture('recording', { sessionId: 't' })),
    disposed: claim(h => { h.state.begin('b'); h.state.dispose(); })
  })) expect([name, await claimed]).toEqual([name, false]);
});

test('a retry claims the preview with its own job, and another capture takes the finished text away', async () => {
  const { state, job, capture, changes, regular } = await recording();
  regular(1, 'amber caza');
  capture('stopping');
  job('failed');
  job('transcribing', { jobSequence: 8 });
  job('completed', { jobSequence: 8 });
  expect(state.claimPreview({ intentId: 'a', sessionId: 's' }, 7, 11)).toBeFalse();
  const claimed = state.claimPreview({ intentId: 'a', sessionId: 's' }, 8, 11);
  capture('recording', { sessionId: 't' });
  expect(claimed).toBeTrue();
  expect(changes.at(-1)).toMatchObject({ dictationId: 'a', phase: 'cleared' });
  expect(state.claimPreview({ intentId: 'a', sessionId: 's' }, 8, 11)).toBeFalse();
});

// Keep: the failure before the retry has cleared the preview already. The finished text of the retry comes up all the same, so
// its cancellation has to reach the overlay as well, once.
test('a canceled retry takes its finished text away, also from a preview that its failure had cleared', async () => {
  for (const claims of [true, false]) {
    const { state, job, capture, changes, regular } = await recording();
    regular(1, 'amber caza');
    capture('stopping');
    job('failed');
    job('transcribing', { jobSequence: 8 });
    job('completed', { jobSequence: 8 });
    if (claims) expect(state.claimPreview({ intentId: 'a', sessionId: 's' }, 8, 11)).toBeTrue();
    // The runtime settles the job itself too, which is no withdrawal.
    state.clear('a', 'completed');
    const before = changes.length;
    state.clear('b');
    expect(changes).toHaveLength(before);
    state.clear('a');
    state.clear('a');
    expect(changes.slice(before)).toEqual(claims ? [expect.objectContaining({ dictationId: 'a', text: '', phase: 'cleared' })] : []);
    expect(state.claimPreview({ intentId: 'a', sessionId: 's' }, 8, 11)).toBeFalse();
  }
});
