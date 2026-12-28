import { expect, test } from 'bun:test';
import type { EchoRuntimeEvent, PartialTranscriptProjection } from '../src/lib/core/types';
import { emptyPreview, previewContentOffset, reduceOverlayPreview } from '../src/lib/ui/overlay/overlay-preview';
import * as previewTiming from '../src/lib/ui/overlay/overlay-preview';

function partial(overrides: Partial<PartialTranscriptProjection> = {}): EchoRuntimeEvent {
  return {
    type: 'partial_transcript_changed',
    projection: { dictationId: 'a', ordinal: 0, text: 'words', eligible: true, phase: 'active', ...overrides }
  };
}

function completed(dictationId?: string): EchoRuntimeEvent {
  return { type: 'transcript_completed', dictationId, transcript: {} as never };
}

test.each(['', '   '])('empty eligible text %j keeps the pill hidden', (text) => {
  expect(reduceOverlayPreview(emptyPreview, partial({ text })).text).toBe('');
});

test('release-tail text stays hidden until a segment closure makes the projection eligible', () => {
  const hidden = reduceOverlayPreview(emptyPreview, partial({ eligible: false }));
  expect(hidden.text).toBe('');
  const visible = reduceOverlayPreview(hidden, partial());
  expect(visible).toMatchObject({ dictationId: 'a', text: 'words', phase: 'visible' });
  expect(reduceOverlayPreview(visible, partial({ ordinal: 2, text: 'words arrive' })).text).toBe('words arrive');
});

test('native completion retains text until matching delivery starts a generation-guarded fade', () => {
  const visible = reduceOverlayPreview(emptyPreview, partial());
  const retained = reduceOverlayPreview(visible, partial({ text: '', phase: 'completed' }));
  expect(retained).toEqual(visible);
  expect(reduceOverlayPreview(retained, completed())).toEqual(visible);
  expect(reduceOverlayPreview(retained, completed('old'))).toEqual(visible);
  const fading = reduceOverlayPreview(retained, completed('a'));
  expect(fading).toMatchObject({ text: 'words', phase: 'fading' });
  const finish = { type: 'fade_finished' as const, dictationId: 'a', generation: fading.generation };
  expect(reduceOverlayPreview(fading, { ...finish, generation: fading.generation - 1 })).toEqual(fading);
  expect(reduceOverlayPreview(fading, finish).text).toBe('');
  const newer = reduceOverlayPreview(fading, partial({ dictationId: 'b', ordinal: -1, text: '', eligible: false }));
  expect(reduceOverlayPreview(newer, finish)).toEqual(newer);
  const newerVisible = reduceOverlayPreview(newer, partial({ dictationId: 'b', text: 'new words' }));
  expect(reduceOverlayPreview(newerVisible, completed('a'))).toEqual(newerVisible);
  expect(reduceOverlayPreview(newerVisible, partial({ ordinal: 2, text: 'late old words' }))).toEqual(newerVisible);
  expect(reduceOverlayPreview(newerVisible, partial({ phase: 'cleared', text: '' }))).toEqual(newerVisible);
});

test('chunks append stable words with character durations and separator intervals', () => {
  const first = reduceOverlayPreview(emptyPreview, partial({ text: 'first words' }), 1000);
  expect(first.words.map(({ text, chunkOrdinal, arrivedAt, revealDelayMs, revealDurationMs }) =>
    [text, chunkOrdinal, arrivedAt, revealDelayMs, revealDurationMs])).toEqual([
    ['first', 0, 1000, 0, 60], ['words', 0, 1000, 72, 60]
  ]);
  const second = reduceOverlayPreview(first, partial({ ordinal: 2, text: 'first words then more' }), 2000);
  expect(second.words.slice(0, 2)).toEqual(first.words);
  expect(second.words[0]).toBe(first.words[0]);
  expect(second.words.slice(2).map(({ chunkOrdinal, revealDelayMs }) => [chunkOrdinal, revealDelayMs]))
    .toEqual([[2, 0], [2, 60]]);
  expect(new Set(second.words.map(({ id }) => id)).size).toBe(4);
  expect(reduceOverlayPreview(second, partial({ ordinal: 0, text: 'first words' }), 3000)).toBe(second);
  expect(reduceOverlayPreview(second, partial({ ordinal: 2, text: second.text }), 3000)).toBe(second);
});

test.each(['a', '😀 a', 'x'.repeat(75), 'x'.repeat(76), Array(50).fill('word').join(' ')])(
  'chunk budget counts code points and spaces: %s', (text) => {
    const { words } = reduceOverlayPreview(emptyPreview, partial({ text }), 1000);
    const characters = Array.from(text).length;
    const interval = Math.min(12, 900 / characters);
    let cursor = 0;
    for (const word of words) {
      expect(word.revealDelayMs).toBeCloseTo(cursor);
      expect(word.revealDurationMs).toBeCloseTo(Array.from(word.text).length * interval);
      cursor += word.revealDurationMs + interval;
    }
    const last = words.at(-1)!;
    expect(last.revealDelayMs + last.revealDurationMs).toBeCloseTo(Math.min(12 * characters, 900));
  }
);

test('a chunk arriving during typing queues after the previous word ends', () => {
  const first = reduceOverlayPreview(emptyPreview, partial({ text: 'first words' }), 1000);
  const queued = reduceOverlayPreview(first, partial({ ordinal: 1, text: 'first words next' }), 1050);
  expect(queued.words[2]).toMatchObject({ arrivedAt: 1050, revealDelayMs: 82, revealDurationMs: 48 });
  expect(queued.words[0]).toBe(first.words[0]);
});

test('remounted words retain future, partial and completed wipe timing', () => {
  const { words } = reduceOverlayPreview(emptyPreview, partial({ text: 'first words' }), 1000);
  expect(previewTiming.previewWordDelay(words[1], 1050)).toBe(22);
  expect(previewTiming.previewWordDelay(words[0], 1030)).toBe(-30);
  expect(previewTiming.previewWordDelay(words[0], 1060)).toBeNull();
  expect(previewTiming.previewWordDelay(words[1], 1000, true)).toBeNull();
});

test('model updates preserve a mounted word animation delay while a fresh mount resumes the clock', () => {
  const { words } = reduceOverlayPreview(emptyPreview, partial({ text: 'first words' }), 1000);
  const initial = previewTiming.previewWordAnimation(words[1], 1050);
  expect(initial.delayMs).toBe(22);
  expect(previewTiming.previewWordAnimation(words[1], 1100, false, initial).delayMs).toBe(22);
  expect(previewTiming.previewWordAnimation(words[1], 1200, false, initial).delayMs).toBe(22);
  expect(previewTiming.previewWordAnimation(words[1], 1100).delayMs).toBe(-28);
  expect(previewTiming.previewWordAnimation(words[0], 1050, false, initial).delayMs).toBe(-50);
  expect(previewTiming.previewWordAnimation(words[1], 1050, true).delayMs).toBeNull();
});

test('caret interpolates the active word, holds across spaces, then fades for 300 ms', () => {
  const { words } = reduceOverlayPreview(emptyPreview, partial({ text: 'first words' }), 1000);
  const caret = previewTiming.previewCaretState;
  expect(caret(words, 999)).toBeNull();
  for (const [now, wordIndex, progress, opacity] of [
    [1000, 0, 0, 1], [1015, 0, 0.25, 1], [1030, 0, 0.5, 1],
    [1045, 0, 0.75, 1], [1066, 0, 1, 1], [1072, 1, 0, 1],
    [1132, 1, 1, 1], [1282, 1, 1, 0.5]
  ]) {
    expect(caret(words, now)).toEqual({ wordIndex, progress, opacity });
  }
  expect(caret(words, 1432)).toBeNull();
  expect(caret(words, 1500)).toBeNull();
  expect(caret(words, 1030, true)).toBeNull();
  expect(caret([], 1030)).toBeNull();
});

