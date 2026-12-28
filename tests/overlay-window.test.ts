import { expect, test } from 'bun:test';
import { OverlayWindowShapes, type OverlayPlacement, type OverlaySize } from '../src/lib/ui/overlay/overlay-window-shape';
import { emptyPreview, previewContentOffset, previewWordDelay, reduceOverlayPreview } from '../src/lib/ui/overlay/overlay-preview';
import type { EchoRuntimeEvent } from '../src/lib/core/types';

function deferred() {
  let resolve!: () => void;
  const promise = new Promise<void>((done) => { resolve = done; });
  return { promise, resolve };
}

function harness() {
  const requests: unknown[] = [];
  const errors: string[] = [];
  const states: { expanded: boolean; previewReady: boolean; warningReady: boolean; placement: number | undefined }[] = [];
  let pause: { step: string; gate: ReturnType<typeof deferred>; entered: ReturnType<typeof deferred> } | undefined;
  let failure: string | undefined;
  async function request(step: string, value?: unknown) {
    requests.push([step, value]);
    if (pause?.step === step) {
      const { gate, entered } = pause;
      pause = undefined;
      entered.resolve();
      await gate.promise;
    }
    if (failure === step) {
      failure = undefined;
      throw new Error(`${step} failed`);
    }
  }
  const shapes = new OverlayWindowShapes({
    onChanged: (state) => states.push(state),
    onError: (message) => errors.push(message)
  });
  const native = {
    setSize: (size: OverlaySize) => request('size', size),
    position: (placement: OverlayPlacement) => request('position', placement),
    show: () => request('show')
  };
  return {
    shapes, requests, errors, states,
    initialize: (resumed = false) => shapes.initialize(native, resumed),
    pause(step: string) {
      const gate = deferred();
      const entered = deferred();
      pause = { step, gate, entered };
      return Object.assign(gate.resolve, { entered: entered.promise });
    },
    fail(step: string) { failure = step; }
  };
}

function shapeRequests(width: number, height: number, sourceCellOffset = { x: 0, y: 0 }, keepCell = true) {
  return [
    ['size', { width, height }],
    ['position', { width, height, bottomGap: 0, keepCell, sourceCellOffset }],
    ['show', undefined]
  ];
}

test('resumed initialization keeps the current cell and atRest tracks compact settled geometry', async () => {
  const fresh = harness();
  expect(fresh.shapes.atRest).toBe(false);
  const releaseInit = fresh.pause('size');
  const starting = fresh.initialize();
  await releaseInit.entered;
  expect(fresh.shapes.atRest).toBe(false);
  releaseInit();
  await starting;
  expect(fresh.requests).toEqual(shapeRequests(80, 80, { x: 0, y: 0 }, false));
  expect(fresh.shapes.atRest).toBe(true);

  const releasePreview = fresh.pause('position');
  const growing = fresh.shapes.setPreview(true);
  await releasePreview.entered;
  expect(fresh.shapes.atRest).toBe(false);
  releasePreview();
  await growing;
  expect(fresh.shapes.atRest).toBe(false);

  await fresh.shapes.setExpanded(true);
  expect(fresh.shapes.atRest).toBe(false);
  await fresh.shapes.setExpanded(false);
  expect(fresh.shapes.atRest).toBe(false);

  const releaseCompact = fresh.pause('show');
  const shrinking = fresh.shapes.setPreview(false);
  await releaseCompact.entered;
  expect(fresh.shapes.atRest).toBe(false);
  releaseCompact();
  await shrinking;
  expect(fresh.shapes.atRest).toBe(true);

  const resumed = harness();
  await resumed.initialize(true);
  expect(resumed.requests).toEqual(shapeRequests(80, 80, { x: 0, y: 0 }, true));
  expect(resumed.shapes.atRest).toBe(true);
});

