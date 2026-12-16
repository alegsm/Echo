export const STYLE_CACHE_FLUSH_FAMILY = 'echo-style-cache-flush';
export const STYLE_CACHE_FLUSH_SOURCE = 'local("Helvetica")';
export const STYLE_CACHE_FLUSH_HOLD_MS = 300;

type StyleCacheFontSet = {
  add?(face: FontFace): unknown;
  delete?(face: FontFace): unknown;
};

type ResolvedStyleCacheFontSet = {
  add(face: FontFace): unknown;
  delete(face: FontFace): unknown;
};

type StyleCacheFontFaceConstructor = new (family: string, source: string) => FontFace;

export type StyleCacheDocument = {
  fonts?: StyleCacheFontSet | null;
  defaultView?: { FontFace?: StyleCacheFontFaceConstructor } | null;
};

type DocumentFlushState = {
  face?: FontFace;
  fonts?: ResolvedStyleCacheFontSet;
  timer?: ReturnType<typeof setTimeout>;
  pending: boolean;
};

const flushStates = new WeakMap<StyleCacheDocument, DocumentFlushState>();

function deletePendingFace(state: DocumentFlushState): void {
  if (!state.pending) return;
  state.pending = false;
  const fonts = state.fonts;
  const face = state.face;
  state.fonts = undefined;
  if (!fonts || !face) return;
  try {
    fonts.delete(face);
  } catch {
    // Best-effort cache flush probe: never throw to callers.
  }
}

/**
 * Adds a single reused unused FontFace to `doc.fonts` and deletes it 300 ms later
 * so WebKit drops retained Style::MatchedDeclarationsCache entries.
 * Never calls `load()`, never throws, and ignores requests while a flush is pending.
 */
export function flushStyleCache(doc: StyleCacheDocument): void {
  let state = flushStates.get(doc);
  if (state?.pending) return;

  let fonts: StyleCacheFontSet | null | undefined;
  let FontFaceCtor: StyleCacheFontFaceConstructor | undefined;
  try {
    fonts = doc.fonts;
    FontFaceCtor = doc.defaultView?.FontFace ?? globalThis.FontFace;
  } catch {
    return;
  }
  if (!fonts || typeof fonts.add !== 'function' || typeof fonts.delete !== 'function') return;
  const fontSet = fonts as ResolvedStyleCacheFontSet;

  if (!state) {
    state = { pending: false };
    flushStates.set(doc, state);
  }

  if (!state.face) {
    if (typeof FontFaceCtor !== 'function') return;
    try {
      state.face = new FontFaceCtor(STYLE_CACHE_FLUSH_FAMILY, STYLE_CACHE_FLUSH_SOURCE);
    } catch {
      return;
    }
  }

  try {
    fontSet.add(state.face);
  } catch {
    return;
  }

  state.pending = true;
  state.fonts = fontSet;
  state.timer = setTimeout(() => {
    state.timer = undefined;
    deletePendingFace(state);
  }, STYLE_CACHE_FLUSH_HOLD_MS);
}

/** Cancels any pending delete timer for `doc` and deletes the probe face if it is still added. */
export function cancelStyleCacheFlush(doc: StyleCacheDocument): void {
  const state = flushStates.get(doc);
  if (!state) return;
  if (state.timer !== undefined) {
    clearTimeout(state.timer);
    state.timer = undefined;
  }
  deletePendingFace(state);
}