test('a new chunk restores the caret during its fade and clearing suppresses it', () => {
  const first = reduceOverlayPreview(emptyPreview, partial({ text: 'first' }), 1000);
  expect(previewTiming.previewCaretState(first.words, 1210)?.opacity).toBe(0.5);
  const next = reduceOverlayPreview(first, partial({ ordinal: 1, text: 'first next' }), 1210);
  expect(previewTiming.previewCaretState(next.words, 1210)).toEqual({ wordIndex: 1, progress: 0, opacity: 1 });
  const cleared = reduceOverlayPreview(next, partial({ phase: 'cleared', text: '' }));
  expect(previewTiming.previewCaretState(cleared.words, 1210)).toBeNull();
});

test.each(['visible', 'fading'] as const)('cancel or failure clears %s text and rejects late results', (phase) => {
  const visible = reduceOverlayPreview(emptyPreview, partial());
  const current = phase === 'fading' ? reduceOverlayPreview(visible, completed('a')) : visible;
  const cleared = reduceOverlayPreview(current, partial({ text: '', phase: 'cleared' }));
  expect(cleared.text).toBe('');
  expect(reduceOverlayPreview(cleared, partial())).toEqual(cleared);
  expect(reduceOverlayPreview(cleared, completed('a'))).toEqual(cleared);
});

test('28-word chunk at 350 ms keeps the revealed row visible instead of scrolling to hidden rows', () => {
  const preview = reduceOverlayPreview(emptyPreview, partial({
    text: Array.from({ length: 28 }, (_, i) => `word${i}`).join(' ')
  }), 1000);
  const rows = preview.words.map((word, i) => ({
    bottom: (Math.floor(i / 7) + 1) * 17.5,
    revealAt: word.arrivedAt + word.revealDelayMs
  }));
  expect(rows.filter((word) => word.revealAt > 1350)).toHaveLength(16);
  expect(previewContentOffset(rows, 35, 1000)).toBe(8.75);
  expect(previewContentOffset(rows, 35, rows[7].revealAt - 1)).toBe(8.75);
  expect(previewContentOffset(rows, 35, rows[7].revealAt)).toBe(0);
  expect(previewContentOffset(rows, 35, 1350)).toBe(0);
  expect(previewContentOffset(rows, 35, rows[14].revealAt)).toBe(-17.5);
  expect(previewContentOffset(rows, 35, 1900)).toBe(-35);
  expect(previewContentOffset(rows, 35, 1000, true)).toBe(-35);
});

test('short revealed content centres in the 36-pixel clip, including fractional row heights', () => {
  const rows = [
    { bottom: 17.55, revealAt: 1000 },
    { bottom: 35.1, revealAt: 2000 }
  ];
  expect(previewContentOffset(rows, 36, 1000)).toBeCloseTo(9.225);
  expect(previewContentOffset(rows, 36, 2000)).toBeCloseTo(0.45);
  expect(previewContentOffset(rows, 36, 1000, true)).toBeCloseTo(0.45);
});

test('empty or not-yet-revealed preview content has no offset', () => {
  expect(previewContentOffset([], 36, 1000)).toBe(0);
  expect(previewContentOffset([{ bottom: 17.55, revealAt: 2000 }], 36, 1000)).toBe(0);
});

test('third chunk starts on the bottom row and pushes older rows out only as words reveal', () => {
  const first = reduceOverlayPreview(emptyPreview, partial({ text: 'first row' }), 1000);
  const second = reduceOverlayPreview(first, partial({ ordinal: 1, text: 'first row second row' }), 2000);
  const third = reduceOverlayPreview(second, partial({ ordinal: 2, text: 'first row second row third row last row' }), 3000);
  const rows = third.words.map((word, i) => ({
    bottom: (Math.floor(i / 2) + 1) * 17.5,
    revealAt: word.arrivedAt + word.revealDelayMs
  }));
  expect(previewContentOffset(rows, 35, 3000)).toBe(-17.5);
  expect(previewContentOffset(rows, 35, 3119)).toBe(-17.5);
  expect(previewContentOffset(rows, 35, 3120)).toBe(-35);
  expect(previewContentOffset(rows, 35, 5000)).toBe(-35);
  expect(previewContentOffset(rows, 35, 3000, true)).toBe(-35);
});

test.each(['stopping', 'transcribing', 'inserting', 'idle', 'done', 'error'] as const)(
  '%s clears released preview words and caret immediately, once, and blocks late text', (state) => {
    const visible = reduceOverlayPreview(emptyPreview, partial(), 1000);
    const event = { type: 'state_changed', snapshot: { state } } as EchoRuntimeEvent;
    const cleared = reduceOverlayPreview(visible, event, 1010);
    expect(cleared).toMatchObject({ text: '', words: [], phase: 'hidden', cleared: true });
    expect(cleared.generation).toBe(visible.generation + 1);
    expect(previewTiming.previewCaretState(cleared.words, 1010)).toBeNull();
    expect(reduceOverlayPreview(cleared, event)).toBe(cleared);
    expect(reduceOverlayPreview(cleared, partial({ text: '', phase: 'cleared' }))).toBe(cleared);
    expect(reduceOverlayPreview(cleared, partial({ ordinal: 1, text: 'words after release' }))).toBe(cleared);
    expect(reduceOverlayPreview(cleared, completed('a'))).toBe(cleared);
    const next = reduceOverlayPreview(cleared, partial({ dictationId: 'b', ordinal: -1, text: '' }));
    expect(reduceOverlayPreview(next, partial({ dictationId: 'b', text: 'next hold' })).text).toBe('next hold');
  }
);

test('release before eligible words prevents a late tail from opening the pill', () => {
  const waiting = reduceOverlayPreview(emptyPreview, partial({ ordinal: -1, text: '', eligible: false }));
  const released = reduceOverlayPreview(waiting, { type: 'state_changed', snapshot: { state: 'stopping' } } as EchoRuntimeEvent);
  expect(reduceOverlayPreview(released, partial())).toBe(released);
});

// Keep: a caller-owned caret result survives every frame, and live preference settles mounted words.
test('caret reuses supplied output and reduced motion settles an already scheduled word', () => {
  const { words } = reduceOverlayPreview(emptyPreview, partial({ text: 'first words' }), 1000);
  const output = { wordIndex: -1, progress: 0, opacity: 0 };
  expect(previewTiming.previewCaretState(words, 1030, false, output)).toBe(output);
  expect(output).toEqual({ wordIndex: 0, progress: 0.5, opacity: 1 });
  expect(previewTiming.previewCaretState(words, 1282, false, output)).toBe(output);
  expect(output).toEqual({ wordIndex: 1, progress: 1, opacity: 0.5 });
  const animation = previewTiming.previewWordAnimation(words[1], 1050);
  const settled = previewTiming.previewWordAnimation(words[1], 1060, true, animation);
  expect(settled.delayMs).toBeNull();
  expect(previewTiming.previewWordAnimation(words[1], 1070, false, settled)).toBe(settled);
});

// Keep: live preference changes complete the current guarded fade, never a later dictation.
test('controller settles a pending preview fade when reduced motion changes live', async () => {
  const { createOverlayController, initialOverlayState } = await import('../src/lib/ui/overlay/overlay-controller');
  const state = initialOverlayState();
  state.snapshot.state = 'recording';
  let reduced = false;
  const controller = createOverlayController(state, {
    reducedMotion: () => reduced, refreshPreviewWindow() {}, clearTerminalStateTimer() {}, showTerminalStateTemporarily() {}
  });
  try {
    controller.handleRuntimeEvent(partial());
    controller.handleRuntimeEvent(completed('a'));
    expect(state.preview.phase).toBe('fading');
    reduced = true; controller.motionChanged();
    expect(state.preview).toMatchObject({ phase: 'hidden', text: '', words: [] });
    controller.handleRuntimeEvent(partial({ dictationId: 'b', ordinal: -1, text: '', eligible: false }));
    controller.handleRuntimeEvent(partial({ dictationId: 'b', text: 'new words' }));
    controller.motionChanged();
    expect(state.preview.text).toBe('new words');
    controller.dispose();
    controller.handleRuntimeEvent(completed('b'));
    expect(state.preview.text).toBe('new words');
  } finally { controller.dispose(); }
});

