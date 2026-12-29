import { expect, test } from 'bun:test';
import type { HTMLButtonElement } from 'happy-dom';
import type { EchoRuntime, EchoRuntimeEvent, EchoSnapshot } from '../src/lib/core/types';
import { createOverlayController, initialOverlayState, overlayPresentation } from '../src/lib/ui/overlay/overlay-controller';
import { MORPH_OUTWARD_MS } from '../src/lib/ui/overlay/overlay-shell-phase';
import { resolveTonePose, TONE_COLOR, TONE_SPEED } from '../src/lib/ui/overlay/state-tone';
import { clientHarness } from './helpers/mount-svelte';

const recopied: EchoRuntimeEvent = { type: 'repeat_result', outcome: 'copied' };
const stateEvent = (state: EchoSnapshot['state']): EchoRuntimeEvent => ({
  type: 'state_changed',
  snapshot: { mode: 'desktop', state, activeProviderId: 'groq-whisper-turbo', activeShortcut: 'Fn' }
});

// The controller's notice timer uses the global timer API; this replaces it with a manual clock. With `preview` the draft
// words show and move as they do on screen.
function noticeTrace({ preview = false } = {}) {
  let now = 0, id = 0, refreshes = 0;
  const timers = new Map<number, { due: number; run: () => void }>();
  const schedule = globalThis.setTimeout, cancel = globalThis.clearTimeout;
  (globalThis as any).setTimeout = (run: () => void, delay = 0) => { timers.set(++id, { due: now + delay, run }); return id; };
  (globalThis as any).clearTimeout = (key: number) => timers.delete(key);
  const { now: realNow } = performance;
  performance.now = () => now;
  const state = initialOverlayState();
  const controller = createOverlayController(state, {
    reducedMotion: !preview, ...(preview && { previewSuppressed: () => false }), refreshPreviewWindow() { refreshes++; },
    clearTerminalStateTimer() {}, showTerminalStateTemporarily() { state.terminalStateVisible = true; }
  });
  return {
    state,
    send: (event: EchoRuntimeEvent) => controller.handleRuntimeEvent(event),
    tone: () => overlayPresentation(state).statusTone,
    refreshes: () => refreshes,
    measured: () => controller.previewMeasured(state.preview.words.map(word => word.id)),
    advance(time: number) {
      now = time;
      for (const [key, timer] of [...timers]) if (timer.due <= now) { timers.delete(key); timer.run(); }
    },
    dispose() {
      controller.dispose();
      performance.now = realNow;
      globalThis.setTimeout = schedule; globalThis.clearTimeout = cancel;
    }
  };
}

// Keep: the notice owns its own state, survives the cancelled recording's idle snapshot and yields to errors.
test('a repeat shows the violet notice through idle and clears on a new recording or an error', () => {
  for (const clearing of ['requesting_microphone', 'recording', 'error'] as const) {
    const h = noticeTrace();
    try {
      h.send(stateEvent('recording'));
      h.send(stateEvent('idle'));
      h.send(recopied);
      expect(h.state.copyNotice).toBe('Copied');
      expect(h.tone()).toBe('copied');
      h.send(stateEvent('idle'));
      expect([h.state.copyNotice, h.tone()]).toEqual(['Copied', 'copied']);
      // An older dictation still transcribing hides neither the notice nor its tone.
      h.send(stateEvent('transcribing'));
      expect([h.state.copyNotice, h.tone()]).toEqual(['Copied', 'copied']);
      if (clearing === 'error') h.send({ type: 'error', code: 'clipboard_failed', message: '' });
      else h.send(stateEvent(clearing));
      expect(h.state.copyNotice).toBe('');
      expect(h.tone()).toBe(clearing === 'error' ? 'error' : 'active');
    } finally { h.dispose(); }
  }
});

// Keep: the 2-second timer is independent of frames, restarts on a repeat and refreshes the preview window.
test('the notice clears 2 seconds after the latest repeat and refreshes the preview window', () => {
  const h = noticeTrace();
  try {
    h.send(recopied);
    const shown = h.refreshes();
    expect(shown).toBeGreaterThan(0);
    h.advance(1_500);
    h.send(recopied);
    h.advance(3_499);
    expect(h.state.copyNotice).toBe('Copied');
    h.advance(3_500);
    expect(h.state.copyNotice).toBe('');
    expect(h.tone()).toBe('idle');
    expect(h.refreshes()).toBeGreaterThan(shown);
  } finally { h.dispose(); }
});

