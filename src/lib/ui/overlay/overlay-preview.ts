import type { EchoRuntimeEvent, HostedFinal, PartialTranscriptProjection } from '#lib/core/types.ts';
import { correctionTail, editPlan } from './preview-edits';

const RED_MS = 100;
const RELEASE_MS = 2000;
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
  awaitingGlow?: boolean;
  outgoing?: boolean;
  concealed?: boolean;
  chunkOrdinal: number;
  arrivedAt: number;
  revealDelayMs: number;
  revealDurationMs: number;
};

export function revealStart(word: PreviewWord) {
  return word.arrivedAt + word.revealDelayMs;
}

export function revealEnd(word: PreviewWord) {
  return revealStart(word) + word.revealDurationMs;
}

/** A remounted word resumes its original timeline, or stays fully revealed. */
export function previewWordDelay(word: PreviewWord, now: number, reducedMotion = false): number | null {
  const delay = revealStart(word) - now;
  return reducedMotion || delay <= -word.revealDurationMs ? null : delay;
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
    const start = revealStart(word);
    if (word.concealed || now < start) continue;
    const progress = word.revealDurationMs ? Math.min((now - start) / word.revealDurationMs, 1) : 1;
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
  /** Stands for the dictation in the IDs of its words once another capture has reused a cleared preview. The overlay may not have
   * drawn since, and a word with an ID of the first capture would take over the node and the animation of that word. */
  wordOwner?: string;
  generation: number;
  text: string;
  words: PreviewWord[];
  ordinal: number;
  phase: 'hidden' | 'visible' | 'fading';
  cleared: boolean;
  canCorrect?: boolean;
  /** The activation of the hosted model that made this text, unless it is speech. */
  activation?: number;
  /** The preview as it was before the edit in `words` or `pending`, until a frame has shown that edit. */
  beforeEdit?: OverlayPreview;
  /** The user let go of a recording whose drafts have edits. No more of its text shows. */
  released?: boolean;
  pending?: { words: PreviewWord[]; swapAt: number; strikes: { sources: string[]; targets: string[] }[] };
  releaseUntil?: number;
  completed?: boolean;
  fadeUntil?: number;
  /** The words are the finished text. It is held until its delivery is over, and then fades like any other. */
  final?: 'held' | 'settled';
};

export const emptyPreview: OverlayPreview = {
  generation: 0, text: '', words: [], ordinal: -1, phase: 'hidden', cleared: false
};