// Keep: a queued stale fade cannot drop ownership of a newer timer during disposal.
test('stale preview timers cannot orphan a newer fade timer', async () => {
  const { createOverlayController, initialOverlayState } = await import('../src/lib/ui/overlay/overlay-controller');
  const state = initialOverlayState();
  state.snapshot.state = 'recording';
  const nativeSchedule = globalThis.setTimeout, nativeCancel = globalThis.clearTimeout;
  let id = 0;
  const timers = new Map<number, () => void>();
  (globalThis as any).setTimeout = (fn: () => void) => { timers.set(++id, fn); return id; };
  (globalThis as any).clearTimeout = (key: number) => timers.delete(key);
  const controller = createOverlayController(state, {
    reducedMotion: false, refreshPreviewWindow() {}, clearTerminalStateTimer() {}, showTerminalStateTemporarily() {}
  });
  try {
    controller.handleRuntimeEvent(partial()); controller.handleRuntimeEvent(completed('a'));
    const stale = [...timers.values()][0];
    controller.handleRuntimeEvent(partial({ dictationId: 'b', ordinal: -1, text: '', eligible: false }));
    controller.handleRuntimeEvent(partial({ dictationId: 'b', text: 'new words' }));
    controller.handleRuntimeEvent(completed('b'));
    expect(timers.size).toBe(1);
    stale(); expect(state.preview.text).toBe('new words');
    controller.dispose(); expect(timers.size).toBe(0);
  } finally {
    controller.dispose(); globalThis.setTimeout = nativeSchedule; globalThis.clearTimeout = nativeCancel;
  }
});

test('revisions retain stable islands, caret timing and expiry through a duplicate and withdrawal', () => {
  const initial = reduceOverlayPreview(emptyPreview, partial({ text: 'one two three four five', changedWords: [] }), 100);
  const revised = reduceOverlayPreview(initial, partial({
    ordinal: 1, text: 'one Two three Four five', changedWords: [{ start: 4, end: 7 }, { start: 14, end: 18 }]
  }), 170);
  expect(revised.words.map(w => w.text)).toEqual(['one', 'Two', 'three', 'Four', 'five']);
  for (const i of [0, 2, 4]) expect(revised.words[i]).toBe(initial.words[i]);
  expect(revised.words.filter(w => w.emphasisUntil).map(w => w.text)).toEqual(['Two', 'Four']);
  expect(previewTiming.previewCaretState(revised.words, 170)).toEqual(previewTiming.previewCaretState(initial.words, 170));
  const duplicate = reduceOverlayPreview(revised, partial({ ordinal: 2, text: revised.text, changedWords: [] }), 200);
  expect(duplicate.ordinal).toBe(2);
  expect(duplicate.words).toBe(revised.words);
  const withdrawn = reduceOverlayPreview(duplicate, partial({ ordinal: 3, text: 'one  two three five ', changedWords: [] }), 3000);
  expect(withdrawn.text).toBe('one  two three five ');
  expect(withdrawn.words.map(w => w.text)).toEqual(['one', 'two', 'three', 'five']);
  expect(withdrawn.words[3].id).toBe(initial.words[4].id);
  expect(withdrawn.words.some(w => w.emphasisUntil)).toBe(false);
  expect(previewTiming.previewCaretState(withdrawn.words, 3000)).toBeNull();
});

test('a longer phrase supersedes the short match and only emphasizes changed words', () => {
  const short = reduceOverlayPreview(emptyPreview, partial({ text: '🎧 E', changedWords: [{ start: 3, end: 4 }] }), 0);
  const phrase = reduceOverlayPreview(short, partial({ ordinal: 1, text: '🎧 Echo studio', changedWords: [{ start: 3, end: 7 }] }), 1000);
  expect(phrase.words.map(w => w.text)).toEqual(['🎧', 'Echo', 'studio']);
  expect(phrase.words.filter(w => w.emphasisUntil).map(w => w.text)).toEqual(['Echo']);
  expect(phrase.words[0]).toBe(short.words[0]);
  expect(phrase.words[2].revealDurationMs).toBe(72);
  const next = reduceOverlayPreview(phrase, partial({ ordinal: 2, text: '🎧 Echo studio now', changedWords: [{ start: 3, end: 7 }] }), 1400);
  expect(next.words[1]).toBe(phrase.words[1]);
});

test('expanding a settled replacement into several changed words leaves the caret asleep', () => {
  const first = reduceOverlayPreview(emptyPreview, partial({ text: 'go short', changedWords: [{ start: 3, end: 8 }] }), 100);
  const revised = reduceOverlayPreview(first, partial({
    ordinal: 1, text: 'go Echo Studio', changedWords: [{ start: 3, end: 7 }, { start: 8, end: 14 }]
  }), 1000);
  expect(revised.words.filter(w => w.emphasisUntil).map(w => w.text)).toEqual(['Echo', 'Studio']);
  expect(previewTiming.previewCaretState(revised.words, 1000)).toBeNull();
});

test('a correction borrows the future or elapsed part of the source wipe and glows only at reveal', () => {
  const first = reduceOverlayPreview(emptyPreview, partial({
    text: 'We should leave by the end of the light', changedWords: [], corrections: { tailStart: 0, edits: [] }
  }), 0);
  const correction = partial({
    ordinal: 1, text: 'We should leave by the end of the night', changedWords: [],
    corrections: { tailStart: 0, baseOrdinal: 0, edits: [{ fromStart: 34, fromEnd: 39, start: 34, end: 39 }] }
  });
  const queued = reduceOverlayPreview(first, correction, 165);
  const night = queued.words.at(-1)!;
  expect(night.emphasisUntil).toBe(408 + previewTiming.EMPHASIS_MS);
  expect(previewTiming.previewWordDelay(night, 165)).toBe(243);
  expect(previewTiming.previewWordDelay(night, 438)).toBe(-30);
  expect(previewTiming.previewWordDelay(night, 468)).toBeNull();
  for (const now of [165, 407, 408, 438, 468, 768]) {
    expect(previewTiming.previewCaretState(queued.words, now)).toEqual(previewTiming.previewCaretState(first.words, now));
  }
  const partialWipe = reduceOverlayPreview(first, correction, 438, new Set());
  expect(previewTiming.previewWordDelay(partialWipe.words.at(-1)!, 438)).toBe(-30);
  const measured = reduceOverlayPreview(first, correction, 165, new Set());
  const released = reduceOverlayPreview(measured, partial({ phase: 'completed' }), 180, new Set([first.words[0].id]));
  expect(released.words.at(-1)).toMatchObject({ concealed: true, awaitingGlow: false });
  expect(reduceOverlayPreview(released, { type: 'preview_tick' }, 500).words.at(-1)?.concealed).toBeTrue();
});

