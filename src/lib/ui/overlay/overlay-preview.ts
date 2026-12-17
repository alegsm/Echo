import type { EchoRuntimeEvent, PartialTranscriptProjection } from '#lib/core/types.ts';

export const PREVIEW_FADE_MS = 200;
export const EMPHASIS_MS = 320;
const PREVIEW_CHARACTER_MS = 12;
const PREVIEW_CHUNK_MAX_MS = 900;
export const PREVIEW_CARET_FADE_MS = 300;

type PreviewWordRow = { bottom: number; revealAt: number };

/** Centres short revealed content; taller content pins its newest row to the clip bottom. */
export function previewContentOffset(rows: PreviewWordRow[], clipHeight: number, now: number, reducedMotion = false): number {
  let bottom = clipHeight;
  for (const row of rows) {
    if (reducedMotion || row.revealAt <= now) bottom = row.bottom;
  }
  const remaining = clipHeight - bottom;
  return remaining >= 0 ? remaining / 2 : remaining;
}

export type PreviewWord = {
  id: string;
  text: string;
  separator?: string;
  trailing?: string;
  emphasisUntil?: number;
  revised?: boolean;
  chunkOrdinal: number;
  arrivedAt: number;
  revealDelayMs: number;
  revealDurationMs: number;
};

/** A remounted word resumes its original timeline, or stays fully revealed. */
export function previewWordDelay(word: PreviewWord, now: number, reducedMotion = false): number | null {
  const delay = word.arrivedAt + word.revealDelayMs - now;
  return reducedMotion || word.revised || delay <= -word.revealDurationMs ? null : delay;
}

type PreviewWordAnimation = { wordId: string; delayMs: number | null };

/** A mounted CSS animation keeps its initial delay because its start time is fixed. */
export function previewWordAnimation(
  word: PreviewWord, now: number, reducedMotion = false, scheduled?: PreviewWordAnimation
): PreviewWordAnimation {
  if (scheduled?.wordId === word.id && (!reducedMotion || scheduled.delayMs === null)) return scheduled;
  return { wordId: word.id, delayMs: previewWordDelay(word, now, reducedMotion) };
}

export type PreviewCaret = { wordIndex: number; progress: number; opacity: number };

/** The writing edge holds across separator intervals, then fades without blinking. */
export function previewCaretState(words: PreviewWord[], now: number, reducedMotion = false, out?: PreviewCaret): PreviewCaret | null {
  if (reducedMotion) return null;
  for (let wordIndex = words.length - 1; wordIndex >= 0; wordIndex--) {
    const word = words[wordIndex];
    const start = word.arrivedAt + word.revealDelayMs;
    if (now < start) continue;
    const progress = Math.min((now - start) / word.revealDurationMs, 1);
    const end = start + word.revealDurationMs;
    const opacity = wordIndex === words.length - 1
      ? Math.max(0, 1 - Math.max(0, now - end) / PREVIEW_CARET_FADE_MS) : 1;
    if (opacity <= 0) return null;
    const result = out ?? { wordIndex: 0, progress: 0, opacity: 0 };
    result.wordIndex = wordIndex;
    result.progress = progress;
    result.opacity = opacity;
    return result;
  }
  return null;
}

type OverlayPreview = {
  dictationId?: string;
  generation: number;
  text: string;
  words: PreviewWord[];
  ordinal: number;
  phase: 'hidden' | 'visible' | 'fading';
  cleared: boolean;
};

export const emptyPreview: OverlayPreview = {
  generation: 0, text: '', words: [], ordinal: -1, phase: 'hidden', cleared: false
};

type PreviewEvent = EchoRuntimeEvent | {
  type: 'fade_finished';
  dictationId: string;
  generation: number;
};

// Native snapshots contain at most 768 words. Trim the stable prefix and suffix
// before aligning the middle, so ordinary appends need no alignment matrix.
function align(previous: string[], next: string[]): (number | undefined)[] {
  const matches = new Array<number | undefined>(next.length);
  let start = 0, a = previous.length, b = next.length;
  while (start < a && start < b && previous[start] === next[start]) {
    matches[start] = start;
    start++;
  }
  while (a > start && b > start && previous[a - 1] === next[b - 1]) matches[--b] = --a;
  if (a === start || b === start) return matches;
  const width = b - start + 1;
  const lengths = new Uint16Array((a - start + 1) * width);
  for (let i = a - 1; i >= start; i--) {
    for (let j = b - 1; j >= start; j--) {
      const k = (i - start) * width + j - start;
      lengths[k] = previous[i] === next[j] ? 1 + lengths[k + width + 1] : Math.max(lengths[k + 1], lengths[k + width]);
    }
  }
  for (let i = start, j = start; i < a && j < b;) {
    const k = (i - start) * width + j - start;
    if (previous[i] === next[j]) matches[j++] = i++;
    else if (lengths[k + width] >= lengths[k + 1]) i++;
    else j++;
  }
  return matches;
}

