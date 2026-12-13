import { expect, test } from 'bun:test';
import type { HTMLButtonElement } from 'happy-dom';
import type { EchoRuntime, EchoRuntimeEvent, EchoSnapshot } from '../src/lib/core/types';
import { createOverlayController, initialOverlayState, overlayPresentation } from '../src/lib/ui/overlay/overlay-controller';
import { MORPH_MS } from '../src/lib/ui/overlay/overlay-shell-phase';
import { resolveTonePose, TONE_COLOR, TONE_SPEED } from '../src/lib/ui/overlay/state-tone';
import { clientHarness } from './helpers/mount-svelte';
import { sourcePath } from './helpers/render-svelte';

// The intact overlay with Debug log on, as committed settings turn it on in the real runtime.
const loggedOverlay = () => clientHarness(`<script>
  import OverlayApp from '${sourcePath('src/lib/ui/overlay/OverlayApp.svelte')}';
  import { setNativeDebugLoggingEnabled } from '${sourcePath('src/lib/runtime/debug-logging.ts')}';
  let props = $props();
  setNativeDebugLoggingEnabled(true);
</script><OverlayApp {...props} />`);
const errorRecords = (requests: { command: string; args: any }[]) => requests
  .filter(({ command, args }) => command === 'record_diagnostic_event' && args.request.area === 'overlay')
  .map(({ args }) => [args.request.event, args.request.fields]);

const recopied: EchoRuntimeEvent = { type: 'transcript_recopied' };
const stateEvent = (state: EchoSnapshot['state']): EchoRuntimeEvent => ({
  type: 'state_changed',
  snapshot: { mode: 'desktop', state, activeProviderId: 'groq-whisper-turbo', activeShortcut: 'Fn' }
});

// The controller's notice timer uses the global timer API; this replaces it with a manual clock.
function noticeTrace() {
  let now = 0, id = 0, refreshes = 0;
  const timers = new Map<number, { due: number; run: () => void }>();
  const schedule = globalThis.setTimeout, cancel = globalThis.clearTimeout;
  (globalThis as any).setTimeout = (run: () => void, delay = 0) => { timers.set(++id, { due: now + delay, run }); return id; };
  (globalThis as any).clearTimeout = (key: number) => timers.delete(key);
  const state = initialOverlayState();
  const controller = createOverlayController(state, {
    reducedMotion: true, refreshPreviewWindow() { refreshes++; },
    clearTerminalStateTimer() {}, showTerminalStateTemporarily() { state.terminalStateVisible = true; }
  });
  return {
    state,
    send: (event: EchoRuntimeEvent) => controller.handleRuntimeEvent(event),
    tone: () => overlayPresentation(state).statusTone,
    refreshes: () => refreshes,
    advance(time: number) {
      now = time;
      for (const [key, timer] of [...timers]) if (timer.due <= now) { timers.delete(key); timer.run(); }
    },
    dispose() {
      controller.dispose();
      globalThis.setTimeout = schedule; globalThis.clearTimeout = cancel;
    }
  };
}

// Keep: the notice owns its own state, survives the cancelled recording's idle snapshot and yields to errors.
test('a re-copy shows the violet notice through idle and clears on a new recording or an error', () => {
  for (const clearing of ['requesting_microphone', 'recording', 'error'] as const) {
    const h = noticeTrace();
    try {
      h.send(stateEvent('recording'));
      h.send(stateEvent('idle'));
      h.send(recopied);
      expect(h.state.copyNotice).toBe('Copied latest message');
      expect(h.tone()).toBe('copied');
      h.send(stateEvent('idle'));
      expect([h.state.copyNotice, h.tone()]).toEqual(['Copied latest message', 'copied']);
      // An older dictation still transcribing hides neither the notice nor its tone. The button's
      // "Copied" label follows the notice; the overlay test below proves it on screen.
      h.send(stateEvent('transcribing'));
      expect([h.state.copyNotice, h.tone()]).toEqual(['Copied latest message', 'copied']);
      if (clearing === 'error') h.send({ type: 'error', code: 'clipboard_failed', message: '' });
      else h.send(stateEvent(clearing));
      expect(h.state.copyNotice).toBe('');
      expect(h.tone()).toBe(clearing === 'error' ? 'error' : 'active');
    } finally { h.dispose(); }
  }
});