type PreviewEvent = EchoRuntimeEvent
  | { type: 'preview_measured' | 'preview_tick' | 'preview_released' | 'final_settled' | 'final_withdrawn' }
  /** `shown` if only the motion is suppressed, so the text itself is on screen at once. */
  | { type: 'preview_suppressed'; shown?: boolean } | {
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

function snapshotWords(previous: PreviewWord[], projection: PartialTranscriptProjection, owner: string, tokens: RegExpExecArray[], now: number,
  plan: ReturnType<typeof editPlan>, measured: boolean, final: boolean): PreviewWord[] {
  const { text, ordinal } = projection;
  const changedWords = plan?.ranges ?? [];
  let range = 0;
  const changed = tokens.map(token => {
    while (range < changedWords.length &&
      (changedWords[range].end <= token.index || changedWords[range].start === changedWords[range].end)) range++;
    return range < changedWords.length && changedWords[range].start < token.index + token[0].length;
  });
  const words: PreviewWord[] = [];
  let old = 0;

  // Divide a source interval among its replacements. An insertion has only
  // the space between anchors, possibly a single instant between chunks.
  function replace(end: number, to: number) {
    if (words.length < end) {
      const first = previous[old];
      const left = previous[old - 1];
      const start = old === to && left ? revealEnd(left) : revealStart(first);
      const stop = old < to ? revealEnd(previous[to - 1]) : revealStart(first);
      const duration = Math.max(0, stop - start) / (end - words.length);
      const offset = words.length;
      while (words.length < end) {
        const i = words.length;
        words.push({
          id: JSON.stringify([owner, ordinal, i]), text: tokens[i][0], chunkOrdinal: ordinal,
          arrivedAt: now, revealDelayMs: start + (i - offset) * duration - now,
          revealDurationMs: duration
        });
      }
    }
    old = to;
  }

  // Verified source spans pin the alignment on both sides. Within each gap
  // unchanged words keep their keys, mounted animations and absolute times.
  function gap(end: number, to: number, tail = false) {
    const offset = words.length, from = old;
    const matches = align(previous.slice(from, to).map(w => final && w.concealed ? '' : w.text),
      tokens.slice(offset, end).map((t, i) => projection.corrections && changed[offset + i] ? ' ' : t[0]));
    matches.forEach((index, i) => {
      if (index === undefined) return;
      replace(offset + i, from + index);
      words.push(previous[old++]);
    });
    if (tail) {
      end = Math.min(end, words.length + to - old);
      if (old < to) while (changed[end]) end++;
    }
    replace(end, to);
  }

  for (const span of plan?.spans ?? []) {
    gap(span.start, span.from);
    replace(span.end, span.to);
  }
  gap(tokens.length, previous.length, true);
  const appended = tokens.slice(words.length).map(token => token[0]);
  words.push(...schedule(previous, appended, owner, ordinal, now, words.length));
  let end = 0;
  return words.map((word, i) => {
    const start = tokens[i].index;
    const separator = text.slice(end, start);
    end = start + word.text.length;
    const trailing = i === tokens.length - 1 ? text.slice(end) : '';
    if (word.separator === separator && word.trailing === trailing) return word;
    if (word.chunkOrdinal !== ordinal) return { ...word, separator, trailing };
    // A confirmed final has no queued wipe, even when the source was concealed.
    if (final) word = { ...word, arrivedAt: 0, revealDelayMs: 0, revealDurationMs: 0 };
    const emphasisUntil = changed[i] && !measured ? Math.max(now, revealStart(word)) + EMPHASIS_MS : undefined;
    return { ...word, separator, trailing, emphasisUntil, awaitingGlow: measured && changed[i] };
  });
}

function schedule(previous: PreviewWord[], appended: string[], owner: string, ordinal: number, now: number, offset = 0) {
  const characterCount = appended.reduce((count, word) => count + Array.from(word).length, 0)
    + Math.max(0, appended.length - 1);
  const intervalMs = characterCount ? Math.min(PREVIEW_CHARACTER_MS, PREVIEW_CHUNK_MAX_MS / characterCount) : 0;
  const last = previous.at(-1);
  const previousEnd = last ? revealEnd(last) : now;
  let revealDelayMs = Math.max(0, previousEnd - now);
  return appended.map((word, index) => {
    const revealDurationMs = Array.from(word).length * intervalMs;
    const scheduled = {
      id: JSON.stringify([owner, ordinal, index + offset]),
      text: word, chunkOrdinal: ordinal, arrivedAt: now, revealDelayMs, revealDurationMs
    };
    revealDelayMs += revealDurationMs + intervalMs;
    return scheduled;
  });
}

function clear(state: OverlayPreview): OverlayPreview {
  if (!state.dictationId || state.cleared) return state;
  return { ...emptyPreview, dictationId: state.dictationId, generation: state.generation + 1, cleared: true };
}

function settle(word: PreviewWord): PreviewWord {
  return word.emphasisUntil || word.awaitingGlow || word.outgoing
    ? { ...word, emphasisUntil: undefined, awaitingGlow: false, outgoing: false } : word;
}

function fade(state: OverlayPreview, now: number): OverlayPreview {
  if (state.phase === 'fading') return state;
  return { ...state, phase: 'fading', generation: state.generation + 1, pending: undefined,
    fadeUntil: now + PREVIEW_FADE_MS, releaseUntil: undefined };
}

/** What an edit still announces goes with it. Every other word keeps its own time. */
function endEdit(state: OverlayPreview): OverlayPreview {
  const words = (state.pending?.words ?? state.words).map(word => word.chunkOrdinal === state.ordinal ? settle(word) : word);
  return { ...state, words, activation: undefined, beforeEdit: undefined, pending: undefined };
}

/** Takes back an edit that no frame has shown. What was on screen goes on as if that edit had never come. */
function dropUnseenEdit(state: OverlayPreview, now: number, visible?: ReadonlySet<string>): OverlayPreview {
  const { beforeEdit } = state;
  if (!beforeEdit || state.words.some(word => word.chunkOrdinal === state.ordinal && visible?.has(word.id))) return state;
  return advance(beforeEdit, now);
}

function active(state: OverlayPreview) {
  return state.pending || state.words.some(word => word.awaitingGlow || word.emphasisUntil);
}

/** Controller owns a single wakeup. Runtime events cannot extend an existing deadline. */
export function nextPreviewDeadline(state: OverlayPreview) {
  if (state.final === 'held') return Infinity;
  if (state.fadeUntil !== undefined) return state.fadeUntil;
  let next = Math.min(state.releaseUntil ?? Infinity, state.pending?.swapAt ?? Infinity);
  for (const word of state.words) if (word.emphasisUntil) next = Math.min(next, word.emphasisUntil);
  return next;
}

function advance(state: OverlayPreview, now: number, measured?: ReadonlySet<string>): OverlayPreview {
  if (state.final === 'held') return state;
  if (state.fadeUntil !== undefined) return now >= state.fadeUntil ? clear(state) : state;
  if (state.releaseUntil !== undefined && now >= state.releaseUntil) {
    return fade({ ...state, words: (state.pending?.words ?? state.words).map(settle) }, now);
  }
  if (state.pending && now >= state.pending.swapAt) {
    state = { ...state, words: state.pending.words, pending: undefined };
  }
  let updated: PreviewWord[] | undefined;
  for (let i = 0; i < state.words.length; i++) {
    const word = state.words[i];
    let next = word;
    if (word.awaitingGlow && measured) {
      if (!word.concealed && measured.has(word.id) && now >= revealStart(word)) {
        next = { ...word, awaitingGlow: false, emphasisUntil: now + EMPHASIS_MS };
      } else if (now >= revealEnd(word)) next = settle(word);
    } else if (word.emphasisUntil && (now >= word.emphasisUntil || (measured && !measured.has(word.id)))) {
      next = settle(word);
    }
    if (next !== word) (updated ??= state.words.slice())[i] = next;
  }
  if (updated) state = { ...state, words: updated };
  if (!active(state)) {
    if (state.completed) return fade(state, now);
    if (state.canCorrect === false && state.releaseUntil !== undefined) return clear(state);
  }
  return state;
}

function release(state: OverlayPreview, now: number, visible?: ReadonlySet<string>): OverlayPreview {
  if (state.releaseUntil !== undefined || state.phase === 'fading' || state.cleared || state.final) return state;
  state = dropUnseenEdit(state, now, visible);
  if (!state.words.some(w => visible?.has(w.id)) || (state.canCorrect === false && !active(state))) return clear(state);
  // Keep source indices intact for the final offsets without revealing queued speech.
  const last = state.words.findLastIndex(w => visible?.has(w.id));
  const words = last === state.words.length - 1 ? state.words :
    state.words.map((w, i) => i > last ? { ...settle(w), concealed: true } : w);
  // A queued target can pass its start during red without ever reaching the screen.
  const edge = Math.min(now, revealEnd(words[last]));
  const pending = state.pending && { ...state.pending, words: state.pending.words.map(word =>
    !visible?.has(word.id) && revealStart(word) >= edge
      ? { ...settle(word), concealed: true } : word) };
  return { ...state, words, pending, beforeEdit: undefined, releaseUntil: now + RELEASE_MS };
}

function reconcile(state: OverlayPreview, projection: PartialTranscriptProjection, now: number,
  visible?: ReadonlySet<string>, final = false): OverlayPreview {
  const previous = (state.pending?.words ?? state.words).slice(-768);
  const { text, corrections, changedWords } = projection;
  const owner = state.wordOwner ?? projection.dictationId;
  const tokens = [...text.matchAll(/\P{White_Space}+/gu)];
  const plan = editPlan(text, tokens, previous, state.ordinal, corrections, changedWords);
  if (final && !plan) return state;
  // A valid silent refresh still owns the final text. Cancel any pending
  // strike whose target the final snapshot supersedes.
  if (plan?.stale || (final && !plan?.ranges.length)) {
    const words = snapshotWords(previous, projection, owner, tokens, now, plan, true, final).map(settle);
    return { ...state, text, words, pending: undefined };
  }
  const words = snapshotWords(previous, projection, owner, tokens, now, plan, visible !== undefined, final);
  if (final) state = { ...state, text };
  const ids = new Set(words.map(w => w.id));
  const strikes = state.pending?.strikes.filter(s => !s.targets.length || s.targets.some(id => ids.has(id))) ?? [];
  const retain = strikes.length > 0;
  for (const { from, to, start, end } of plan?.spans ?? []) {
    const sources = previous.slice(from, to).filter(w => !w.concealed && visible?.has(w.id)).map(w => w.id);
    if (sources.length) strikes.push({ sources, targets: words.slice(start, end).map(w => w.id) });
  }
  if (!strikes.length) return { ...state, words, pending: undefined };
  const red = new Set(strikes.flatMap(s => s.sources));
  return {
    ...state,
    words: state.words.map(w => {
      if (red.has(w.id)) return w.outgoing ? w : { ...settle(w), outgoing: true };
      if (!ids.has(w.id) && (w.outgoing || (!visible?.has(w.id) && revealEnd(w) > now))) return { ...settle(w), concealed: true };
      return w;
    }),
    pending: { words, strikes, swapAt: retain ? state.pending!.swapAt : now + RED_MS }
  };
}

/** Whether this word shows without its wipe, although its node may have started one. */
export const isShownAtOnce = (word: PreviewWord) => revealEnd(word) === 0;

function show(word: PreviewWord, now: number): PreviewWord {
  // An earlier edit that has not glowed yet is not news any more.
  if (word.awaitingGlow) word = settle(word);
  if (!word.concealed && !word.outgoing && revealEnd(word) <= now) return word;
  return { ...word, concealed: false, outgoing: false, arrivedAt: 0, revealDelayMs: 0, revealDurationMs: 0 };
}

/** Puts the saved text in place of whatever is left of the preview, also when nothing is. Words that stay keep their nodes. */
function showFinal(state: OverlayPreview & { dictationId: string }, event: Extract<EchoRuntimeEvent, { type: 'transcript_completed' }>,
  { tailStart, activation }: HostedFinal, now: number, visible?: ReadonlySet<string>): OverlayPreview | undefined {
  const { dictationId } = state;
  const text = correctionTail(event.transcript.text, { tailStart, edits: [] });
  const tokens = [...(text ?? '').matchAll(/\P{White_Space}+/gu)];
  if (!text || !tokens.length) return;
  const shown = dropUnseenEdit(state, now, visible);
  let words = (shown.pending?.words ?? shown.words).slice(-768).map(word => show(word, now));
  const ordinal = shown.ordinal + 1;
  if (text !== shown.text) {
    // The marks count against exactly the text on screen. Without that proof the words change silently.
    const corrections = event.corrections?.tailStart === tailStart ? event.corrections : undefined;
    const plan = corrections && editPlan(text, tokens, words, shown.ordinal, corrections);
    const isProven = plan && !plan.stale;
    words = snapshotWords(words, { dictationId, ordinal, text, corrections: isProven ? corrections : undefined,
      eligible: true, phase: 'active' }, shown.wordOwner ?? dictationId, tokens, now, isProven ? plan : undefined, true, true);
  }
  return { dictationId, generation: state.generation + 1, text, words, ordinal, activation,
    phase: 'visible', cleared: false, completed: true, final: 'held' };
}

export function reduceOverlayPreview(state: OverlayPreview, event: PreviewEvent, now = performance.now(),
  visible?: ReadonlySet<string>): OverlayPreview {
  if (event.type === 'preview_suppressed') {
    if (state.phase === 'fading' || (state.final ? !event.shown : state.releaseUntil !== undefined)) return clear(state);
    const beforeEdit = event.shown || !state.beforeEdit ? undefined : reduceOverlayPreview(state.beforeEdit, event, now);
    if (!active(state) && beforeEdit === state.beforeEdit) return state;
    return { ...state, beforeEdit, words: (state.pending?.words ?? state.words).map(settle), pending: undefined };
  }
  // Geometry describes the nodes from the preceding paint. A measurement
  // must never settle a target whose swap timer hasn't rendered it yet.
  if (event.type === 'preview_measured') {
    if (state.phase !== 'visible' || state.pending) return state;
    return advance(state.beforeEdit ? { ...state, beforeEdit: undefined } : state, now, visible);
  }
  // Native has yet to hear that the user let go, and may still take a while.
  if (event.type === 'preview_released') {
    return state.activation === undefined ? state : { ...dropUnseenEdit(state, now, visible), released: true };
  }
  if (event.type === 'preview_tick') return advance(state, now);
  if (event.type === 'final_settled') {
    return state.final === 'held' ? advance({ ...state, final: 'settled', releaseUntil: now + RELEASE_MS }, now, visible) : state;
  }
  if (event.type === 'error' || event.type === 'final_withdrawn') return clear(state);
  // During a recording the runtime has already put the speech back.
  if (event.type === 'correction_ended') return (state.activation ?? Infinity) <= event.activation ? clear(state) : state;
  if (event.type === 'state_changed') {
    const phase = event.snapshot.state;
    if (phase === 'idle' || phase === 'error') return clear(state);
    if (phase === 'recording' || phase === 'requesting_microphone') {
      return state.releaseUntil !== undefined || state.phase === 'fading' || state.final ? clear(state) : state;
    }
    return advance(release(state, now, visible), now);
  }
  if (event.type === 'partial_transcript_changed') {
    const projection = event.projection;
    const isNew = projection.dictationId !== state.dictationId;
    if (projection.phase !== 'active') {
      if (isNew || state.cleared) return state;
      if (projection.phase === 'cleared') return clear(state);
      return visible ? release(state, now, visible) : state;
    }
    // The local model starts over, so nothing of the Hosted draft may survive beside its text.
    if (projection.fallback) return isNew ? state : clear(state);
    if (isNew && state.dictationId && projection.ordinal !== -1) return state;
    // Another job or capture of the same dictation took over, and its ordinals count from the start.
    const restarts = !isNew && projection.ordinal === -1 && !projection.text && state.ordinal !== -1
      && (Boolean(state.final) || (state.phase !== 'fading' && state.releaseUntil === undefined));
    // Only the marked start of a replacement capture opens a preview that has been cleared.
    const reopens = !isNew && state.cleared && event.captureReplaced === true && projection.ordinal === -1 && !projection.text
      && !projection.eligible;
    if (!isNew && !restarts && !reopens && (state.final || state.released || state.cleared || state.phase === 'fading' || state.releaseUntil !== undefined ||
      projection.ordinal < state.ordinal || (projection.ordinal === state.ordinal && state.text))) return state;
    if (isNew || restarts || reopens) state = { ...emptyPreview, dictationId: projection.dictationId, generation: state.generation + 1,
      ...(reopens && { wordOwner: `${projection.dictationId}/${state.generation + 1}` }) };
    else if (state.activation !== undefined && projection.activation === undefined) state = endEdit(state);
    const beforeEdit = projection.activation === undefined ? undefined : state.beforeEdit ?? state;
    const snapshot = projection.changedWords !== undefined || projection.corrections !== undefined;
    const text = projection.eligible ? (snapshot ? projection.text : projection.text.trim()) : '';
    const canCorrect = projection.canCorrect ?? state.canCorrect;
    if (text === state.text) {
      return projection.ordinal === state.ordinal && canCorrect === state.canCorrect
        ? state : { ...state, ordinal: projection.ordinal, canCorrect, activation: projection.activation };
    }
    if (!text) state = { ...state, words: [], pending: undefined };
    else if (snapshot) {
      if (correctionTail(text, { tailStart: 0, edits: [] }) === undefined) return state;
      const valid = projection.corrections === undefined || projection.corrections?.tailStart === 0;
      state = reconcile(state, valid ? projection : { ...projection, corrections: undefined, changedWords: [] }, now, visible);
    } else {
      const suffix = text.slice(state.text.length);
      const tokens = [...suffix.matchAll(/\P{White_Space}+/gu)];
      const appended: PreviewWord[] = schedule(state.words, tokens.map(t => t[0]), state.wordOwner ?? projection.dictationId, projection.ordinal, now);
      let end = 0;
      for (const [i, token] of tokens.entries()) {
        appended[i].separator = suffix.slice(end, token.index);
        appended[i].trailing = '';
        end = token.index + token[0].length;
      }
      state = { ...state, words: [...state.words, ...appended] };
    }
    return { ...state, text, canCorrect, activation: projection.activation, beforeEdit, ordinal: projection.ordinal, phase: text ? 'visible' : 'hidden' };
  }
  if (event.type === 'transcript_completed') {
    if (!event.dictationId || event.dictationId !== state.dictationId || state.final) return state;
    if (event.hostedFinal) {
      const final = showFinal({ ...state, dictationId: event.dictationId }, event, event.hostedFinal, now, visible);
      if (final) return final;
      if (event.corrections) return reduceOverlayPreview(state, { ...event, corrections: undefined, hostedFinal: undefined }, now, visible);
    }
    if (!state.text || state.completed || state.phase === 'fading') return state;
    state = dropUnseenEdit(state, now, visible);
    // A legacy completion during capture already owns a mounted pill. Its
    // ordinary fade is safe even before the first paint (opacity stays zero).
    if (state.releaseUntil === undefined && !event.corrections && !active(state)) return fade(state, now);
    if (visible) state = release(state, now, visible);
    if (state.cleared) return state;
    if (state.releaseUntil !== undefined && now >= state.releaseUntil) return advance(state, now);
    if (event.corrections && visible) {
      const text = correctionTail(event.transcript.text, event.corrections);
      if (text && text !== state.text) {
        const final = reconcile(state, { dictationId: event.dictationId, text, ordinal: state.ordinal + 1,
          corrections: event.corrections, phase: 'active', eligible: true }, now, visible, true);
        // The finished text no longer depends on the model of the drafts.
        state = final === state ? state : { ...final, activation: undefined };
      }
    }
    return advance({ ...state, completed: true }, now);
  }
  if (event.type === 'fade_finished' && event.dictationId === state.dictationId &&
      event.generation === state.generation && state.phase === 'fading') return clear(state);
  return state;
}