function snapshotWords(previous: PreviewWord[], projection: PartialTranscriptProjection, now: number): PreviewWord[] {
  const { text, changedWords = [], dictationId, ordinal } = projection;
  const tokens = [...text.matchAll(/\P{White_Space}+/gu)];
  const matches = align(previous.map(word => word.text), tokens.map(token => token[0]));
  let range = 0;
  const changed = tokens.map(token => {
    while (range < changedWords.length && changedWords[range].end <= token.index) range++;
    return range < changedWords.length && changedWords[range].start < token.index + token[0].length;
  });
  let appendFrom = 0;
  let consumed = 0;
  // New text inside an edit borrows the old timeline. Only a genuine tail
  // extends the writing edge, even when a correction arrives after it faded.
  for (let i = 0; i < matches.length; i++) {
    const index = matches[i];
    if (index !== undefined) {
      appendFrom = i + 1;
      consumed = index + 1;
    }
  }
  appendFrom = Math.min(tokens.length, appendFrom + previous.length - consumed);
  if (consumed < previous.length) {
    while (changed[appendFrom]) appendFrom++;
  }
  const appended = tokens.slice(appendFrom).map(token => token[0]);
  const tail = schedule(previous, appended, dictationId, ordinal, now, appendFrom);
  let old = 0, end = 0;
  return tokens.map(([value], i) => {
    const start = tokens[i].index;
    const separator = text.slice(end, start);
    end = start + value.length;
    const trailing = i === tokens.length - 1 ? text.slice(end) : '';
    const index = matches[i];
    if (index !== undefined) {
      old = index + 1;
      const word = previous[index];
      return word.separator === separator && word.trailing === trailing ? word : { ...word, separator, trailing };
    }
    const revised = i < appendFrom;
    const word = revised ? {
      ...previous[Math.min(old++, previous.length - 1)],
      text: value, id: JSON.stringify([dictationId, ordinal, i]), chunkOrdinal: ordinal, revised
    } : tail[i - appendFrom];
    const emphasisUntil = changed[i] ? now + (revised ? 0 : word.revealDelayMs) + EMPHASIS_MS : undefined;
    return { ...word, separator, trailing, emphasisUntil };
  });
}

function schedule(previous: PreviewWord[], appended: string[], dictationId: string, ordinal: number, now: number, offset = 0) {
  const characterCount = appended.reduce((count, word) => count + Array.from(word).length, 0)
    + Math.max(0, appended.length - 1);
  const intervalMs = characterCount ? Math.min(PREVIEW_CHARACTER_MS, PREVIEW_CHUNK_MAX_MS / characterCount) : 0;
  const last = previous.at(-1);
  const previousEnd = last ? last.arrivedAt + last.revealDelayMs + last.revealDurationMs : now;
  let revealDelayMs = Math.max(0, previousEnd - now);
  return appended.map((word, index) => {
    const revealDurationMs = Array.from(word).length * intervalMs;
    const scheduled = {
      id: JSON.stringify([dictationId, ordinal, index + offset]),
      text: word, chunkOrdinal: ordinal, arrivedAt: now, revealDelayMs, revealDurationMs
    };
    revealDelayMs += revealDurationMs + intervalMs;
    return scheduled;
  });
}

/** Release clears display text immediately; delivery during capture keeps its guarded fade. */
export function reduceOverlayPreview(state: OverlayPreview, event: PreviewEvent, now = performance.now()): OverlayPreview {
  if (event.type === 'state_changed' && event.snapshot.state !== 'recording' &&
      event.snapshot.state !== 'requesting_microphone') {
    if (!state.dictationId || state.cleared) return state;
    return { ...state, text: '', words: [], phase: 'hidden', cleared: true, generation: state.generation + 1 };
  }
  if (event.type === 'partial_transcript_changed') {
    const projection = event.projection;
    if (projection.phase === 'active') {
      const isNew = projection.dictationId !== state.dictationId;
      // Only a capture-begin projection can replace an existing dictation.
      if (isNew && state.dictationId && projection.ordinal !== -1) return state;
      if (!isNew && (state.cleared || state.phase === 'fading')) return state;
      if (!isNew && projection.ordinal < state.ordinal) return state;
      const text = projection.eligible ? (projection.changedWords ? projection.text : projection.text.trim()) : '';
      if (!isNew && text === state.text) {
        return projection.ordinal === state.ordinal ? state : { ...state, ordinal: projection.ordinal };
      }
      const previous = isNew ? [] : state.words;
      const suffix = text.slice(isNew ? 0 : state.text.length).trim();
      const words = projection.changedWords
        ? (text ? snapshotWords(previous, projection, now) : [])
        : [...previous, ...schedule(previous, suffix ? suffix.split(/\s+/u) : [], projection.dictationId, projection.ordinal, now)];
      return {
        dictationId: projection.dictationId,
        generation: state.generation + (isNew ? 1 : 0),
        text,
        words,
        ordinal: projection.ordinal,
        phase: text ? 'visible' : 'hidden',
        cleared: false
      };
    }
    if (projection.dictationId !== state.dictationId || projection.phase === 'completed' || state.cleared) return state;
    return { ...state, text: '', words: [], phase: 'hidden', cleared: true, generation: state.generation + 1 };
  }
  if (event.type === 'transcript_completed') {
    if (!event.dictationId || event.dictationId !== state.dictationId || !state.text || state.phase === 'fading') return state;
    return { ...state, phase: 'fading', generation: state.generation + 1 };
  }
  if (event.type === 'fade_finished' && event.dictationId === state.dictationId &&
      event.generation === state.generation && state.phase === 'fading') {
    return { ...state, text: '', words: [], phase: 'hidden', cleared: true };
  }
  return state;
}