test('user loop: three chunks, timed reveals, expand/collapse, reduced motion, fade and cancel', async () => {
  const h = harness();
  let preview = emptyPreview;
  let now = 1000;
  async function send(event: EchoRuntimeEvent | { type: 'fade_finished'; dictationId: string; generation: number }) {
    preview = reduceOverlayPreview(preview, event, now);
    await h.shapes.setPreview(Boolean(preview.text));
  }
  function partial(phase: 'active' | 'cleared' = 'active', ordinal = 0, text = 'words'): EchoRuntimeEvent {
    return { type: 'partial_transcript_changed', projection: {
      dictationId: 'a', ordinal, text: phase === 'active' ? text : '', eligible: true, phase
    } };
  }
  const complete: EchoRuntimeEvent = { type: 'transcript_completed', dictationId: 'a', transcript: {} as never };
  await h.initialize();
  await send(partial());
  expect(h.shapes.previewReady).toBe(true);
  const firstWords = preview.words;
  expect(previewWordDelay(firstWords[0], now)).toBe(0);
  expect(previewWordDelay(firstWords[0], now + 80)).toBeNull();
  now = 2000;
  await send(partial('active', 1, 'words fill the second row'));
  expect(preview.words[0]).toBe(firstWords[0]);
  expect(preview.words.slice(1).map((word) => word.revealDelayMs)).toEqual([0, 60, 108, 192]);
  now = 3000;
  await send(partial('active', 2, 'words fill the second row and a third chunk pushes older rows away'));
  const thirdWords = preview.words;
  const rows = thirdWords.map((word, i) => ({
    bottom: (Math.floor(i / 5) + 1) * 17.5,
    revealAt: word.arrivedAt + word.revealDelayMs
  }));
  expect(previewContentOffset(rows, 35, now)).toBe(0);
  expect(previewContentOffset(rows, 35, now + 299)).toBe(0);
  expect(previewContentOffset(rows, 35, now + 300)).toBe(-17.5);
  expect(previewContentOffset(rows, 35, now, true)).toBe(-17.5);
  await h.shapes.setExpanded(true);
  expect(h.shapes.previewReady).toBe(false);
  expect(h.shapes.placement).toBeUndefined();
  now = 5000;
  await h.shapes.setExpanded(false);
  expect(h.shapes.previewReady).toBe(true);
  expect(preview.words).toBe(thirdWords);
  expect(preview.words.every((word) => previewWordDelay(word, now) === null)).toBe(true);
  expect(previewContentOffset(rows, 35, now)).toBe(-17.5);
  expect(previewWordDelay(thirdWords.at(-1)!, 3000, true)).toBeNull();
  await send(complete);
  expect(preview.words).toBe(thirdWords);
  expect(preview.phase).toBe('fading');
  expect(h.shapes.previewReady).toBe(true);
  expect(h.requests).toHaveLength(12);
  await send({ type: 'fade_finished', dictationId: 'a', generation: preview.generation });
  expect(h.shapes.previewReady).toBe(false);

  preview = emptyPreview;
  await send(partial());
  await h.shapes.setExpanded(true);
  expect(h.shapes.previewReady).toBe(false);
  await h.shapes.setExpanded(false);
  expect(h.shapes.previewReady).toBe(true);
  await send(partial('cleared'));

  preview = emptyPreview;
  const release = h.pause('size');
  const appearing = send(partial());
  await release.entered;
  expect(h.shapes.previewReady).toBe(false);
  const canceling = send(partial('cleared'));
  release();
  await Promise.all([appearing, canceling]);
  expect(h.shapes.previewReady).toBe(false);
  expect(h.requests).toEqual([
    ...shapeRequests(80, 80, { x: 0, y: 0 }, false),
    ...shapeRequests(380, 80),
    ...shapeRequests(380, 210, { x: 150, y: 0 }),
    ...shapeRequests(380, 80, { x: 150, y: 130 }),
    ...shapeRequests(80, 80, { x: 150, y: 0 }),
    ...shapeRequests(380, 80),
    ...shapeRequests(380, 210, { x: 150, y: 0 }),
    ...shapeRequests(380, 80, { x: 150, y: 130 }),
    ...shapeRequests(80, 80, { x: 150, y: 0 }),
    ...shapeRequests(380, 80),
    ...shapeRequests(80, 80, { x: 150, y: 0 })
  ]);
});

