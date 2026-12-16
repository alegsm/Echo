import { expect, test } from 'bun:test';
import {
  STYLE_CACHE_FLUSH_FAMILY,
  STYLE_CACHE_FLUSH_HOLD_MS,
  STYLE_CACHE_FLUSH_SOURCE,
  cancelStyleCacheFlush,
  flushStyleCache,
  type StyleCacheDocument
} from '../src/lib/ui/overlay/style-cache-flush';

// Substitute unavailable browser FontFace/FontFaceSet and deterministic timers (code-health Tests 8).
function withFakeTimers<T>(run: (timers: {
  pending: Map<number, { fn: () => void; delay: number }>;
  fireAll: () => void;
}) => T): T {
  const originalSetTimeout = globalThis.setTimeout;
  const originalClearTimeout = globalThis.clearTimeout;
  const pending = new Map<number, { fn: () => void; delay: number }>();
  let nextId = 1;
  (globalThis as any).setTimeout = (fn: () => void, delay: number) => {
    const id = nextId++;
    pending.set(id, { fn, delay });
    return id;
  };
  (globalThis as any).clearTimeout = (id: number) => {
    pending.delete(id);
  };
  try {
    return run({
      pending,
      fireAll() {
        const entries = [...pending.entries()];
        pending.clear();
        for (const [, entry] of entries) entry.fn();
      }
    });
  } finally {
    globalThis.setTimeout = originalSetTimeout;
    globalThis.clearTimeout = originalClearTimeout;
  }
}

function createFontDoubles() {
  const created: FakeFontFace[] = [];
  let loadCalls = 0;
  class FakeFontFace {
    readonly family: string;
    readonly source: string;
    constructor(family: string, source: string) {
      this.family = family;
      this.source = source;
      created.push(this);
    }
    load() {
      loadCalls++;
      return Promise.resolve(this);
    }
  }
  const events: { op: 'add' | 'delete'; face: unknown }[] = [];
  const active = new Set<unknown>();
  const fonts = {
    add(this: unknown, face: unknown) {
      if (this !== fonts) throw new TypeError('Illegal invocation');
      events.push({ op: 'add', face });
      active.add(face);
      return this;
    },
    delete(this: unknown, face: unknown) {
      if (this !== fonts) throw new TypeError('Illegal invocation');
      events.push({ op: 'delete', face });
      return active.delete(face);
    }
  };
  const doc: StyleCacheDocument = {
    fonts: fonts as any,
    defaultView: { FontFace: FakeFontFace as any }
  };
  return { doc, fonts, created, events, active, loadCalls: () => loadCalls, FakeFontFace };
}

test('flushStyleCache adds one probe FontFace, deletes it 300 ms later, reuses it across flushes and never loads', () => {
  withFakeTimers(({ pending, fireAll }) => {
    const first = createFontDoubles();
    const second = createFontDoubles();

    flushStyleCache(first.doc);
    expect(first.created).toHaveLength(1);
    expect(first.created[0].family).toBe(STYLE_CACHE_FLUSH_FAMILY);
    expect(first.created[0].source).toBe(STYLE_CACHE_FLUSH_SOURCE);
    expect(first.loadCalls()).toBe(0);
    expect(first.events).toEqual([{ op: 'add', face: first.created[0] }]);
    expect(first.active.has(first.created[0])).toBe(true);
    expect([...pending.values()].map((t) => t.delay)).toEqual([STYLE_CACHE_FLUSH_HOLD_MS]);

    // A second request while pending does not add again or schedule a second timer.
    flushStyleCache(first.doc);
    expect(first.created).toHaveLength(1);
    expect(first.events).toHaveLength(1);
    expect(pending.size).toBe(1);

    // After 300 ms, the same face is deleted.
    fireAll();
    expect(first.events).toEqual([
      { op: 'add', face: first.created[0] },
      { op: 'delete', face: first.created[0] }
    ]);
    expect(first.active.size).toBe(0);
    expect(pending.size).toBe(0);

    // Repeated flushes on the same document reuse the single FontFace instance.
    for (let i = 0; i < 4; i++) {
      flushStyleCache(first.doc);
      fireAll();
    }
    expect(first.created).toHaveLength(1);
    expect(first.loadCalls()).toBe(0);
    expect(first.events).toHaveLength(10);
    expect(first.events.every((event) => event.face === first.created[0])).toBe(true);

    // Another document gets its own single FontFace instance.
    flushStyleCache(second.doc);
    expect(second.created).toHaveLength(1);
    expect(second.created[0]).not.toBe(first.created[0]);
    fireAll();
    expect(second.active.size).toBe(0);
  });
});