test('adjacent edits share only their own source spans, including a contraction and a true append', () => {
  const first = reduceOverlayPreview(emptyPreview, partial({ text: 'go north by bus', changedWords: [] }), 0);
  const next = reduceOverlayPreview(first, partial({
    ordinal: 1, text: 'go  up hill\tbusway now ', corrections: { tailStart: 0, baseOrdinal: 0, edits: [
      { fromStart: 3, fromEnd: 8, start: 4, end: 11 },
      { fromStart: 9, fromEnd: 15, start: 12, end: 18 }
    ] }
  }), 10);
  expect(next.words.map(w => w.separator! + w.text + w.trailing!).join('')).toBe(next.text);
  const [, up, hill, busway, now] = next.words;
  const start = (w: typeof up) => w.arrivedAt + w.revealDelayMs;
  expect(start(up)).toBe(36);
  expect(start(hill)).toBeGreaterThan(start(up));
  expect(start(hill)).toBeGreaterThanOrEqual(start(up) + up.revealDurationMs);
  expect(start(hill) + hill.revealDurationMs).toBe(96);
  expect(start(busway)).toBe(108);
  expect(start(busway) + busway.revealDurationMs).toBe(180);
  expect(start(now)).toBe(180);
  expect(now.revealDurationMs).toBe(36);
  expect(previewTiming.previewWordDelay(busway, 10)).toBe(98);
});

test.each([false, true])('an inserted word fits between stable anchors, gapless=%s', gapless => {
  const initial = reduceOverlayPreview(emptyPreview, partial({ text: gapless ? 'go' : 'go home', changedWords: [] }), 0);
  const first = gapless ? reduceOverlayPreview(initial, partial({ ordinal: 1, text: 'go home', changedWords: [] }), 5) : initial;
  const next = reduceOverlayPreview(first, partial({ ordinal: 2, text: 'go right home',
    corrections: { tailStart: 0, baseOrdinal: first.ordinal, edits: [{ start: 3, end: 8 }] }
  }), 10);
  expect(next.words[0]).toBe(first.words[0]);
  expect(next.words[2]).toBe(first.words[1]);
  expect(previewTiming.previewWordDelay(next.words[1], 10)).toBe(14);
  expect(next.words[1].revealDurationMs).toBe(gapless ? 0 : 12);
  expect(previewTiming.previewWordDelay(next.words[1], gapless ? 24 : 36)).toBeNull();
  expect(previewTiming.previewCaretState(next.words, 24)?.progress).toBe(0);
});

test('a strike never exposes a queued source and a superseding deletion cancels only its pending target', () => {
  const first = reduceOverlayPreview(emptyPreview, partial({ text: 'one two three four', changedWords: [] }), 0);
  const seen = new Set([first.words[0].id]);
  const red = reduceOverlayPreview(first, partial({ ordinal: 1, text: 'One Two three four',
    corrections: { baseOrdinal: 0, tailStart: 0, edits: [
      { fromStart: 0, fromEnd: 3, start: 0, end: 3 }, { fromStart: 4, fromEnd: 7, start: 4, end: 7 }
    ] }
  }), 40, seen);
  expect(red.words[0].outgoing).toBeTrue();
  expect(red.words[1].concealed).toBeTrue();
  expect(previewTiming.previewCaretState(red.words, 60)?.wordIndex).toBe(0);
  const released = reduceOverlayPreview(red, partial({ phase: 'completed' }), 65, seen);
  const frozen = reduceOverlayPreview(released, { type: 'preview_tick' }, 140);
  expect(frozen.words.filter(w => !w.concealed).map(w => w.text)).toEqual(['One']);
  expect(frozen.words[1].awaitingGlow).toBeFalse();
  const updated = reduceOverlayPreview(red, partial({ ordinal: 2, text: 'One three four',
    corrections: { baseOrdinal: 1, tailStart: 0, edits: [{ fromStart: 4, fromEnd: 7, start: 4, end: 4 }] }
  }), 65, seen);
  expect(previewTiming.nextPreviewDeadline(updated)).toBe(140);
  expect(updated.words[0].outgoing).toBeTrue();
  expect(updated.words[1].concealed).toBeTrue();
  const swapped = reduceOverlayPreview(updated, { type: 'preview_tick' }, 140);
  expect(swapped.words.map(w => w.text)).toEqual(['One', 'three', 'four']);
  expect(swapped.words.filter(w => w.awaitingGlow).map(w => w.text)).toEqual(['One']);
  expect(swapped.words.slice(1)).toEqual(first.words.slice(2));
});

test('a verified correction holds only visible outgoing words, swaps once and fades after the incoming glow', () => {
  const first = reduceOverlayPreview(emptyPreview, partial({ text: 'please open git hub now', changedWords: [] }), 0);
  const seen = new Set(first.words.map(w => w.id));
  const release = { type: 'state_changed', snapshot: { state: 'stopping' } } as EchoRuntimeEvent;
  const waiting = reduceOverlayPreview(first, release, 900, seen);
  expect(waiting.phase).toBe('visible');
  const corrected = reduceOverlayPreview(waiting, {
    type: 'transcript_completed', dictationId: 'a', transcript: { text: 'please open GitHub now' } as never,
    corrections: { baseOrdinal: 0, tailStart: 0, edits: [{ start: 12, end: 18, fromStart: 12, fromEnd: 19 }] }
  }, 1000, seen);
  const tick = (state: typeof first, now: number) => reduceOverlayPreview(state, { type: 'preview_tick' }, now, seen);
  for (const time of [1000, 1099]) {
    expect(tick(corrected, time).words.filter(w => w.outgoing).map(w => w.text)).toEqual(['git', 'hub']);
  }
  const swapped = tick(corrected, 1100);
  expect(swapped.words.map(w => w.text)).toEqual(['please', 'open', 'GitHub', 'now']);
  expect(swapped.words[0]).toBe(first.words[0]);
  expect(swapped.words[3]).toBe(first.words[4]);
  seen.add(swapped.words[2].id);
  const glowing = reduceOverlayPreview(swapped, { type: 'preview_measured' }, 1100, seen);
  expect(glowing.words[2].emphasisUntil).toBe(1420);
  expect(tick(glowing, 1419).phase).toBe('visible');
  const fading = tick(glowing, 1420);
  expect(fading.phase).toBe('fading');
  expect(tick(fading, 1620).phase).toBe('hidden');
});

test('release expires once, ignores late projections, and a new capture owns the shell immediately', () => {
  const first = reduceOverlayPreview(emptyPreview, partial({ text: 'already here', canCorrect: true }), 0);
  const seen = new Set(first.words.map(w => w.id));
  const stop = (state: typeof first, now: number) => reduceOverlayPreview(state,
    { type: 'state_changed', snapshot: { state: 'transcribing' } } as EchoRuntimeEvent, now, seen);
  const held = stop(first, 500);
  expect(stop(held, 2499).phase).toBe('visible');
  expect(reduceOverlayPreview(held, partial({ text: 'late tail', ordinal: 1 }), 900, seen)).toBe(held);
  const expired = stop(held, 2500);
  expect(expired.phase).toBe('fading');
  expect(reduceOverlayPreview(expired, completed('a'), 2501, seen)).toBe(expired);
  const next = reduceOverlayPreview(held, partial({ dictationId: 'b', text: '', ordinal: -1 }), 700, seen);
  expect(next.phase).toBe('hidden');
  expect(reduceOverlayPreview(next, completed('a'), 750, seen)).toBe(next);
  expect(stop({ ...first, canCorrect: false }, 500).phase).toBe('hidden');
});

