import { expect, test } from 'bun:test';
import type { HTMLButtonElement } from 'happy-dom';
import type { EchoRuntime, EchoRuntimeEvent, EchoSnapshot } from '../src/lib/core/types';
import { createOverlayController, initialOverlayState, overlayPresentation } from '../src/lib/ui/overlay/overlay-controller';
import { resolveTonePose, TONE_COLOR, TONE_SPEED } from '../src/lib/ui/overlay/state-tone';
import { clientHarness } from './helpers/mount-svelte';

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
    } finally { await h.cleanup(); }
  }
}, 60_000);