test('cancelStyleCacheFlush cancels a pending delete timer, deletes the added face and is safe when idle', () => {
  withFakeTimers(({ pending }) => {
    const { doc, created, events, active } = createFontDoubles();

    // Safe before any flush.
    expect(() => cancelStyleCacheFlush(doc)).not.toThrow();

    flushStyleCache(doc);
    expect(pending.size).toBe(1);
    expect(active.size).toBe(1);

    cancelStyleCacheFlush(doc);
    expect(pending.size).toBe(0);
    expect(active.size).toBe(0);
    expect(events).toEqual([
      { op: 'add', face: created[0] },
      { op: 'delete', face: created[0] }
    ]);

    // Second cancel does not delete again.
    cancelStyleCacheFlush(doc);
    expect(events).toHaveLength(2);

    // Document can still flush again later, reusing the same FontFace.
    flushStyleCache(doc);
    expect(created).toHaveLength(1);
    expect(pending.size).toBe(1);
    cancelStyleCacheFlush(doc);
    expect(pending.size).toBe(0);
    expect(active.size).toBe(0);
  });
});

test('flushStyleCache and cancelStyleCacheFlush no-op without throwing when APIs are missing or throw', () => {
  const originalFontFace = Object.getOwnPropertyDescriptor(globalThis, 'FontFace');
  Object.defineProperty(globalThis, 'FontFace', { configurable: true, writable: true, value: undefined });
  try {
    withFakeTimers(({ pending, fireAll }) => {
      const fakeCtor = class {
        constructor(public family: string, public source: string) {}
      } as any;

      // Missing fonts, FontFace, add, or delete.
      const cases: StyleCacheDocument[] = [
        {},
        { fonts: null, defaultView: { FontFace: fakeCtor } },
        { fonts: { add() {} } as any, defaultView: { FontFace: fakeCtor } },
        { fonts: { delete() {} } as any, defaultView: { FontFace: fakeCtor } },
        { fonts: { add() {}, delete() {} }, defaultView: {} },
        {
          get fonts(): never {
            throw new Error('fonts getter failed');
          }
        },
        {
          fonts: { add() {}, delete() {} },
          defaultView: {
            FontFace: class {
              constructor() {
                throw new Error('ctor failed');
              }
            } as any
          }
        },
        {
          fonts: {
            add() {
              throw new Error('add failed');
            },
            delete() {}
          },
          defaultView: { FontFace: fakeCtor }
        }
      ];

      for (const doc of cases) {
        expect(() => flushStyleCache(doc)).not.toThrow();
        expect(pending.size).toBe(0);
      }

      // Throwing delete during timer does not throw and clears pending state for later flushes.
      let deleteCalls = 0;
      let shouldThrowDelete = true;
      const throwingDeleteDoc: StyleCacheDocument = {
        fonts: {
          add() {},
          delete() {
            deleteCalls++;
            if (shouldThrowDelete) throw new Error('delete failed');
          }
        },
        defaultView: { FontFace: fakeCtor }
      };
      expect(() => flushStyleCache(throwingDeleteDoc)).not.toThrow();
      expect(pending.size).toBe(1);
      expect(() => fireAll()).not.toThrow();
      expect(deleteCalls).toBe(1);

      // Throwing delete during cancelStyleCacheFlush also does not throw and clears pending state.
      expect(() => flushStyleCache(throwingDeleteDoc)).not.toThrow();
      expect(pending.size).toBe(1);
      expect(() => cancelStyleCacheFlush(throwingDeleteDoc)).not.toThrow();
      expect(pending.size).toBe(0);
      expect(deleteCalls).toBe(2);

      // Subsequent flush recovers cleanly once delete succeeds.
      shouldThrowDelete = false;
      flushStyleCache(throwingDeleteDoc);
      fireAll();
      expect(deleteCalls).toBe(3);
    });
  } finally {
    if (originalFontFace) Object.defineProperty(globalThis, 'FontFace', originalFontFace);
    else Reflect.deleteProperty(globalThis, 'FontFace');
  }
});