// Keep: a repeat while the notice shows is a new notice, so the polite region's content must change
// for a screen reader to announce it again; the visible notice text stays exactly the same.
test('each repeat while the notice shows changes the announcement but not the notice text', () => {
  const h = noticeTrace();
  try {
    const announcements: string[] = [];
    for (const at of [0, 1_000, 1_500]) {
      h.advance(at);
      h.send(recopied);
      expect(h.state.copyNotice).toBe('Copied');
      expect(h.state.copyAnnouncement.trim()).toBe('Copied');
      announcements.push(h.state.copyAnnouncement);
    }
    expect(announcements[0]).toBe('Copied');
    expect(announcements[1]).not.toBe(announcements[0]);
    expect(announcements[2]).not.toBe(announcements[1]);
    h.advance(3_500);
    expect([h.state.copyNotice, h.state.copyAnnouncement]).toEqual(['', '']);
    h.send(recopied);
    expect(h.state.copyAnnouncement).toBe('Copied');
  } finally { h.dispose(); }
});

// Keep: parity pin between the tone table and the stylesheet that colours the running light.
test('the copied tone uses one violet in the halo table and the outline stylesheet', async () => {
  expect(TONE_COLOR.copied).toBe('#b26bff');
  expect(TONE_SPEED.copied).toBe(3);
  expect(resolveTonePose('copied')).toEqual({ pose: 'halo', haloMode: 'live' });
  const css = await Bun.file(new URL('../src/lib/ui/overlay/overlay-shell.css', import.meta.url)).text();
  const block = css.match(/main\[data-tone='copied'\] \{([^}]*)\}/)?.[1] ?? '';
  expect(block).toContain(`--outline-core: ${TONE_COLOR.copied};`);
  expect(css).toMatch(/main\[data-tone='copied'\]\s+\.orb-halo \{ width: 68px; height: 68px; \}/);
});