// Keep: the 2-second timer is independent of frames, restarts on a repeat and refreshes the preview window.
test('the notice clears 2 seconds after the latest re-copy and refreshes the preview window', () => {
  const h = noticeTrace();
  try {
    h.send(recopied);
    const shown = h.refreshes();
    expect(shown).toBeGreaterThan(0);
    h.advance(1_500);
    h.send(recopied);
    h.advance(3_499);
    expect(h.state.copyNotice).toBe('Copied latest message');
    h.advance(3_500);
    expect(h.state.copyNotice).toBe('');
    expect(h.tone()).toBe('idle');
    expect(h.refreshes()).toBeGreaterThan(shown);
  } finally { h.dispose(); }
});

// Keep: a re-copy while the notice shows is a new notice, so the polite region's content must change
// for a screen reader to announce it again; the visible notice text stays exactly the same.
test('each re-copy while the notice shows changes the announcement but not the notice text', () => {
  const h = noticeTrace();
  try {
    const announcements: string[] = [];
    for (const at of [0, 1_000, 1_500]) {
      h.advance(at);
      h.send(recopied);
      expect(h.state.copyNotice).toBe('Copied latest message');
      expect(h.state.copyAnnouncement.trim()).toBe('Copied latest message');
      announcements.push(h.state.copyAnnouncement);
    }
    expect(announcements[0]).toBe('Copied latest message');
    expect(announcements[1]).not.toBe(announcements[0]);
    expect(announcements[2]).not.toBe(announcements[1]);
    h.advance(3_500);
    expect([h.state.copyNotice, h.state.copyAnnouncement]).toEqual(['', '']);
    h.send(recopied);
    expect(h.state.copyAnnouncement).toBe('Copied latest message');
  } finally { h.dispose(); }
});

// Keep: parity pin between the tone table and the stylesheet that colours the running light.
test('the copied tone uses one violet in the halo table and the outline stylesheet', async () => {
  expect(TONE_COLOR.copied).toBe('#b26bff');
  expect(TONE_SPEED.copied).toBe(1);
  expect(resolveTonePose('copied')).toEqual({ pose: 'halo', haloMode: 'live' });
  const css = await Bun.file(new URL('../src/lib/ui/overlay/overlay-shell.css', import.meta.url)).text();
  const block = css.match(/main\[data-tone='copied'\] \{([^}]*)\}/)?.[1] ?? '';
  expect(block).toContain(`--outline-core: ${TONE_COLOR.copied};`);
  expect(block).toContain('--glass-glow: rgba(178, 107, 255, 0.65);');
  expect(css).toMatch(/main\[data-tone='copied'\]\s+\.orb-halo \{ width: 68px; height: 68px; \}/);
});