test.each(['size', 'position', 'show'])('preview waits for %s and placement completion', async (step) => {
  const h = harness();
  await h.initialize();
  const release = h.pause(step);
  const resizing = h.shapes.setPreview(true);
  await release.entered;
  expect(h.shapes.previewReady).toBe(false);
  release();
  await resizing;
  expect(h.shapes.previewReady).toBe(true);
});

test('latest details request wins while startup or preview resizing is pending', async () => {
  const h = harness();
  const releaseStartup = h.pause('size');
  const startup = h.initialize();
  await releaseStartup.entered;
  const text = h.shapes.setPreview(true);
  const expand = h.shapes.setExpanded(true);
  releaseStartup();
  await Promise.all([startup, text, expand]);
  expect(h.requests).toEqual([...shapeRequests(80, 80, { x: 0, y: 0 }, false), ...shapeRequests(380, 210)]);
  expect(h.shapes.expanded).toBe(true);
  const releaseCollapse = h.pause('position');
  const collapse = h.shapes.setExpanded(false);
  await releaseCollapse.entered;
  const reexpand = h.shapes.setExpanded(true);
  const latestCollapse = h.shapes.setExpanded(false);
  releaseCollapse();
  await Promise.all([collapse, reexpand, latestCollapse]);
  expect(h.requests.slice(6)).toEqual(shapeRequests(380, 80, { x: 150, y: 130 }));
  expect(h.shapes.previewReady).toBe(true);
});

test.each(['size', 'position', 'show'])('%s failure hides preview, reports error, and allows retry', async (step) => {
  const h = harness();
  await h.initialize();
  h.fail(step);
  await h.shapes.setPreview(true);
  expect(h.shapes.previewReady).toBe(false);
  expect(h.errors).toEqual([`${step} failed`]);
  await h.shapes.setPreview(true);
  expect(h.shapes.previewReady).toBe(true);
  expect(h.requests.slice(-3)).toEqual(shapeRequests(380, 80,
    step === 'show' ? { x: 150, y: 0 } : { x: 0, y: 0 }));
});

test.each(['size', 'position', 'show'])('startup %s failure remembers only completed placement', async (step) => {
  const h = harness();
  h.fail(step);
  await h.initialize();
  await h.shapes.setPreview(true);
  expect(h.requests.slice(-3)).toEqual(shapeRequests(380, 80, { x: 0, y: 0 }, step === 'show'));
  expect(h.shapes.previewReady).toBe(true);
});

test.each(['size', 'position', 'show'])('%s failure rolls back expansion, restores the orb, and allows retry', async (step) => {
  const h = harness();
  await h.initialize();
  h.fail(step);
  await h.shapes.setExpanded(true);
  expect(h.shapes.expanded).toBe(false);
  expect(h.requests.slice(-3)).toEqual(shapeRequests(80, 80,
    step === 'show' ? { x: 150, y: 130 } : { x: 0, y: 0 }));
  expect(h.errors).toEqual([`${step} failed`]);
  await h.shapes.setExpanded(true);
  expect(h.shapes.expanded).toBe(true);
  expect(h.requests.slice(-3)).toEqual(shapeRequests(380, 210));
});

test('failed expansion restores retained preview text', async () => {
  const h = harness();
  await h.initialize();
  await h.shapes.setPreview(true);
  h.fail('size');
  await h.shapes.setExpanded(true);
  expect(h.shapes.expanded).toBe(false);
  expect(h.shapes.previewReady).toBe(true);
  expect(h.requests.slice(-3)).toEqual(shapeRequests(380, 80, { x: 150, y: 0 }));
});

test('cancellation during a failing resize still reconciles compact', async () => {
  const h = harness();
  await h.initialize();
  const release = h.pause('size');
  h.fail('size');
  const resizing = h.shapes.setPreview(true);
  await release.entered;
  const canceling = h.shapes.setPreview(false);
  release();
  await Promise.all([resizing, canceling]);
  expect(h.requests.slice(-3)).toEqual(shapeRequests(80, 80));
  expect(h.errors).toEqual(['size failed']);
  expect(h.shapes.previewReady).toBe(false);
});

test('text before native initialization is retained and duplicate text does not resize again', async () => {
  const h = harness();
  await h.shapes.setPreview(true);
  expect(h.shapes.previewReady).toBe(false);
  await h.initialize();
  await h.shapes.setPreview(true);
  expect(h.requests).toEqual(shapeRequests(380, 80, { x: 0, y: 0 }, false));
  expect(h.shapes.previewReady).toBe(true);
});