test('duplicate anchors, Unicode, malformed ranges and superseding edits do not transfer red to another word', () => {
  const initial = reduceOverlayPreview(emptyPreview, partial({ text: '🎧 go go now', changedWords: [] }), 0);
  const seen = new Set(initial.words.map(w => w.id));
  const edit = (fromStart: number, fromEnd: number, baseOrdinal = 0) => reduceOverlayPreview(initial, partial({
    ordinal: 1, text: '🎧 go GO now', changedWords: [],
    corrections: { tailStart: 0, baseOrdinal, edits: [{ fromStart, fromEnd, start: 6, end: 8 }] }
  }), 500, seen);
  const revision = edit(6, 8);
  expect(revision.words.filter(w => w.outgoing).map(w => w.id)).toEqual([initial.words[2].id]);
  for (const state of [edit(1, 2), edit(6, 80), edit(6, 8, 1), edit(3, 5)]) {
    expect(state.words.some(w => w.outgoing || w.awaitingGlow || w.emphasisUntil)).toBe(false);
  }
  const newer = reduceOverlayPreview(revision, partial({ ordinal: 2, text: '🎧 go gone now', changedWords: [] }), 530, seen);
  expect(reduceOverlayPreview(newer, { type: 'preview_tick' }, 700, seen).words[2].text).toBe('gone');
  const removed = reduceOverlayPreview(initial, partial({ ordinal: 1, text: '🎧 go now', changedWords: [],
    corrections: { tailStart: 0, baseOrdinal: 0, edits: [{ start: 3, end: 3, fromStart: 3, fromEnd: 5 }] }
  }), 500, seen);
  const settled = reduceOverlayPreview(removed, { type: 'preview_tick' }, 600, seen);
  expect(settled.words[1].id).toBe(initial.words[2].id);
  expect(settled.words.every(w => !w.emphasisUntil && !w.awaitingGlow)).toBe(true);
});

test('first-seen and insertion-only edits start blue on visible reveal, with no replay after suppression', () => {
  const seen = new Set<string>();
  const initial = reduceOverlayPreview(emptyPreview, partial({
    text: 'start GitHub', changedWords: [{ start: 6, end: 12 }]
  }), 0, seen);
  seen.add(initial.words[0].id);
  const measured = { type: 'preview_measured' } as const;
  const queued = reduceOverlayPreview(initial, measured, 20, seen);
  expect(queued.words[1].emphasisUntil).toBeUndefined();
  seen.add(queued.words[1].id);
  const visible = reduceOverlayPreview(queued, measured, 240, seen);
  expect(visible.words[1].emphasisUntil).toBe(560);
  const inserted = reduceOverlayPreview(visible, partial({ ordinal: 1, text: 'start with GitHub', changedWords: [],
    corrections: { baseOrdinal: 0, tailStart: 0, edits: [{ start: 6, end: 10 }] }
  }), 300, seen);
  expect(inserted.words[2].id).toBe(initial.words[1].id);
  expect(inserted.words[2].emphasisUntil).toBe(560);
  expect(inserted.words.some(w => w.outgoing)).toBe(false);
  seen.add(inserted.words[1].id);
  const glowing = reduceOverlayPreview(inserted, measured, 310, seen);
  expect(glowing.words[1].emphasisUntil).toBe(630);
  const hidden = reduceOverlayPreview(glowing, { type: 'preview_suppressed' }, 350, seen);
  const resumed = reduceOverlayPreview(hidden, measured, 370, seen);
  expect(resumed.words.every(w => !w.emphasisUntil && !w.awaitingGlow)).toBe(true);
});

test('only clipped-in words glow, frozen speech never advances and cancelling during red seals the intent', () => {
  const initial = reduceOverlayPreview(emptyPreview, partial({ text: 'one two three four', changedWords: [] }), 0);
  const seen = new Set([initial.words[1].id]);
  const held = reduceOverlayPreview(initial, { type: 'state_changed', snapshot: { state: 'stopping' } } as EchoRuntimeEvent, 50, seen);
  expect(held.words[2].concealed).toBe(true);
  expect(held.words[3].concealed).toBe(true);
  const final: EchoRuntimeEvent = {
    type: 'transcript_completed', dictationId: 'a', transcript: { text: 'One Two three four.' } as never,
    corrections: { baseOrdinal: 0, tailStart: 0, edits: [
      { start: 0, end: 7, fromStart: 0, fromEnd: 7 }, { start: 14, end: 19, fromStart: 14, fromEnd: 18 }
    ] }
  };
  const red = reduceOverlayPreview(held, final, 55, seen);
  expect(red.words.filter(w => w.outgoing).map(w => w.text)).toEqual(['two']);
  expect(red.words.filter(w => !w.concealed).map(w => w.text)).toEqual(['one', 'two']);
  const swapped = reduceOverlayPreview(red, { type: 'preview_tick' }, 155, seen);
  expect(swapped.words.filter(w => !w.concealed).map(w => w.text)).toEqual(['One', 'Two', 'three', 'four.']);
  const scheduled = previewTiming.previewWordAnimation(initial.words[2], 0);
  expect(previewTiming.previewWordAnimation(swapped.words[2], 155, false, scheduled).delayMs).toBeNull();
  const measured = reduceOverlayPreview(swapped, { type: 'preview_measured' }, 160,
    new Set(swapped.words.slice(1).map(w => w.id)));
  expect(measured.words.filter(w => w.emphasisUntil).map(w => w.text)).toEqual(['Two', 'four.']);
  for (const event of [partial({ phase: 'cleared' }), { type: 'preview_suppressed' } as const,
    { type: 'error', code: 'capture_failed', message: '' } as const]) {
    const cleared = reduceOverlayPreview(red, event, 120, seen);
    expect(cleared.phase).toBe('hidden');
    expect(reduceOverlayPreview(cleared, final, 140, seen)).toBe(cleared);
    expect(reduceOverlayPreview(cleared, { type: 'preview_tick' }, 300, seen)).toBe(cleared);
  }
});

test('a restart strikes the first copy and keeps the second copy’s word IDs', () => {
  const first = reduceOverlayPreview(emptyPreview, partial({
    text: '🎧 GitHub. I want to, I want to start tomorrow.', changedWords: []
  }), 0);
  const seen = new Set(first.words.map(w => w.id));
  const held = reduceOverlayPreview(first, {
    type: 'transcript_completed', dictationId: 'a', transcript: { text: '🎧 GitHub. I want to start tomorrow.' } as never,
    corrections: { baseOrdinal: 0, tailStart: 0, edits: [
      { start: 11, end: 11, fromStart: 11, fromEnd: 12 },
      { start: 11, end: 11, fromStart: 13, fromEnd: 17 },
      { start: 11, end: 11, fromStart: 18, fromEnd: 21 }
    ] }
  }, 1000, seen);
  expect(held.words.filter(w => w.outgoing).map(w => w.id)).toEqual(first.words.slice(2, 5).map(w => w.id));
  const swapped = reduceOverlayPreview(held, { type: 'preview_tick' }, 1100, seen);
  expect(swapped.words.slice(2).map(w => w.id)).toEqual(first.words.slice(5).map(w => w.id));
});

test('a missing base refreshes silently and a bounded final tail can replace text without highlights', () => {
  const first = reduceOverlayPreview(emptyPreview, partial({ text: 'go go now', changedWords: [] }), 0);
  const seen = new Set(first.words.map(w => w.id));
  const wrongCopy = reduceOverlayPreview(first, partial({ ordinal: 1, text: 'go GO now', changedWords: [],
    corrections: { tailStart: 0, baseOrdinal: 0, edits: [{ start: 3, end: 5, fromStart: 0, fromEnd: 2 }] }
  }), 500, seen);
  expect(wrongCopy.words.some(w => w.awaitingGlow || w.outgoing)).toBeFalse();
  const missing = reduceOverlayPreview(emptyPreview, partial({ ordinal: 3, text: 'go GO now', changedWords: [],
    corrections: { tailStart: 0, baseOrdinal: 2, edits: [{ start: 3, end: 5, fromStart: 3, fromEnd: 5 }] }
  }), 500, new Set());
  expect(missing.words.some(w => w.awaitingGlow || w.outgoing)).toBeFalse();
  const newer = reduceOverlayPreview(first, partial({ ordinal: 3, text: 'go GO now', changedWords: [],
    corrections: { tailStart: 0, baseOrdinal: 2, edits: [{ start: 3, end: 5, fromStart: 3, fromEnd: 5 }] }
  }), 500, seen);
  expect(newer.words[1].text).toBe('GO');
  expect(newer.words.some(w => w.awaitingGlow || w.outgoing)).toBeFalse();
  const finish = (corrections: unknown) => reduceOverlayPreview(newer, {
    type: 'transcript_completed', dictationId: 'a', transcript: { text: 'hidden go home today' } as never,
    corrections: corrections as never
  }, 600, seen);
  for (const bad of [{ tailStart: 7, edits: null }, { tailStart: 7, baseOrdinal: -1, edits: [] },
    { tailStart: 1, edits: [] }, { tailStart: 7, edits: [{ start: 1, end: 300 }] }]) {
    expect(finish(bad).text).toBe('go GO now');
  }
  const done = finish({ tailStart: 7, baseOrdinal: 3, edits: [] });
  expect(done.text).toBe('go home today');
  expect(done.words[0].id).toBe(first.words[0].id);
  expect(done.words.some(w => w.awaitingGlow || w.outgoing)).toBeFalse();
  expect(done.phase).toBe('fading');
});