// Keep: the intact overlay renders the notice in the landed preview pill, announces it, and while
// expanded swaps the pill for the Copy button's "Copied" state. Whatever an older dictation does
// meanwhile, the button reads "Copied" exactly while the notice shows, and never after it.
test('the overlay shows the copy notice in the preview pill, or as "Copied" while expanded', async () => {
  const idle = stateEvent('idle') as Extract<EchoRuntimeEvent, { type: 'state_changed' }>;
  const lastTranscript = { id: 'transcript-1', text: 'Dictation 1' } as EchoSnapshot['lastTranscript'];
  const newer = { id: 'transcript-2', text: 'Dictation 2' } as NonNullable<EchoSnapshot['lastTranscript']>;
  // `copy` clicks the expanded Copy button while the notice shows, with the clipboard working or failing.
  const endings = [
    // An older dictation is still transcribing; the button exists only for the notice.
    { name: 'transcribing', during: [] as EchoRuntimeEvent[], copy: 'none', label: ['Copied'], afterNotice: [] as string[] },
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
    { name: 'copy button fails', during: [], copy: 'fails', label: [], afterNotice: [] }
  ];
  for (const ending of endings) {
    const h = await loggedOverlay();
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
      expect(pill()).toBe('Copied latest message');
      expect(h.target.querySelector('main')?.getAttribute('data-tone')).toBe('copied');
      expect(announced()).toContain('Copied latest message');
      // A second re-copy changes the polite region's content in place, so it is announced again,
      // while the pill keeps the same node and text (no flicker).
      const region = h.target.querySelector('[data-copy-announcement]');
      const pillNotice = h.target.querySelector('[data-preview-pill] [data-transcription-notice]');
      const firstAnnouncement = region?.textContent;
      expect(firstAnnouncement).toBe('Copied latest message');
      await send(recopied);
      expect(h.target.querySelector('[data-copy-announcement]')).toBe(region);
      expect(region?.textContent).not.toBe(firstAnnouncement);
      expect(region?.textContent?.trim()).toBe('Copied latest message');
      expect(h.target.querySelector('[data-preview-pill] [data-transcription-notice]')).toBe(pillNotice);
      expect(pill()).toBe('Copied latest message');
      expect(requests.filter(({ command }) => command === 'position_overlay').at(-1)?.args)
        .toMatchObject({ width: 380, height: 144 });
      h.target.querySelector<HTMLButtonElement>('.matrix-shell')!.click();
      await settle();
      expect(h.target.querySelector('main')?.classList.contains('expanded')).toBe(true);
      expect(h.target.querySelector('[data-preview-pill]')).toBeNull();
      expect(detailButtons()).toEqual(['Copied']);
      await send({ ...idle, snapshot: { ...idle.snapshot, state: 'transcribing', lastTranscript } });
      expect(detailButtons()).toEqual(['Copied']);
      for (const event of ending.during) await send(event);
      if (ending.copy !== 'none') {
        h.target.querySelector<HTMLButtonElement>('.detail-actions button')!.click();
        await settle();
      }
      expect([ending.name, detailButtons()]).toEqual([ending.name, ending.label]);
      // Runs only the notice's 2-second timer; the harness holds every other timer.
      for (const [id, timer] of [...h.timers]) if (timer.delay === 2_000) { h.timers.delete(id); timer.fn(); }
      await settle();
      expect([ending.name, detailButtons()]).toEqual([ending.name, ending.afterNotice]);
      // A failed copy shows its error and logs its code.
      expect([ending.name, errorRecords(requests)]).toEqual([ending.name,
        ending.copy === 'fails' ? [['error_shown', { code: 'clipboard_failed' }]] : []]);
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Keep: a window shape the overlay cannot apply shows the error state and logs overlay_window_failed.
test('a failed overlay window shape shows the error and writes its code to the Debug log', async () => {
  const h = await loggedOverlay();
  const requests: { command: string; args: any }[] = [];
  (h.window as any).__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: 'overlay' }, currentWebview: { label: 'overlay' } },
    invoke: async (command: string, args: unknown) => {
      requests.push({ command, args });
      if (command === 'position_overlay') throw new Error('Window placement failed');
    }
  };
  const runtime = {
    getSnapshot: async () => initialOverlayState().snapshot,
    subscribe() { return () => undefined; },
    dispose() {}
  } as unknown as EchoRuntime;
  try {
    h.mount({ createRuntime: () => runtime });
    for (let i = 0; i < 20; i++) { await Promise.resolve(); h.flush(); }
    expect(h.target.querySelector('main')?.getAttribute('data-tone')).toBe('error');
    expect(errorRecords(requests)).toEqual([['error_shown', { code: 'overlay_window_failed' }]]);
    expect(JSON.stringify(requests.filter(({ command }) => command === 'record_diagnostic_event'))).not.toContain('placement');
  } finally { await h.cleanup(); }
});

// Mounts the intact overlay on a millisecond clock. The harness only records each timer's delay;
// this stamps every new timer with its due time and runs them in due order, so the morph's
// fallback finish (MORPH_MS + 32), the light timers and the notice's 2-second timer interleave
// as they would in a browser. Animation frames never run: they only tween the orb's colour.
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
  const pill = () => h.target.querySelector('[data-preview-pill] [data-transcription-notice]')?.textContent?.trim();
  const main = () => h.target.querySelector('main')!;
  // Records each moment the "Copied latest message" pill appears or leaves.
  const observe = () => {
    const shown = pill() === 'Copied latest message';
    if (shown !== (pillTrace.at(-1)?.[1] ?? false)) pillTrace.push([now, shown]);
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
    ...h, send, advance, pillTrace, pill,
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
// publishes idle). Times are in ms after `transcript_recopied`; recording begins 250 ms earlier.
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

// Keep: in every order the pill lands once and stays until the notice ends at 2 000 ms. Before the
// fix an idle snapshot during the notice sent the pill back (returning, or resting under reduced motion).
test('the copy notice pill stays from landing until the notice ends, whichever side of the notice idle arrives', async () => {
  const traces = [], expected = [];
  for (const reducedMotion of [false, true]) {
    // Under reduced motion the pill lands at once; otherwise the outward morph finishes after MORPH_MS + 32.
    const landsAt = reducedMotion ? 0 : MORPH_MS + 32;
    for (const order of idleOrders) {
      const h = await recopyWithIdle(reducedMotion, order.idleAt);
      try {
        await h.advance(3_000);
        traces.push({ reducedMotion, order: order.name, pill: h.pillTrace });
        expected.push({ reducedMotion, order: order.name, pill: [[landsAt, true], [2_000, false]] as [number, boolean][] });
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