test('a shape change immediately after a settled no-op still resizes', async () => {
  const h = harness();
  await h.initialize();
  const noop = h.shapes.setPreview(false);
  const text = h.shapes.setPreview(true);
  await Promise.all([noop, text]);
  expect(h.requests).toEqual([...shapeRequests(80, 80, { x: 0, y: 0 }, false), ...shapeRequests(380, 80)]);
  expect(h.shapes.previewReady).toBe(true);
});

test('a request queued at geometry commit is reconciled before its promise settles', async () => {
  const sizes: OverlaySize[] = [];
  let latest: Promise<void> | undefined;
  const shapes = new OverlayWindowShapes({
    onError: (message) => { throw new Error(message); },
    onChanged: ({ previewReady }) => {
      if (previewReady) queueMicrotask(() => { latest = shapes.setExpanded(true); });
    }
  });
  await shapes.initialize({
    async setSize(size) { sizes.push(size); },
    async position() {},
    async show() {}
  });
  await shapes.setPreview(true);
  await latest;
  expect(sizes).toEqual([
    { width: 80, height: 80 }, { width: 380, height: 80 }, { width: 380, height: 210 }
  ]);
});

test('synchronous native failure releases the worker so the next request can retry', async () => {
  const errors: string[] = [];
  const sizes: OverlaySize[] = [];
  let fail = true;
  const shapes = new OverlayWindowShapes({
    onChanged: () => undefined,
    onError: (message) => errors.push(message)
  });
  await shapes.setPreview(true);
  await shapes.initialize({
    setSize(size) {
      if (fail) throw new Error('synchronous resize failure');
      sizes.push(size);
      return Promise.resolve();
    },
    async position() {},
    async show() {}
  });
  expect(shapes.previewReady).toBe(false);
  fail = false;
  await shapes.setPreview(true);
  expect(errors).toEqual(['synchronous resize failure']);
  expect(sizes).toEqual([{ width: 380, height: 80 }]);
  expect(shapes.previewReady).toBe(true);
});

test.each(['size', 'position', 'show'])('preview to warning and back keeps previewReady through %s and gates warningReady on commit', async (step) => {
  const h = harness();
  await h.initialize();
  await h.shapes.setPreview(true);
  expect(h.shapes.previewReady).toBe(true);
  expect(h.shapes.warningReady).toBe(false);
  // The pill stays ready during a resize, but nothing that was seen in the old window counts for the new one.
  const first = h.shapes.placement;
  expect(first).toBeNumber();
  h.states.length = 0;

  const releaseWarning = h.pause(step);
  const toWarning = h.shapes.setWarning(true);
  await releaseWarning.entered;
  expect([h.shapes.placement, h.states.at(-1)?.placement]).toEqual([undefined, undefined]);
  expect(h.shapes.previewReady).toBe(true);
  expect(h.shapes.warningReady).toBe(false);
  releaseWarning();
  await toWarning;
  expect(h.shapes.previewReady).toBe(true);
  expect(h.shapes.warningReady).toBe(true);
  expect(h.states.every((state) => state.previewReady)).toBe(true);
  expect(h.states.slice(0, -1).every((state) => !state.warningReady)).toBe(true);
  expect(h.states.at(-1)?.warningReady).toBe(true);
  const second = h.states.at(-1)?.placement;
  expect(second).toBeGreaterThan(first!);

  h.states.length = 0;
  const releasePreview = h.pause(step);
  const toPreview = h.shapes.setWarning(false);
  await releasePreview.entered;
  expect(h.shapes.previewReady).toBe(true);
  expect(h.shapes.warningReady).toBe(false);
  releasePreview();
  await toPreview;
  expect(h.shapes.previewReady).toBe(true);
  expect(h.shapes.warningReady).toBe(false);
  expect(h.states.every((state) => state.previewReady && !state.warningReady)).toBe(true);
  expect(h.states.at(-1)?.placement).toBeGreaterThan(second!);
  expect(h.requests.slice(-6)).toEqual([
    ...shapeRequests(380, 144, { x: 150, y: 0 }),
    ...shapeRequests(380, 80, { x: 150, y: 64 })
  ]);
});