/** Speech and its edit, with every word on screen. */
function correctedPreview(at = 1_000) {
  const speech = reduceOverlayPreview(emptyPreview, partial({ ordinal: 1, text: 'amber caza here', changedWords: [] }), 0);
  const seen = new Set(speech.words.map(word => word.id));
  const edit = reduceOverlayPreview(speech, partial({ ordinal: 2, text: 'amber casa here', activation: 10,
    changedWords: [{ start: 6, end: 10 }] }), at, seen);
  edit.words.forEach(word => seen.add(word.id));
  return { speech, seen, edit };
}
const ended = (activation: number): EchoRuntimeEvent => ({ type: 'correction_ended', activation });
const stopped = { type: 'state_changed', snapshot: { state: 'stopping' } } as EchoRuntimeEvent;

test('speech takes the place of an edit without its glow and keeps every other word and its time', () => {
  const { speech, seen, edit } = correctedPreview();
  expect(edit.words.map(word => [word.text, word.awaitingGlow])).toEqual([['amber', false], ['casa', true], ['here', false]]);
  const glowing = reduceOverlayPreview(edit, { type: 'preview_measured' }, 1_010, seen);
  expect(glowing.words[1].emphasisUntil).toBe(1_330);
  for (const state of [edit, glowing]) {
    // Another word that the overlay counts as the same one takes no glow of the edit with it.
    for (const text of ['amber caza here', 'casa amber here', 'amber casa here']) {
      const restored = reduceOverlayPreview(state, partial({ ordinal: 3, text, changedWords: [] }), 1_050, seen);
      expect(restored.text).toBe(text);
      expect(restored.words.some(word => word.emphasisUntil || word.awaitingGlow || word.outgoing)).toBeFalse();
      expect(restored.pending).toBeUndefined();
      expect(restored.words[2]).toBe(speech.words[2]);
      // What ends now belongs to no text on screen.
      expect(reduceOverlayPreview(restored, ended(10), 1_060, seen)).toBe(restored);
    }
    // Another job of the same dictation counts from the start.
    const empty = reduceOverlayPreview(state, partial({ ordinal: -1, text: '' }), 1_050, seen);
    expect([empty.phase, empty.words, empty.activation]).toEqual(['hidden', [], undefined]);
    expect(reduceOverlayPreview(empty, partial({ ordinal: 1, text: 'next', changedWords: [] }), 1_060, seen).text).toBe('next');
    const frozen = reduceOverlayPreview(state, stopped, 1_050, seen);
    expect(reduceOverlayPreview(frozen, partial({ ordinal: -1, text: '' }), 1_060, seen)).toBe(frozen);
  }
});

test('an edit during a strike ends with that strike, and a local change in the next speech still glows', () => {
  const first = reduceOverlayPreview(emptyPreview, partial({ ordinal: 1, text: 'open git hub caza', changedWords: [] }), 0);
  const seen = new Set(first.words.map(word => word.id));
  const local = reduceOverlayPreview(first, partial({ ordinal: 4, text: 'open GitHub caza', changedWords: [{ start: 5, end: 11 }],
    corrections: { tailStart: 0, baseOrdinal: 1, edits: [{ start: 5, end: 11, fromStart: 5, fromEnd: 12 }] } }), 1_000, seen);
  expect(local.words.filter(word => word.outgoing).map(word => word.text)).toEqual(['git', 'hub']);
  const edit = reduceOverlayPreview(local, partial({ ordinal: 5, text: 'open GitHub casa', activation: 10,
    changedWords: [{ start: 12, end: 16 }] }), 1_020, seen);
  expect(edit.pending!.swapAt).toBe(1_100);
  const restored = reduceOverlayPreview(edit, partial({ ordinal: 6, text: 'open GitHub caza', changedWords: [] }), 1_050, seen);
  expect([restored.pending, restored.words.map(word => word.text)]).toEqual([undefined, ['open', 'GitHub', 'caza']]);
  expect(restored.words.some(word => word.outgoing)).toBeFalse();
  restored.words.forEach(word => seen.add(word.id));
  const next = reduceOverlayPreview(restored, partial({ ordinal: 7, text: 'Open GitHub caza', changedWords: [{ start: 0, end: 4 }] }), 1_060, seen);
  expect(next.words.map(word => Boolean(word.awaitingGlow))).toEqual([true, true, false]);
});

test('the end of an activation takes its frozen or fading edit away at once, and no other text', () => {
  const { speech, seen, edit } = correctedPreview();
  const frozen = reduceOverlayPreview(edit, stopped, 1_500, seen);
  expect([frozen.phase, frozen.text]).toEqual(['visible', 'amber casa here']);
  const complete = (corrections?: object, text = 'Amber plaza here') => ({ type: 'transcript_completed', dictationId: 'a',
    transcript: { text } as never, ...(corrections && { corrections }) }) as EchoRuntimeEvent;
  const settled = reduceOverlayPreview(frozen, { type: 'preview_suppressed' }, 1_500, seen);
  expect(settled.phase).toBe('hidden');
  const fading = reduceOverlayPreview(frozen, { type: 'preview_tick' }, 3_500, seen);
  expect(fading.phase).toBe('fading');
  for (const state of [frozen, fading]) {
    expect(reduceOverlayPreview(state, ended(9), 3_550, seen)).toBe(state);
    const cleared = reduceOverlayPreview(state, ended(10), 3_550, seen);
    expect([cleared.phase, cleared.text, cleared.words]).toEqual(['hidden', '', []]);
    for (const late of [partial({ ordinal: 5, text: 'late', activation: 11, changedWords: [] }), complete({ tailStart: 0, baseOrdinal: 1, edits: [] })]) {
      expect(reduceOverlayPreview(cleared, late, 3_560, seen)).toBe(cleared);
    }
  }
  const raw = reduceOverlayPreview(speech, stopped, 1_500, seen);
  expect(reduceOverlayPreview(raw, ended(10), 1_550, seen)).toBe(raw);

  // The final text was compared with the speech and not with its edit, so it comes without a strike or a glow.
  const final = reduceOverlayPreview(frozen, complete({ tailStart: 0, baseOrdinal: 1,
    edits: [{ start: 6, end: 11, fromStart: 6, fromEnd: 10 }] }), 1_600, seen);
  expect([final.phase, final.text]).toEqual(['fading', 'Amber plaza here']);
  expect(final.words.some(word => word.emphasisUntil || word.awaitingGlow || word.outgoing)).toBeFalse();
  // It is the finished text now, whatever happens to the model of the preview.
  expect(reduceOverlayPreview(final, ended(10), 1_650, seen)).toBe(final);
});