// Keep repeat feedback distinct from the manual Copy button and its result.
test('repeat shows in the pill and expanded details, independent of manual Copy', async () => {
  const idle = stateEvent('idle') as Extract<EchoRuntimeEvent, { type: 'state_changed' }>;
  const lastTranscript = { id: 'transcript-1', text: 'Dictation 1' } as EchoSnapshot['lastTranscript'];
  const newer = { id: 'transcript-2', text: 'Dictation 2' } as NonNullable<EchoSnapshot['lastTranscript']>;
  // `copy` clicks the expanded Copy button while the notice shows, with the clipboard working or failing.
  const endings = [
    { name: 'transcribing', during: [] as EchoRuntimeEvent[], copy: 'none', label: [], afterNotice: [] as string[] },
    // The older dictation lands while the notice shows and the user copies it; its success keeps
    // the button afterwards, but "Copied" ends with the notice.
    {
      name: 'newer transcript completed',
      during: [
        { ...idle, snapshot: { ...idle.snapshot, state: 'done', lastTranscript: newer } },
        { type: 'transcript_completed', transcript: newer }
      ] as EchoRuntimeEvent[],
      copy: 'succeeds', label: ['Copied'], afterNotice: ['Copy']
    },
    // A failed copy ends the notice, as a runtime error does, so the button never reads "Copied".
    { name: 'copy button fails', during: [{ ...idle, snapshot: { ...idle.snapshot, state: 'done', lastTranscript: newer } }, { type: 'transcript_completed', transcript: newer }] as EchoRuntimeEvent[], copy: 'fails', label: ['Copy'], afterNotice: ['Copy'] }
  ];
  for (const ending of endings) {
    const h = await clientHarness(new URL('../src/lib/ui/overlay/OverlayApp.svelte', import.meta.url));
    h.reduced(true);
    let listener: (event: EchoRuntimeEvent) => void = () => undefined;
    const requests: { command: string; args: any }[] = [];
    // Only the unavailable Tauri window and native runtime are simulated.
    (h.window as any).__TAURI_INTERNALS__ = {
      metadata: { currentWindow: { label: 'overlay' }, currentWebview: { label: 'overlay' } },
      invoke: async (command: string, args: unknown) => { requests.push({ command, args }); }
    };
    const runtime = {
      getSnapshot: async () => initialOverlayState().snapshot,
      subscribe(fn: typeof listener) { listener = fn; return () => undefined; },
      copyTranscript: async () => { if (ending.copy === 'fails') throw new Error('Clipboard failed'); },
      dispose() {}
    } as unknown as EchoRuntime;
    const settle = async () => { for (let i = 0; i < 20; i++) { await Promise.resolve(); h.flush(); } };
    const send = async (event: EchoRuntimeEvent) => { listener(event); h.flush(); await settle(); };
    const pill = () => h.target.querySelector('[data-preview-pill] [data-transcription-notice]')?.textContent?.trim();
    const announced = () => [...h.target.querySelectorAll('.sr-only')].map((node) => node.textContent?.trim());
    const detailButtons = () => [...h.target.querySelectorAll('.detail-actions button')].map((node) => node.textContent?.trim());
    try {
      h.mount({ createRuntime: () => runtime });
      await settle();
      await send({ ...idle, snapshot: { ...idle.snapshot, lastTranscript } });
      await send(recopied);
      expect(pill()).toBe('Copied');
      expect(h.target.querySelector('main')?.getAttribute('data-tone')).toBe('copied');
      expect(announced()).toContain('Copied');
      // A second repeat changes the polite region's content in place, so it is announced again,
      // while the pill keeps the same node and text (no flicker).
      const region = h.target.querySelector('[data-copy-announcement]');
      const pillNotice = h.target.querySelector('[data-preview-pill] [data-transcription-notice]');
      const firstAnnouncement = region?.textContent;
      expect(firstAnnouncement).toBe('Copied');
      await send(recopied);
      expect(h.target.querySelector('[data-copy-announcement]')).toBe(region);
      expect(region?.textContent).not.toBe(firstAnnouncement);
      expect(region?.textContent?.trim()).toBe('Copied');
      expect(h.target.querySelector('[data-preview-pill] [data-transcription-notice]')).toBe(pillNotice);
      expect(pill()).toBe('Copied');
      expect(pillNotice?.classList.contains('system-message')).toBe(true);
      expect(requests.filter(({ command }) => command === 'position_overlay').at(-1)?.args)
        .toMatchObject({ width: 380, height: 80 });
      h.target.querySelector<HTMLButtonElement>('.matrix-shell')!.click();
      await settle();
      expect(h.target.querySelector('main')?.classList.contains('expanded')).toBe(true);
      expect(h.target.querySelector('[data-preview-pill]')).toBeNull();
      expect(h.target.querySelector('.detail-content')?.textContent?.trim()).toBe('Copied');
      expect(detailButtons()).toEqual([]);
      await send({ ...idle, snapshot: { ...idle.snapshot, state: 'transcribing', lastTranscript } });
      expect(h.target.querySelector('.detail-content')?.textContent?.trim()).toBe('Copied');
      expect(detailButtons()).toEqual([]);
      for (const event of ending.during) await send(event);
      if (ending.copy !== 'none') {
        h.target.querySelector<HTMLButtonElement>('.detail-actions button')!.click();
        await settle();
      }
      expect([ending.name, detailButtons()]).toEqual([ending.name, ending.label]);
      // The notice is a message; a button that reads the same is not.
      if (ending.copy !== 'fails') {
        expect([...h.target.querySelectorAll('.system-message')].map((node) => [node.tagName, node.textContent])).toEqual([['P', 'Copied']]);
      }
      // Runs only the notice's 2-second timer; the harness holds every other timer.
      for (const [id, timer] of [...h.timers]) if (timer.delay === 2_000) { h.timers.delete(id); timer.fn(); }
      await settle();
      expect([ending.name, detailButtons()]).toEqual([ending.name, ending.afterNotice]);
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Mounts the intact overlay on a millisecond clock. The harness only records each timer's delay;
// this stamps every new timer with its due time and runs them in due order, so the morph's
// fallback finish (MORPH_OUTWARD_MS + 32 / MORPH_RETURN_MS + 32), the light timers and the notice's
// 2-second timer interleave as they would in a browser. Animation frames never run: they only tween the orb's colour.
async function noticeTimeline(reducedMotion: boolean) {
  const h = await clientHarness(new URL('../src/lib/ui/overlay/OverlayApp.svelte', import.meta.url));
  h.reduced(reducedMotion);
  let listener: (event: EchoRuntimeEvent) => void = () => undefined;
  const requests: { command: string; args: any }[] = [];
  // Only the unavailable Tauri window and native runtime are simulated.
  (h.window as any).__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: 'overlay' }, currentWebview: { label: 'overlay' } },
    invoke: async (command: string, args: unknown) => { requests.push({ command, args }); }
  };
  const runtime = {
    getSnapshot: async () => initialOverlayState().snapshot,
    subscribe(fn: typeof listener) { listener = fn; return () => undefined; },
    dispose() {}
  } as unknown as EchoRuntime;
  let now = -1_000;
  const due = new Map<number, number>();
  const pillTrace: [number, boolean][] = [];
  const phaseTrace: [number, string | null][] = [];
  const pill = () => h.target.querySelector('[data-preview-pill] [data-transcription-notice]')?.textContent?.trim();
  const main = () => h.target.querySelector('main')!;
  // Records each moment the "Copied" pill appears or leaves, and each morph phase change.
  const observe = () => {
    const shown = pill() === 'Copied';
    if (shown !== (pillTrace.at(-1)?.[1] ?? false)) pillTrace.push([now, shown]);
    const phase = main().getAttribute('data-morph-phase');
    if (phase !== phaseTrace.at(-1)?.[1]) phaseTrace.push([now, phase]);
  };
  const settle = async () => {
    for (let i = 0; i < 20; i++) { await Promise.resolve(); h.flush(); }
    for (const [id, timer] of h.timers) if (!due.has(id)) due.set(id, now + (timer.delay ?? 0));
    observe();
  };
  async function advance(to: number) {
    for (;;) {
      const next = [...h.timers.keys()].map((id) => [id, due.get(id)!] as const)
        .filter(([, at]) => at <= to).sort((a, b) => a[1] - b[1])[0];
      if (!next) break;
      const [id, at] = next;
      now = at;
      const timer = h.timers.get(id)!;
      h.timers.delete(id);
      timer.fn();
      h.flush();
      await settle();
    }
    now = to;
  }
  async function send(at: number, event: EchoRuntimeEvent) {
    await advance(at);
    listener(event);
    h.flush();
    await settle();
  }
  h.mount({ createRuntime: () => runtime });
  await settle();
  return {
    ...h, send, advance, pillTrace, phaseTrace, pill,
    phase: () => main().getAttribute('data-morph-phase'),
    tone: () => main().getAttribute('data-tone'),
    warning: () => h.target.querySelector('[data-recording-limit]')?.textContent?.trim(),
    warningAnnouncement: () => h.target.querySelector('[data-warning-announcement]')?.textContent?.trim() ?? '',
    // The window shape the overlay asked for last, as the native side would hold it.
    lastShape: () => ({
      position: requests.filter(({ command }) => command === 'position_overlay').at(-1)?.args,
      size: requests.filter(({ command }) => command === 'plugin:window|set_size').at(-1)?.args
    })
  };
}

// The cancelled first tap's idle snapshot reaches the overlay before the notice (the order the
// simulated runtime uses) or after it (the native order: cancel returns before the actor
// publishes idle). Times are in ms after `repeat_result`; recording begins 250 ms earlier.
const idleOrders = [
  { name: 'idle before the notice', idleAt: -10 },
  { name: 'idle 20 ms after the notice', idleAt: 20 },
  { name: 'idle 500 ms after the notice', idleAt: 500 }
];
async function recopyWithIdle(reducedMotion: boolean, idleAt: number) {
  const h = await noticeTimeline(reducedMotion);
  const events = [[-250, stateEvent('recording')], [0, recopied], [idleAt, stateEvent('idle')]] as const;
  for (const [at, event] of [...events].sort((a, b) => a[0] - b[0])) await h.send(at, event);
  return h;
}

// Keep: in every order the pill mounts as expansion starts, lands after MORPH_OUTWARD_MS + 32
// (or immediately under reduced motion) and stays until the notice ends at 2 000 ms. Before the
// fix an idle snapshot during the notice sent the pill back (returning, or resting under reduced motion).
test('the copy notice pill stays from outward expansion until the notice ends, whichever side of the notice idle arrives', async () => {
  const traces = [], expected = [];
  for (const reducedMotion of [false, true]) {
    const landsAt = reducedMotion ? 0 : MORPH_OUTWARD_MS + 32;
    for (const order of idleOrders) {
      const h = await recopyWithIdle(reducedMotion, order.idleAt);
      try {
        await h.advance(3_000);
        const landedAt = h.phaseTrace.find(([, phase]) => phase === 'landed')?.[0];
        traces.push({ reducedMotion, order: order.name, pill: h.pillTrace, landedAt });
        expected.push({ reducedMotion, order: order.name, pill: [[0, true], [2_000, false]] as [number, boolean][], landedAt: landsAt });
      } finally { await h.cleanup(); }
    }
  }
  expect(traces).toEqual(expected);
}, 60_000);

// Keep: once the notice ends in the native order, the shell and the window end where the old
// order ends: the orb resting in its compact cell, with no pill left landed and empty.
test('after the notice the native order ends in the same shell phase and window shape as the old order', async () => {
  for (const reducedMotion of [false, true]) {
    const ends = [];
    for (const order of idleOrders) {
      const h = await recopyWithIdle(reducedMotion, order.idleAt);
      try {
        await h.advance(3_000);
        ends.push({ phase: h.phase(), pill: h.target.querySelector('[data-preview-pill]') !== null, ...h.lastShape() });
      } finally { await h.cleanup(); }
    }
    expect(ends[0]).toMatchObject({ phase: 'resting', pill: false, position: { width: 80, height: 80 } });
    expect([reducedMotion, ends[1], ends[2]]).toEqual([reducedMotion, ends[0], ends[0]]);
  }
}, 60_000);

// Keep: a new recording during the notice still clears it and sends the pill back, whether or not
// the cancelled tap's idle arrived first; these are the values the controller test above pins.
test('a new recording during the notice clears it and returns the pill', async () => {
  for (const reducedMotion of [false, true]) {
    const h = await recopyWithIdle(reducedMotion, 20);
    try {
      await h.send(1_000, stateEvent('recording'));
      expect([reducedMotion, h.pill(), h.tone(), h.phase()]).toEqual([reducedMotion, undefined, 'active', reducedMotion ? 'resting' : 'returning']);
      await h.advance(1_500);
      expect(h.phase()).toBe('resting');
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Keep: the idle snapshot during the notice skips only the pill's release; the rest of its reset
// still runs. Driven from a hands-free recording in its final minute, so each field was set.
test('idle during the notice still ends hands-free, the countdown and its announcement', async () => {
  for (const reducedMotion of [false, true]) {
    const h = await noticeTimeline(reducedMotion);
    try {
      await h.send(-400, { type: 'partial_transcript_changed', projection: {
        dictationId: 'a', ordinal: -1, text: '', eligible: false, phase: 'active'
      } });
      await h.send(-390, stateEvent('recording'));
      await h.send(-380, { type: 'hands_free_changed', active: true });
      await h.send(-370, { type: 'recording_progress', intentId: 'a', sessionId: 'session-a', elapsedMs: 540_000, limitMs: 600_000 });
      expect([h.warning(), h.warningAnnouncement()]).toEqual(['Recording stops in 0:59', 'Recording stops in one minute.']);
      await h.send(0, recopied);
      await h.send(20, stateEvent('idle'));
      expect([reducedMotion, h.warning(), h.warningAnnouncement()]).toEqual([reducedMotion, undefined, '']);
      // Hands-free shows only while recording, so the next push-to-talk recording reveals it.
      await h.advance(3_000);
      await h.send(3_100, stateEvent('recording'));
      expect([reducedMotion, h.tone()]).toEqual([reducedMotion, 'active']);
    } finally { await h.cleanup(); }
  }
}, 60_000);

test.each([
  ['pasted', 'Paste shortcut sent'], ['copied', 'Copied'], ['empty', 'No transcript to repeat'],
  ['history_unavailable', 'History unavailable or changed'], ['target_unavailable', 'Can’t verify this text field'],
  ['busy', 'Repeat unavailable'], ['cancelled', 'Couldn’t confirm cancellation'],
  ['clipboard_failed', 'Clipboard unavailable or changed'], ['insertion_failed', 'Paste failed']
] as const)('repeat %s has a distinct two-second announcement through idle', (outcome, notice) => {
  const h = noticeTrace();
  try {
    h.send({ type: 'repeat_result', outcome });
    h.send(stateEvent('idle'));
    h.advance(1_999);
    expect(h.state.copyAnnouncement).toBe(notice);
    expect(h.state.copyNotice).toBe(notice);
    expect(h.tone()).toBe(['pasted', 'copied'].includes(outcome) ? 'copied' : 'error');
    h.advance(2_000);
    expect(h.state.copyAnnouncement).toBe('');
    expect(h.tone()).toBe('idle');
  } finally { h.dispose(); }
});

const heldCorrection = 'AI Correction timed out';
const completed = (id: string): EchoRuntimeEvent => ({ type: 'transcript_completed', dictationId: 'one', transcript: {
  id, text: 'Words', createdAt: '', durationMs: 1, source: 'desktop', providerId: 'groq-whisper-turbo',
  timings: { recordingMs: 1, blobReadyMs: 0, stopToTranscriptMs: 1, uploadMs: 0 },
  audio: { byteSize: 1, mimeType: 'audio/wav' }, insertionMode: 'pasted'
} });
const correction = (transcriptId = 'a', dictationId = 'one'): EchoRuntimeEvent =>
  ({ type: 'correction_notice', notice: 'timeout', transcriptId, dictationId });
const projection = (ordinal: number, text: string): EchoRuntimeEvent =>
  ({ type: 'partial_transcript_changed', projection: { dictationId: 'one', ordinal, phase: 'active', eligible: true, text } });

// Keep: a copy, an offer to recover speech and a newer result all matter more than a correction that did not happen. The
// notice waits for the first two and ends with the third. It is only for the dictation and the text on screen.
test('a correction notice yields to copy and recovery messages and to newer results', () => {
  const text = heldCorrection;
  const offer: EchoRuntimeEvent = { type: 'dictation_actions_changed', recovery: { id: 1, secondsRemaining: 30, count: 1 } };
  const started = () => {
    const h = noticeTrace();
    h.send(projection(-1, ''));
    h.send(completed('a'));
    return h;
  };
  const cases: [string, (h: ReturnType<typeof noticeTrace>) => void, string][] = [
    ['alone', h => h.send(correction()), text],
    ['another dictation', h => h.send(correction('a', 'two')), ''],
    ['an older text', h => h.send(correction('b')), ''],
    ['a copy', h => { h.send(recopied); h.send(correction()); }, ''],
    ['after the copy', h => { h.send(recopied); h.send(correction()); h.advance(2_000); }, text],
    ['an offer', h => { h.send(offer); h.send(correction()); }, ''],
    ['after the offer', h => { h.send(offer); h.send(correction()); h.send({ type: 'dictation_actions_changed' }); }, text],
    ['a newer text', h => { h.send(correction()); h.send(completed('b')); }, ''],
    ['a newer name', h => { h.send(correction()); h.send({ type: 'result_named', result: { id: 'b', sequence: 2, fallback: false } }); }, ''],
    ['its own name', h => { h.send(correction()); h.send({ type: 'result_named', result: { id: 'a', sequence: 1, fallback: false } }); }, text],
    ['a newer text while it waits', h => {
      h.send(recopied); h.send(correction()); h.send(completed('b')); h.advance(2_000);
    }, '']
  ];
  for (const [name, act, expected] of cases) {
    const h = started();
    try {
      act(h);
      expect([name, h.state.transcriptionNotice]).toEqual([name, expected]);
    } finally { h.dispose(); }
  }
});

// Keep: the user reads their text first and then why it was not corrected. The preview keeps its own time, and the notice
// has four full seconds after it.
test('a correction notice waits until the preview is gone', () => {
  const h = noticeTrace({ preview: true });
  try {
    h.send(stateEvent('recording'));
    h.send(projection(-1, ''));
    h.send(projection(0, 'Words'));
    h.measured();
    h.advance(1_000);
    h.measured();
    h.send(stateEvent('stopping'));
    h.send(stateEvent('done'));
    h.send(completed('a'));
    h.send(correction());
    expect([h.state.preview.text, h.state.transcriptionNotice]).toEqual(['Words', '']);
    let time = 1_000;
    while (h.state.preview.phase !== 'hidden') {
      expect(h.state.transcriptionNotice).toBe('');
      h.advance(time += 10);
      expect(time).toBeLessThan(5_000);
    }
    expect(h.state.transcriptionNotice).toBe(heldCorrection);
    // The native state settles without ending it.
    h.send(stateEvent('idle'));
    h.advance(time + 3_990);
    expect(h.state.transcriptionNotice).toBe(heldCorrection);
    h.advance(time + 4_000);
    expect(h.state.transcriptionNotice).toBe('');
  } finally { h.dispose(); }
});