test('a warning from compact resizes directly to 380x144 in one resize and returns to compact in one resize', async () => {
  const h = harness();
  await h.initialize();
  const release = h.pause('position');
  const growing = Promise.all([h.shapes.setPreview(true), h.shapes.setWarning(true)]);
  await release.entered;
  expect(h.shapes.previewReady).toBe(false);
  expect(h.shapes.warningReady).toBe(false);
  release();
  await growing;
  expect(h.shapes.previewReady).toBe(true);
  expect(h.shapes.warningReady).toBe(true);
  expect(h.shapes.atRest).toBe(false);
  await Promise.all([h.shapes.setPreview(false), h.shapes.setWarning(false)]);
  expect(h.shapes.previewReady).toBe(false);
  expect(h.shapes.warningReady).toBe(false);
  expect(h.shapes.atRest).toBe(true);
  expect(h.requests).toEqual([
    ...shapeRequests(80, 80, { x: 0, y: 0 }, false),
    ...shapeRequests(380, 144, { x: 0, y: 0 }),
    ...shapeRequests(80, 80, { x: 150, y: 64 })
  ]);
});

test.each(['size', 'position', 'show'])('%s failure between preview and warning clears readiness, reports error, and allows retry', async (step) => {
  const h = harness();
  await h.initialize();
  await h.shapes.setPreview(true);
  h.fail(step);
  await h.shapes.setWarning(true);
  expect(h.shapes.previewReady).toBe(false);
  expect(h.shapes.warningReady).toBe(false);
  expect(h.shapes.placement).toBeUndefined();
  expect(h.errors).toEqual([`${step} failed`]);
  await h.shapes.setWarning(true);
  expect(h.shapes.previewReady).toBe(true);
  expect(h.shapes.warningReady).toBe(true);
  expect(h.requests.slice(-3)).toEqual(shapeRequests(380, 144,
    step === 'show' ? { x: 150, y: 64 } : { x: 150, y: 0 }));

  h.fail(step);
  await h.shapes.setWarning(false);
  expect(h.shapes.previewReady).toBe(false);
  expect(h.shapes.warningReady).toBe(false);
  expect(h.errors).toEqual([`${step} failed`, `${step} failed`]);
  await h.shapes.setWarning(false);
  expect(h.shapes.previewReady).toBe(true);
  expect(h.shapes.warningReady).toBe(false);
  expect(h.requests.slice(-3)).toEqual(shapeRequests(380, 80,
    step === 'show' ? { x: 150, y: 0 } : { x: 150, y: 64 }));
});

test('correction hold keeps the preview cell when a countdown ends and reverses return without resizing', async () => {
  const h = harness();
  await h.initialize();
  await h.shapes.setPreview(true);
  await h.shapes.setWarning(true);
  const start = h.requests.length;
  const initial = reduceOverlayPreview(emptyPreview, { type: 'partial_transcript_changed', projection: {
    dictationId: 'a', ordinal: 0, phase: 'active', text: 'git', eligible: true, canCorrect: true
  } }, 0);
  const seen = new Set([initial.words[0].id]);
  const held = reduceOverlayPreview(initial, { type: 'state_changed', snapshot: { state: 'stopping' } } as EchoRuntimeEvent, 500, seen);
  await h.shapes.setPreview(Boolean(held.text));
  await h.shapes.setWarning(false);
  expect(h.requests.slice(start)).toEqual(shapeRequests(380, 80, { x: 150, y: 64 }));
  const expiring = reduceOverlayPreview(held, { type: 'preview_tick' }, 2500, seen);
  expect(expiring.phase).toBe('fading');
  const next = reduceOverlayPreview(expiring, { type: 'partial_transcript_changed', projection: {
    dictationId: 'b', ordinal: -1, phase: 'active', text: 'next recording', eligible: true
  } }, 2600, seen);
  await h.shapes.setPreview(Boolean(next.text));
  expect(h.requests).toHaveLength(start + 3);
  expect(h.shapes.previewReady).toBe(true);
});