/** Speech with a local change that is still struck out, and the edit of that speech behind it. */
function editBehindStrike() {
  const first = reduceOverlayPreview(emptyPreview, partial({ ordinal: 1, text: 'open git hub caza', changedWords: [] }), 0);
  const seen = new Set(first.words.map(word => word.id));
  const local = reduceOverlayPreview(first, partial({ ordinal: 4, text: 'open GitHub caza', changedWords: [{ start: 5, end: 11 }],
    corrections: { tailStart: 0, baseOrdinal: 1, edits: [{ start: 5, end: 11, fromStart: 5, fromEnd: 12 }] } }), 1_000, seen);
  const edit = reduceOverlayPreview(local, partial({ ordinal: 5, text: 'open GitHub casa', activation: 10,
    changedWords: [{ start: 12, end: 16 }] }), 1_020, seen);
  return { seen, local, edit };
}
const tick = { type: 'preview_tick' } as const, measured = { type: 'preview_measured' } as const;
const done: EchoRuntimeEvent = { type: 'transcript_completed', dictationId: 'a', transcript: { text: 'open GitHub caza' } as never };

test('a stop during a strike ends it exactly as if the edit behind it had never come', () => {
  const { seen, local, edit } = editBehindStrike();
  const texts = (state: typeof edit) => state.words.filter(word => !word.concealed).map(word => word.text);
  // Before the swap, right after it but before a frame has shown it, and with the swap still due.
  for (const [swapped, at] of [[false, 1_050], [true, 1_101], [false, 1_101]] as const) {
    let [plain, state] = [local, edit].map(start => swapped ? reduceOverlayPreview(start, tick, 1_100, seen) : start);
    [plain, state] = [plain, state].map(start => reduceOverlayPreview(start, stopped, at, seen));
    expect(state).toEqual(plain);
    expect(state.releaseUntil).toBe(at + 2_000);
    for (const now of [1_100, 1_110, 1_500, 3_200, 3_300, 3_450]) {
      for (const event of [tick, measured]) {
        if (event === measured) state.words.forEach(word => { if (!word.concealed) seen.add(word.id); });
        [plain, state] = [plain, state].map(start => reduceOverlayPreview(start, event, Math.max(now, at), seen));
        expect(state).toEqual(plain);
        expect(texts(state)).not.toContain('casa');
      }
    }
    expect(state.phase).toBe('hidden');
    const again = editBehindStrike();
    seen.clear();
    again.seen.forEach(id => seen.add(id));
  }
  // The frozen text is speech, so the end of the model leaves it.
  const frozen = reduceOverlayPreview(edit, stopped, 1_050, seen);
  expect(reduceOverlayPreview(frozen, ended(10), 1_060, seen)).toBe(frozen);
  expect(texts(reduceOverlayPreview(frozen, tick, 1_100, seen))).toEqual(['open', 'GitHub', 'caza']);
});

test('an edit freezes only after a frame has shown it, also one that only takes a word out', () => {
  const speech = reduceOverlayPreview(emptyPreview, partial({ ordinal: 1, text: 'amber um caza', changedWords: [] }), 0);
  const seen = new Set(speech.words.map(word => word.id));
  for (const [text, changedWords] of [['amber um casa', [{ start: 9, end: 13 }]], ['amber caza', []]] as const) {
    const edit = reduceOverlayPreview(speech, partial({ ordinal: 2, text, activation: 10, changedWords: [...changedWords] }), 1_000, seen);
    expect(edit.text).toBe(text);
    // The user lets go, native stops, or the finished text ends the preview, each before that frame.
    for (const event of [{ type: 'preview_released' } as const, stopped, partial({ phase: 'completed', text: '' }), done]) {
      const state = reduceOverlayPreview(edit, event, 1_001, seen);
      expect([state.text, state.activation, state.words.map(word => word.id)]).toEqual([speech.text, undefined, speech.words.map(word => word.id)]);
      for (const now of [1_100, 2_500]) expect(reduceOverlayPreview(state, tick, now, seen).text).not.toBe(text);
    }
    const onScreen = new Set(edit.words.map(word => word.id));
    const shown = reduceOverlayPreview(edit, measured, 1_016, onScreen);
    const { released, ...kept } = reduceOverlayPreview(shown, { type: 'preview_released' }, 1_017, onScreen);
    expect([released, kept]).toEqual([true, shown]);
    const frozen = reduceOverlayPreview(shown, stopped, 1_020, onScreen);
    expect([frozen.phase, frozen.text]).toEqual(['visible', text]);
    expect(reduceOverlayPreview(frozen, ended(10), 1_030, onScreen).phase).toBe('hidden');
  }
  // The part of an edit whose turn had not come stays out, whatever time passes.
  const early = reduceOverlayPreview(speech, partial({ ordinal: 2, text: 'Amber um casa', activation: 10,
    changedWords: [{ start: 0, end: 5 }, { start: 9, end: 13 }] }), 30, new Set([speech.words[0].id]));
  const first = new Set([early.words[0].id]);
  const frozen = reduceOverlayPreview(reduceOverlayPreview(early, measured, 40, first), stopped, 50, first);
  for (const now of [50, 1_000]) {
    expect(reduceOverlayPreview(frozen, tick, now, first).words.filter(word => !word.concealed).map(word => word.text)).toEqual(['Amber']);
  }
});

test('between the release of the key and the stop no edit comes back, and the end of its model takes only an edit off the screen', () => {
  const { speech, seen, edit } = correctedPreview();
  const unseen = new Set(speech.words.map(word => word.id));
  const letGo = (state: typeof edit, visible: Set<string>) => reduceOverlayPreview(state, { type: 'preview_released' }, 1_005, visible);
  // Local text and speech without edits go on after the key.
  expect(letGo(speech, unseen)).toBe(speech);
  const again = partial({ ordinal: 2, text: edit.text, activation: 10, changedWords: [{ start: 6, end: 10 }], status: 'gap' });
  const restored = partial({ ordinal: 3, text: '', changedWords: [] });
  const kept = letGo(edit, unseen), shown = letGo(edit, seen);
  expect([kept.text, shown.text]).toEqual([speech.text, edit.text]);
  for (const [state, visible, left] of [[kept, unseen, speech.text], [shown, seen, '']] as const) {
    for (const event of [again, restored]) expect(reduceOverlayPreview(state, event, 1_010, visible)).toBe(state);
    expect(reduceOverlayPreview(state, ended(10), 1_020, visible).text).toBe(left);
  }
  // A draft that waits for its first finished piece shows no edit either.
  const waiting = reduceOverlayPreview(emptyPreview, partial({ ordinal: 2, text: 'amber casa', activation: 10, changedWords: [], eligible: false }), 0, new Set());
  const closed = partial({ ordinal: 2, text: 'amber casa', activation: 10, changedWords: [] });
  expect(reduceOverlayPreview(letGo(waiting, new Set()), closed, 1_010, new Set()).text).toBe('');
  expect(reduceOverlayPreview(waiting, closed, 1_010, new Set()).text).toBe('amber casa');
});

test('an edit that arrived under a notice is not on screen, and what was there before it keeps no motion', () => {
  const { local, edit } = editBehindStrike();
  const covered = reduceOverlayPreview(edit, { type: 'preview_suppressed' }, 1_030);
  const back = reduceOverlayPreview(covered, { type: 'preview_released' }, 1_040, new Set());
  expect(back.words).toEqual(reduceOverlayPreview(local, { type: 'preview_suppressed' }, 1_030).words);
  expect([back.text, back.pending, back.words.some(word => word.outgoing || word.awaitingGlow)]).toEqual([local.text, undefined, false]);
  // Without motion there is no frame to wait for.
  const still = reduceOverlayPreview(edit, { type: 'preview_suppressed', shown: true }, 1_030);
  expect(reduceOverlayPreview(still, { type: 'preview_released' }, 1_040, new Set()).text).toBe(edit.text);
});

test('a dictation starts over also from text that never showed, and its ordinals count from the start', () => {
  const unseen = reduceOverlayPreview(emptyPreview, partial({ ordinal: 7, text: 'amber', eligible: false, changedWords: [] }), 0, new Set());
  const empty = reduceOverlayPreview(unseen, partial({ ordinal: -1, text: '', eligible: false }), 10, new Set());
  expect(reduceOverlayPreview(empty, partial({ ordinal: 1, text: 'cobalt', changedWords: [] }), 20, new Set()).text).toBe('cobalt');
});

