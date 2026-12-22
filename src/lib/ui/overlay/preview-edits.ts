import type { PreviewCorrections } from '#lib/core/types.ts';
import type { PreviewWord } from './overlay-preview';

type Span = { start: number; end: number };
const index = (n: number) => Number.isSafeInteger(n) && n >= 0;
const space = /\p{White_Space}/u;

/** Native offsets address the trailing window, never an entire long recording. */
export function correctionTail(text: string, corrections: PreviewCorrections): string | undefined {
  const start = corrections?.tailStart;
  if (typeof text !== 'string' || !index(start) || start > text.length || text.length - start > 16_384 ||
    (start && (!space.test(text[start - 1]) || space.test(text[start]) || /\p{Mark}/u.test(text[start])))) return;
  const tail = text.slice(start);
  if (new TextEncoder().encode(tail).length > 16_384 || (tail.match(/\P{White_Space}+/gu)?.length ?? 0) > 768) return;
  return tail;
}

function wordSpans(words: PreviewWord[]): Span[] {
  let end = 0;
  return words.map((word, i) => {
    const start = end + (word.separator?.length ?? (i ? 1 : 0));
    end = start + word.text.length;
    return { start, end };
  });
}

function boundary(text: string, offset: number) {
  if (offset === 0 || offset === text.length) return true;
  if (space.test(text[offset]) || (space.test(text[offset - 1]) && !/\p{Mark}/u.test(text[offset]))) return true;
  return typeof Intl.Segmenter === 'function' &&
    new Intl.Segmenter().segment(text).containing(offset)?.index === offset;
}

/** Whole source words must refer to the exact previous publication. Old
 * changedWords events have no source proof, so only qualify for blue. */
export function editPlan(text: string, tokens: RegExpExecArray[], previous: PreviewWord[], ordinal: number,
  corrections?: PreviewCorrections, legacy?: Span[]) {
  const ranges = corrections === undefined ? legacy : corrections?.edits;
  if (!Array.isArray(ranges) || ranges.length > 256) return;
  if (corrections?.baseOrdinal !== undefined && (!index(corrections.baseOrdinal) || corrections.baseOrdinal > 0xffff_ffff)) return;
  const stale = corrections !== undefined && (corrections.baseOrdinal === undefined
    ? previous.length > 0 : corrections.baseOrdinal !== ordinal);
  const source = wordSpans(previous);
  // Both sides of a verified edit as half-open word intervals.
  const spans: { from: number; to: number; start: number; end: number }[] = [];
  let cursor = 0, prior = 0, target = 0;
  for (const range of ranges) {
    if (!range || !index(range.start) || !index(range.end) || range.start < cursor ||
        range.start > range.end || range.end > text.length || !boundary(text, range.start) || !boundary(text, range.end)) return;
    cursor = range.end;
    const { fromStart, fromEnd } = range as PreviewCorrections['edits'][number];
    if (range.end > range.start && !/\P{White_Space}/u.test(text.slice(range.start, range.end))) return;
    if (!corrections || (fromStart === undefined && fromEnd === undefined)) {
      if (range.start === range.end) return;
      continue;
    }
    if (fromStart === undefined || fromEnd === undefined || !index(fromStart) || !index(fromEnd) ||
        fromStart < prior || fromEnd <= fromStart || fromEnd > 16_384 || corrections.baseOrdinal === undefined) return;
    prior = fromEnd;
    if (ordinal !== corrections.baseOrdinal) continue;
    const first = source.findIndex(s => s.start === fromStart);
    const last = source.findIndex(s => s.end === fromEnd);
    if (first < 0 || last < first) return;
    while (target < tokens.length && tokens[target].index + tokens[target][0].length <= range.start) target++;
    const start = target;
    // A source at another repeated occurrence can still have valid bounds.
    // Reject it when a stable adjacent anchor contradicts that placement.
    if (spans.at(-1)?.to !== first && previous[first - 1]?.text !== tokens[start - 1]?.[0] &&
        previous.some((word, i) => i !== first && word.text === previous[first].text)) return;
    if (range.end > range.start) {
      while (target < tokens.length && tokens[target].index < range.end) target++;
    }
    spans.push({ from: first, to: last + 1, start, end: target });
  }
  return { ranges: stale ? [] : ranges, spans, stale };
}