// Keep: a cleared preview stays shut for whatever still comes of its dictation. Only the start of the capture that replaced an
// interrupted one opens it, once, and shares no word with the first even where the ordinals are the same.
test('a cleared preview opens again only for a marked start of another capture', () => {
  const start = { ordinal: -1, text: '', eligible: false };
  const reduce = (state: typeof emptyPreview, event: EchoRuntimeEvent, now: number) => reduceOverlayPreview(state, event, now, new Set());
  const marked = (overrides: Partial<PartialTranscriptProjection> = {}) =>
    ({ ...partial({ ...start, ...overrides }), captureReplaced: true }) as EchoRuntimeEvent;
  for (const text of ['amber kettle', '']) {
    const first = reduce(reduce(emptyPreview, partial(start), 0), partial({ ordinal: text ? 1 : -1, text }), 0);
    const cleared = reduce(first, partial({ ...start, phase: 'cleared' }), 100);
    expect(cleared.cleared).toBeTrue();
    for (const refused of [partial(start), partial({ ordinal: 1 }), marked({ eligible: true }), marked({ ordinal: 1, text: 'words', eligible: true }),
      marked({ text: 'words' }), marked({ fallback: 'running' }), marked({ phase: 'completed' }), marked({ phase: 'cleared' })]) {
      expect(reduce(cleared, refused, 200)).toBe(cleared);
    }
    const opened = reduce(cleared, marked(), 1_000);
    expect(opened).toMatchObject({ cleared: false, words: [], text: '', ordinal: -1, phase: 'hidden', generation: cleared.generation + 1 });
    expect(reduce(opened, partial(start), 1_000)).toBe(opened);
    // Neither a delta nor a whole text takes an ID of the first capture.
    for (const changedWords of [undefined, []]) {
      const shown = reduce(opened, partial({ ordinal: 1, text: 'cobalt kettle', changedWords }), 1_000);
      expect(shown.words.map(({ text, arrivedAt, revealDelayMs }) => [text, arrivedAt, revealDelayMs])).toEqual([['cobalt', 1_000, 0], ['kettle', 1_000, 84]]);
      const ids = shown.words.map(word => word.id);
      expect(first.words.filter(word => ids.includes(word.id))).toEqual([]);
      expect(reduce(shown, partial({ ordinal: 2, text: 'cobalt kettle whistles', changedWords }), 3_000).words.slice(0, 2)).toEqual(shown.words);
    }
    // What clears the second one shuts it again.
    expect(reduce(reduce(opened, partial({ ...start, phase: 'cleared' }), 1_100), partial({ ordinal: 1 }), 1_200).text).toBe('');
  }
});

const hosted = (text: string, more: object = {}) => ({ type: 'transcript_completed', dictationId: 'a', transcript: { text } as never,
  hostedFinal: { activation: 10, tailStart: 0 }, ...more }) as never as EchoRuntimeEvent;
const settledFinal = { type: 'final_settled' } as const, withdrawn = { type: 'final_withdrawn' } as const;

test('a hosted final is legible at once whatever the preview was doing, and holds until its delivery is over', () => {
  const strike = editBehindStrike(), { speech, seen, edit } = correctedPreview();
  const empty = reduceOverlayPreview(emptyPreview, partial({ ordinal: -1, text: '' }), 0);
  const frozen = reduceOverlayPreview(speech, stopped, 1_500, seen);
  const states = { empty, speech, edit, frozen, fading: reduceOverlayPreview(frozen, tick, 3_500, seen),
    gone: reduceOverlayPreview(frozen, tick, 9_000, seen), strike: strike.local, 'edit behind a strike': strike.edit };
  for (const [name, state] of Object.entries(states)) {
    const final = reduceOverlayPreview(state, hosted('Open  GitHub\ncasa'), 1_600, name.includes('strike') ? strike.seen : seen);
    expect([name, final.text, final.phase, final.final]).toEqual([name, 'Open  GitHub\ncasa', 'visible', 'held']);
    expect(final.words.map(word => (word.separator ?? '') + word.text).join('')).toBe('Open  GitHub\ncasa');
    expect(final.words.every(word => previewTiming.revealEnd(word) <= 1_600)).toBeTrue();
    expect(final.words.some(word => word.concealed || word.outgoing || word.awaitingGlow || word.emphasisUntil)).toBeFalse();
    expect(final.generation).toBeGreaterThan(state.generation);

    // Neither time nor late speech, nor the same answer again, moves it.
    expect(previewTiming.nextPreviewDeadline(final)).toBe(Infinity);
    expect(reduceOverlayPreview(final, { type: 'preview_released' }, 60_000, seen)).toMatchObject({ words: final.words, final: 'held' });
    for (const event of [tick, stopped, partial({ ordinal: 99, text: 'late', changedWords: [] }),
      hosted('again'), ended(9)] as const) expect(reduceOverlayPreview(final, event, 60_000, seen)).toBe(final);
    // Whoever takes it away takes all of it.
    for (const event of [withdrawn, ended(10), { type: 'preview_suppressed' }, partial({ ordinal: -1, text: '' }),
      partial({ dictationId: 'b', ordinal: -1, text: '' })] as const) {
      expect(reduceOverlayPreview(final, event, 1_700, seen)).toMatchObject({ phase: 'hidden', text: '', words: [] });
    }

    // Nothing glows here, so the end of the delivery starts the fade.
    const over = reduceOverlayPreview(final, settledFinal, 60_000, seen);
    expect([over.final, over.phase, over.text]).toEqual(['settled', 'fading', final.text]);
    expect(reduceOverlayPreview(over, tick, previewTiming.nextPreviewDeadline(over), seen).phase).toBe('hidden');
  }
});

test('a hosted final marks its changes only against the text on screen, and shows only a tail that fits', () => {
  const { speech, seen } = correctedPreview();
  const edits = [{ start: 6, end: 10, fromStart: 6, fromEnd: 10 }];
  const glows = (more: object) => {
    const final = reduceOverlayPreview(speech, hosted('amber casa here', more), 1_500, seen);
    expect([final.text, final.words[0].id, final.words[2].id]).toEqual(['amber casa here', speech.words[0].id, speech.words[2].id]);
    return final.words.filter(word => word.awaitingGlow || word.emphasisUntil).map(word => word.text);
  };
  expect(glows({ corrections: { tailStart: 0, baseOrdinal: 1, edits } })).toEqual(['casa']);
  expect(glows({ corrections: { tailStart: 0, baseOrdinal: 2, edits } })).toEqual([]);
  expect(glows({ corrections: { tailStart: 0, baseOrdinal: 1, edits: [{ start: 7, end: 300 }] } })).toEqual([]);
  expect(glows({})).toEqual([]);

  const text = '🎧 dictado amber casa here';
  const tail = reduceOverlayPreview(speech, hosted(text, { hostedFinal: { activation: 10, tailStart: 11 } }), 1_500, seen);
  expect([tail.text, tail.final]).toEqual(['amber casa here', 'held']);
  // Without a tail to show, the completion is one of plain speech.
  for (const tailStart of [-1, 1, 4, 99, NaN]) {
    const plain = reduceOverlayPreview(speech, hosted(text, { hostedFinal: { activation: 10, tailStart },
      corrections: { tailStart: 11, baseOrdinal: 1, edits } }), 1_500, seen);
    expect([tailStart, plain.final, plain.text]).toEqual([tailStart, undefined, 'amber caza here']);
  }
  expect(reduceOverlayPreview(speech, hosted('amber', { dictationId: 'b' }), 1_500, seen)).toBe(speech);
});
