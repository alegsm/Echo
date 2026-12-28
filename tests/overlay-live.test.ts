import { expect, test } from 'bun:test';
import type { HTMLButtonElement, HTMLElement as TestElement } from 'happy-dom';
import { defaultSettings } from '../src/lib/core/settings';
import type { EchoErrorCode, EchoRuntimeEvent, EchoSnapshot, PreviewCorrections } from '../src/lib/core/types';
import { createDesktopRuntime } from '../src/lib/runtime/desktop/desktop-runtime';
import type { NativeCaptureBoundary } from '../src/lib/runtime/desktop/native-capture-client';
import { clientHarness } from './helpers/mount-svelte';

type Job = { proof: { intentId: string; artifactId: string; sessionId: string }; resolve(value: unknown): void; reject(error: unknown): void };
type Payload = { dictationId?: string; sessionId?: string; jobSequence?: number; changedWords?: { start: number; end: number }[];
  draft?: { revision: number; activation?: number }; status?: 'retrying' | 'recovered' | 'gap'; corrections?: PreviewCorrections };

const JOB = 7;

/** The boxes and the computed styles of the overlay that its stylesheets give it, which happy-dom does not lay out: the pill
 * fades in while the shell opens, every word wipes in on its own time, and the text wraps in a clip of two rows. */
function simulateLayout(h: Awaited<ReturnType<typeof clientHarness>>, now: () => number, reducedMotion: boolean) {
  const mounted = new WeakMap<object, number>(), written = new WeakMap<object, number>();
  const rules = new Map<string, object>();
  const main = () => h.target.querySelector('main')!;
  const near = (node: TestElement, selector: string) => node.closest(selector) as TestElement;
  const wordOf = (node: TestElement) => near(node, '[data-preview-word]');
  /** What the added rules say about this element itself, not about its glyphs. */
  const ruled = (node: { matches(selector: string): boolean }): { display?: string; transform?: string } =>
    Object.assign({}, ...[...rules].filter(([selector]) => !selector.includes('::') && node.matches(selector)).map(([, rule]) => rule));
  const isGone = (word: TestElement) => ruled(word).display === 'none';
  /** Where the lines put a word, which a transform does not change. */
  function place(word: TestElement) {
    let left = 0, row = 0;
    for (const node of word.parentElement!.querySelectorAll('[data-preview-word]')) {
      if (isGone(node as TestElement)) continue;
      const width = node.matches('.preview-concealed') ? 0 : node.querySelector('.preview-reveal')!.getAttribute('data-text')!.length * 7;
      if (left && left + width > 296) { left = 0; row++; }
      if (node === word) return { left, top: row * 18, width, height: 18 };
      left += width + 7;
    }
    throw new Error('not a word of the preview');
  }
  const offsetOf = (content: TestElement) => Number(/translateY\((.+)px\)/.exec(content.style.transform)?.[1] ?? 0);
  function box(node: TestElement) {
    let rect = { left: 0, top: 0, width: 380, height: 80 };
    if (node.closest('[data-morph-shell]')) rect = { left: 24, top: 16, width: 332, height: 48 };
    if (node.closest('[data-preview-clip]')) rect = { left: 42, top: 22, width: 296, height: 36 };
    const content = near(node, '[data-preview-content]');
    if (content) rect.top += offsetOf(content);
    const word = wordOf(node);
    if (word && isGone(word)) rect = { left: 0, top: 0, width: 0, height: 0 };
    else if (word) {
      const at = place(word), lift = Number(/translateY\((.+)px\)/.exec(ruled(word).transform ?? '')?.[1] ?? 0);
      rect = { ...at, left: rect.left + at.left, top: rect.top + at.top + lift };
    }
    return { ...rect, x: rect.left, y: rect.top, right: rect.left + rect.width, bottom: rect.top + rect.height, toJSON() {} };
  }
  const node = h.window.HTMLElement.prototype;
  Object.defineProperties(node, {
    clientHeight: { get() { return box(this).height; } }, clientWidth: { get() { return box(this).width; } },
    offsetHeight: { get() { return wordOf(this) && isGone(this) ? 0 : 18; } }, offsetTop: { get() { return wordOf(this) && !isGone(this) ? place(this).top : 0; } }
  });
  node.getBoundingClientRect = function() { return box(this) as any; };
  Object.defineProperties(h.window, { innerWidth: { value: 380 }, innerHeight: { value: 80 } });
  function style(element: TestElement, pseudo?: string) {
    const word = wordOf(element);
    let opacity = 1, transform = 'none';
    if (element.matches('[data-preview-pill]')) {
      opacity = element.matches('.fading') ? 0 : main().getAttribute('data-morph-phase') !== 'outward' ? 1
        : Math.min(1, Math.max(0, (now() - mounted.get(element)! - 100) / 100));
    } else if (element.matches('.preview-reveal') && !reducedMotion && !word.matches('.preview-word-settled') && now() < written.get(word)!) {
      transform = 'matrix(1, 0, 0, 1, -12, 0)';
    }
    const display = element.hasAttribute('hidden') || element.matches('.preview-concealed') ? 'none' : 'block';
    const computed = { opacity: String(opacity), transform, display, visibility: element === word ? 'hidden' : 'visible', lineHeight: '18px',
      overflow: element.matches('html, body, .shell-clip, [data-preview-pill], [data-preview-clip]') ? 'hidden' : 'visible',
      content: pseudo ? JSON.stringify(element.getAttribute('data-text')) : 'normal' };
    for (const [selector, rule] of rules) {
      const [target, face] = selector.split('::');
      if (Boolean(face) === Boolean(pseudo) && element.matches(target)) Object.assign(computed, rule);
    }
    return computed;
  }
  h.install('getComputedStyle', style);
  return {
    /** Another rule of the stylesheets, until it is taken out. */
    rules,
    /** A new pill starts its entry, and a new word its wipe. Neither starts again while its node stays. */
    track() {
      const pill = h.target.querySelector('[data-preview-pill]');
      if (pill && !mounted.has(pill)) mounted.set(pill, now());
      for (const word of h.target.querySelectorAll('[data-preview-word]')) {
        if (!written.has(word)) written.set(word, Number(word.getAttribute('data-reveal-at-ms')) + Number(word.getAttribute('data-reveal-duration-ms')));
      }
    },
    /** The words that the user can read now, in order. */
    legible() {
      const shown = ([...h.target.querySelectorAll('.preview-reveal')] as TestElement[]).filter(reveal => {
        const { top, bottom } = box(reveal), clip = box(near(reveal, '[data-preview-clip]'));
        if (style(reveal).transform !== 'none' || top < clip.top || bottom > clip.bottom) return false;
        const face = style(reveal, '::after');
        let opacity = Number(face.opacity);
        for (let node = reveal as TestElement | null; node; node = node.parentElement as TestElement | null) {
          if (style(node).display === 'none') return false;
          opacity *= Number(style(node).opacity);
        }
        return face.display !== 'none' && opacity >= 0.95;
      });
      return shown.map(reveal => reveal.getAttribute('data-text')).join(' ');
    }
  };
}

// The mounted overlay over the real desktop runtime. Only the native process, the window and the
// clock are simulated: every timer runs at its due time. Live words come as native sends them.
async function liveOverlay(reducedMotion = false, route: Partial<EchoSnapshot> = { activeProviderId: defaultSettings.providerId },
  { layout = false, first = undefined as ((event: EchoRuntimeEvent) => void) | undefined } = {}) {
  const h = await clientHarness(new URL('../src/lib/ui/overlay/OverlayApp.svelte', import.meta.url));
  h.reduced(reducedMotion);
  let now = 0;
  h.install('performance', { now: () => now });
  // What the overlay asks of its window, whose answers can stay away.
  const windowCalls: string[] = [];
  let windowAnswer: Promise<void> | undefined, heldCommand: string | undefined;
  (h.window as any).__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: 'overlay' }, currentWebview: { label: 'overlay' } },
    invoke: async (command: string) => { windowCalls.push(command); if (!heldCommand || command === heldCommand) await windowAnswer; }
  };
  // Every word is on screen, so the overlay keeps the words it showed after the stop.
  const laidOut = layout ? simulateLayout(h, () => now, reducedMotion) : undefined;
  const node = h.window.HTMLElement.prototype;
  if (!laidOut) Object.defineProperties(node, { clientHeight: { get: () => 36 }, clientWidth: { get: () => 296 }, offsetHeight: { get: () => 18 } });
  if (!laidOut) node.getBoundingClientRect = () => ({ left: 0, top: 0, width: 40, height: 18, bottom: 18, right: 40, x: 0, y: 0, toJSON() {} }) as any;
  const listeners = new Map<string, (payload: unknown) => void>();
  const send = (name: string, payload: unknown) => listeners.get(name)!(payload);
  const commands: string[] = [], jobs: Job[] = [];
  // What the last frame painted, and what the user had seen when the text went out.
  let painted = '', deliveryAnswer: Promise<unknown> | undefined;
  const deliveries: { at: number; seen: string; request: object }[] = [], reports: object[] = [];
  // What native put on the clipboard for a delivery, which clipboard managers are told to leave alone.
  const clipboard: { text: string; isProtected: true }[] = [];
  let stopAnswer: Promise<void> | undefined;
  let sequence = 0, captureEvents = 0, captures = 0, intent = '';
  let snapshot: Partial<EchoSnapshot> = { state: 'idle' };
  const read = () => ({ sequence, snapshot: { mode: 'desktop', activeShortcut: 'Fn', transcriptionSource: 'hosted',
    ...route, ...snapshot } });
  function change(next: Partial<EchoSnapshot>) {
    snapshot = next;
    sequence++;
    send('echo-desktop-state', read());
    return read();
  }
  const session = () => 'session-' + captures;
  const capture = (phase: string, more: object = {}) => send('echo-audio-capture', { sequence: ++captureEvents, phase,
    outcome: phase, intentId: intent, sessionId: session(), elapsedMs: 5_000, limitMs: 600_000, ...more });
  const boundary: NativeCaptureBoundary = {
    async invoke<T>(command: string, args?: Record<string, unknown>) {
      const request = args?.request as Job['proof'];
      commands.push(command);
      let value: unknown;
      switch (command) {
        case 'get_desktop_runtime_snapshot': value = read(); break;
        case 'get_persisted_settings': value = { revision: 1, settings: { ...defaultSettings, transcriptionSource: 'hosted',
          hostedFallback: { model: 'parakeet-v3-q8-0' } } }; break;
        case 'start_audio_capture':
          intent = request.intentId;
          captures++;
          value = { ...request, sessionId: session() };
          change({ state: 'recording' });
          capture('recording');
          break;
        case 'stop_audio_capture':
          await stopAnswer;
          value = { ...request, sessionId: session(), artifactId: 'artifact-' + captures };
          change({ state: 'stopping' });
          capture('stopping');
          break;
        case 'transcribe_audio_artifact': case 'retry_local_dictation':
          value = new Promise((resolve, reject) => jobs.push({ proof: request, resolve, reject }));
          break;
        case 'cancel_transcription_job':
          // Native has nothing to change for a job that is done.
          if (snapshot.state === 'done') { value = { canceled: true, snapshot: read() }; break; }
          value = { canceled: true, snapshot: change({ state: 'idle' }) };
          break;
        case 'cancel_audio_capture':
          value = { canceled: true, snapshot: change({ state: 'idle' }) };
          break;
        case 'deliver_transcript': {
          deliveries.push({ at: now, seen: painted, request });
          await deliveryAnswer;
          const { text, pasteAfterTranscription } = args!.request as { text: string; pasteAfterTranscription: boolean };
          clipboard.push({ text, isProtected: true });
          value = pasteAfterTranscription ? 'pasted' : 'copied';
          break;
        }
        case 'report_transcript_delivery': reports.push(request); break;
        default: throw new Error(command);
      }
      return value as T;
    },
    async listen<T>(name: string, receive: (event: { payload: T }) => void) {
      listeners.set(name, payload => receive({ payload: payload as T }));
      return () => { listeners.delete(name); };
    }
  };
  const runtime = createDesktopRuntime({ boundary, hotkeyOwner: true,
    hotkeyBoundary: { listenFn: async () => () => {}, register: async () => {}, unregister: async () => {}, setFnCaptureEnabled: async () => {} },
    syncDiagnostics: async () => {} });

  // Every text a live region takes, in order, also one that a later flush replaces.
  const spoken = { polite: [] as string[], alert: [] as string[] };
  const heard = new Map<unknown, string>();
  const due = new Map<number, number>();
  async function settle() {
    for (let i = 0; i < 60; i++) {
      await Promise.resolve();
      h.flush();
      laidOut?.track();
      for (const region of h.target.querySelectorAll('[role="status"], [role="alert"]')) {
        const text = region.textContent!.trim();
        if (text && heard.get(region) !== text) spoken[region.getAttribute('role') === 'alert' ? 'alert' : 'polite'].push(text);
        heard.set(region, text);
      }
    }
    for (const [id, timer] of h.timers) if (!due.has(id)) due.set(id, now + (timer.delay ?? 0));
  }
  if (first) runtime.subscribe(first);
  h.mount({ createRuntime: () => runtime });
  await settle();
  const text = (selector: string) => h.target.querySelector(selector)?.textContent?.replace(/\s+/g, ' ').trim();
  return {
    ...h, clipboard, commands, deliveries, reports, rules: laidOut?.rules, runtime, spoken, settle,
    windowCalls,
    /** The window does not answer this command, or any, so no resize of it ends until the returned function fails it. */
    holdWindow(command?: string) {
      const { promise, reject } = Promise.withResolvers<void>();
      windowAnswer = promise;
      heldCommand = command;
      return async () => { windowAnswer = undefined; reject(new Error('synthetic window failure')); await settle(); };
    },
    /** Leaves each delivery open until the returned function settles it. */
    holdDelivery() {
      const { promise, resolve, reject } = Promise.withResolvers<void>();
      deliveryAnswer = promise;
      return async (error?: object) => { deliveryAnswer = undefined; if (error) reject(error); else resolve(); await settle(); };
    },
    /** Every timer at its due time, and a frame each 16 ms. */
    async play(ms: number) {
      for (const to = now + ms; now < to;) {
        await this.advance(Math.min(16, to - now));
        painted = laidOut!.legible();
      }
    },
    /** Time goes by without a frame, as when the system draws nothing. */
    async stall(ms: number) { await this.advance(ms, false); },
    pill: () => text('[data-preview-pill]'),
    detail: () => text('.detail-content'),
    tone: () => h.target.querySelector('main')!.getAttribute('data-tone'),
    words: () => [...h.target.querySelectorAll('[data-preview-word]')],
    async advance(ms: number, draws = true) {
      const to = now + ms;
      for (;;) {
        const next = [...h.timers.keys()].map(id => [id, due.get(id)!] as const)
          .filter(([, at]) => at <= to).sort((a, b) => a[1] - b[1])[0];
        if (!next) break;
        now = Math.max(now, next[1]);
        const { fn } = h.timers.get(next[0])!;
        h.timers.delete(next[0]);
        fn();
        await settle();
      }
      now = to;
      if (draws) h.frame(now);
      await settle();
    },
    /** The user holds the shortcut. Native confirms the gesture and starts the job at once. */
    async hold({ started = true } = {}) {
      await runtime.startRecording();
      await settle();
      if (started) await this.job('transcribing');
    },
    /** The user lets go. The recording is over once native has sealed it. */
    async release() { void runtime.stopRecording(); await settle(); },
    /** Native hears of the next stop only once the returned function runs. */
    delayStop() {
      const { promise, resolve } = Promise.withResolvers<void>();
      stopAnswer = promise;
      return async () => { resolve(); await settle(); };
    },
    async capture(phase: string, more: object = {}) { capture(phase, more); await settle(); },
    async seal() {
      change({ state: 'transcribing' });
      capture('idle', { outcome: 'artifact_created', artifactId: 'artifact-' + captures });
      await settle();
    },
    async job(state: string, more: object = {}) {
      send('echo-stt-job', { jobSequence: JOB, sessionId: session(), intentId: intent, state, error: null, ...more });
      await settle();
    },
    async live(ordinal: number, words: string, more: Payload = {}) {
      await this.regular(ordinal, words, { live: true, ...more });
    },
    async regular(ordinal: number, words: string, more: Payload & { live?: true } = {}) {
      send('echo-partial-transcript', { sessionId: session(), jobSequence: JOB, dictationId: intent, ordinal,
        text: words, changedWords: [], ...more });
      await settle();
    },
    /** Native closed a piece of speech, which regular text needs before it shows. */
    async closePiece() { capture('recording', { outcome: 'segment_closed' }); await settle(); },
    async endCorrection(activation: number) { send('echo-correction-ended', activation); await settle(); },
    async finish(words: string, record: object = {}, result: object = {}, index = 0) {
      const transcript = { id: 'result', text: words, createdAt: '', durationMs: 300, source: 'desktop',
        providerId: defaultSettings.providerId, timings: { recordingMs: 300, blobReadyMs: 0, stopToTranscriptMs: 10, uploadMs: 0 },
        audio: { byteSize: 20, mimeType: 'audio/wav' }, insertionMode: 'manual', ...record };
      const envelope = change({ state: 'done', lastTranscript: transcript as EchoSnapshot['lastTranscript'] });
      const { proof: { intentId, sessionId }, resolve } = jobs[index], jobSequence = JOB + index;
      await this.job('completed', { intentId, sessionId, jobSequence });
      resolve({ jobSequence, transcript, snapshot: envelope, persistence: { saved: true },
        delivery: { pasteAfterTranscription: true, restoreClipboard: true }, ...result });
      await settle();
    },
    async fail(error: { code: EchoErrorCode; message: string; stage?: string; recovery?: object }) {
      change({ state: 'error', lastError: error.code });
      await this.job('failed');
      jobs[0].reject({ stage: 'provider', retryable: false, ...error });
      await settle();
    },
    async click(selector: string) {
      h.target.querySelector<HTMLButtonElement>(selector)!.click();
      await settle();
    }
  };
}

test('live words show while the user speaks, are revised in place, stay after the stop and are never announced', async () => {
  for (const reducedMotion of [false, true]) {
    const h = await liveOverlay(reducedMotion);
    // With reduced motion the overlay takes every preview away at the stop, a live one too.
    const kept = reducedMotion ? undefined : 'Amber kettles';
    try {
      // Until the provider has connected and answered there is nothing but the recording itself.
      await h.hold();
      await h.advance(1_000);
      expect([h.pill(), h.tone(), h.spoken.polite]).toEqual([undefined, 'active', ['Recording']]);

      await h.live(0, 'Amber kettle');
      await h.advance(1_000);
      expect(h.pill()).toBe('Amber kettle');
      const [amber, kettle] = h.words();

      await h.live(1, 'Amber kettles whistle');
      await h.advance(1_000);
      expect(h.pill()).toBe('Amber kettles whistle');
      expect(h.words()).toHaveLength(3);
      expect(h.words()[0]).toBe(amber);
      expect(h.words()).not.toContain(kettle);
      await h.live(4, 'Amber kettles');
      await h.advance(1_000);
      expect(h.pill()).toBe('Amber kettles');

      const pill = h.target.querySelector('[data-preview-pill]')!;
      expect(pill.closest('[aria-hidden="true"]')).not.toBeNull();
      expect(h.target.querySelector('main')!.getAttribute('data-reduced-motion')).toBe(String(reducedMotion));
      if (reducedMotion) {
        expect(pill.querySelectorAll('[data-preview-caret]')).toHaveLength(0);
        expect(h.frames.size).toBe(0);
      }

      await h.release();
      await h.live(5, 'Amber kettles whistle late');
      expect([h.pill(), h.tone()]).toEqual([kept, 'loading']);
      await h.seal();
      await h.live(6, 'Amber kettles whistle later');
      expect([h.pill(), h.tone()]).toEqual([kept, 'loading']);
      expect(h.spoken.polite).toEqual(['Recording', 'Transcribing']);

      await h.finish('Amber kettles whistle on Thursdays');
      await h.live(7, 'Amber kettles whistle last');
      await h.advance(6_000);
      expect([h.pill(), h.tone()]).toEqual([undefined, 'idle']);
      expect(h.spoken).toEqual({ polite: ['Recording', 'Transcribing', 'Transcript ready'], alert: [] });
      expect(h.commands.filter(command => command === 'deliver_transcript')).toHaveLength(1);
      expect(h.commands.filter(command => command === 'transcribe_audio_artifact')).toHaveLength(1);
    } finally { await h.cleanup(); }
    expect(h.timers.size).toBe(0);
  }
}, 60_000);

// Keep: the user sees each correction while they speak, and only in place of the speech it was made of. The words that stay
// are the same nodes. Once the user turns the model off, nothing it made is on screen, also not in the text that the stop froze.
for (const route of ['live', 'regular'] as const) for (const reducedMotion of [false, true]) {
  test(`an edit replaces its ${route} speech in place until newer speech, a stop or its end (reduced motion ${reducedMotion})`, async () => {
    const h = await liveOverlay(reducedMotion);
    const base = 'Hello, mañana en caza.', edited = 'Hello, mañana en casa.';
    const speech = (ordinal: number, revision: number, text = base) => h[route](ordinal, text, { draft: { revision } });
    const edit = (ordinal: number, revision: number, activation: number) => h[route](ordinal, edited,
      { draft: { revision, activation }, changedWords: [{ start: 17, end: 21 }] });
    const glows = () => [...h.target.querySelectorAll('.preview-replaced')].map(node => node.textContent);
    try {
      await h.hold();
      await h.closePiece();
      await speech(1, 1);
      await h.advance(1_000);
      const [hello] = h.words();
      await edit(2, 1, 10);
      await h.advance(0);
      expect([h.pill(), glows()]).toEqual([edited, reducedMotion ? [] : ['casa.']]);
      expect(h.words()[0]).toBe(hello);
      await h.advance(1_000);
      expect(glows()).toEqual([]);

      // The user pauses, says the same again, and an edit of the older speech comes late.
      await speech(4, 2);
      expect([h.pill(), glows()]).toEqual([base, []]);
      await edit(5, 1, 10);
      expect(h.pill()).toBe(base);
      await edit(5, 2, 10);
      await h.advance(0);
      expect(h.pill()).toBe(edited);
      await h.endCorrection(10);
      await h.advance(0);
      expect([h.pill(), glows()]).toEqual([base, []]);
      expect(h.words()[0]).toBe(hello);
      // An overlay that asks now is told the same.
      const told: string[] = [];
      h.runtime.subscribe(event => { if (event.type === 'partial_transcript_changed') told.push(event.projection.text); })();
      expect(told).toEqual([base]);
      await speech(7, 3);
      await edit(8, 3, 10);
      expect(h.pill()).toBe(base);

      await edit(8, 3, 11);
      await h.advance(1_000);
      expect(h.pill()).toBe(edited);
      // Native still answers the stop when this arrives.
      void h.runtime.stopRecording();
      await speech(10, 4, 'late speech');
      await edit(11, 4, 11);
      expect(h.pill()).toBe(reducedMotion ? undefined : edited);
      await h.endCorrection(10);
      expect(h.pill()).toBe(reducedMotion ? undefined : edited);
      await h.endCorrection(11);
      expect(h.pill()).toBeUndefined();
      await edit(14, 4, 12);
      expect(h.pill()).toBeUndefined();

      await h.seal();
      await h.finish(base);
      await h.advance(6_000);
      expect([h.pill(), h.tone()]).toEqual([undefined, 'idle']);
      expect(h.spoken).toEqual({ polite: ['Recording', 'Transcribing', 'Transcript ready'], alert: [] });
      for (const command of ['start_audio_capture', 'stop_audio_capture', 'transcribe_audio_artifact', 'deliver_transcript']) {
        expect(h.commands.filter(name => name === command)).toEqual([command]);
      }
    } finally { await h.cleanup(); }
    expect(h.timers.size).toBe(0);
  }, 60_000);
}

// Keep: the user let go while a local change was still struck out. The strike ends as it always did, and a correction that
// was never on screen does not come up behind it, also when native hears of the stop late.
for (const late of [false, true]) test(`a stop ends a local strike without the edit that waited behind it (native hears late ${late})`, async () => {
  const h = await liveOverlay();
  const heard = 'open git hub caza', replaced = 'open GitHub caza';
  const red = () => [...h.target.querySelectorAll('.preview-outgoing')].map(node => node.textContent);
  try {
    await h.hold();
    await h.closePiece();
    await h.regular(1, heard, { draft: { revision: 1 } });
    await h.advance(1_000);
    const caza = h.words()[3];
    await h.regular(4, replaced, { draft: { revision: 2 }, changedWords: [{ start: 5, end: 11 }],
      corrections: { tailStart: 0, baseOrdinal: 1, edits: [{ start: 5, end: 11, fromStart: 5, fromEnd: 12 }] } });
    await h.advance(20);
    expect(red()).toEqual(['git', 'hub']);
    await h.regular(5, 'open GitHub casa', { draft: { revision: 2, activation: 10 }, changedWords: [{ start: 12, end: 16 }] });
    await h.advance(20);
    const answerStop = late ? h.delayStop() : undefined;
    await h.release();
    expect([h.pill(), red()]).toEqual([heard, ['git', 'hub']]);
    for (const ms of [59, 1, 20, 100]) {
      await h.advance(ms);
      expect(h.target.textContent).not.toContain('casa');
    }
    expect(h.pill()).toBe(replaced);
    expect(h.words()[2]).toBe(caza);
    expect([...h.target.querySelectorAll('.preview-replaced')].map(node => node.textContent)).toEqual(['GitHub']);
    await answerStop?.();
    await h.endCorrection(10);
    expect(h.pill()).toBe(replaced);
    await h.advance(1_900);
    expect(h.target.textContent).not.toContain('casa');
    await h.advance(300);
    expect(h.pill()).toBeUndefined();
  } finally { await h.cleanup(); }
}, 60_000);

test('an edit on screen stays while native has yet to hear of the stop, with and without motion', async () => {
  for (const reducedMotion of [false, true]) {
    const h = await liveOverlay(reducedMotion);
    try {
      await h.hold();
      await h.live(1, 'amber caza', { draft: { revision: 1 } });
      await h.advance(1_000);
      await h.live(2, 'amber casa', { draft: { revision: 1, activation: 10 }, changedWords: [{ start: 6, end: 10 }] });
      await h.advance(0);
      const answerStop = h.delayStop();
      await h.release();
      await h.regular(9, '', { changedWords: undefined, status: 'recovered' });
      expect(h.pill()).toBe('amber casa');
      await answerStop();
      expect(h.pill()).toBe(reducedMotion ? undefined : 'amber casa');
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Keep: between two frames the user sees the speech, so that is what stays when they let go there.
test('an edit that no frame has shown is not what stays after the stop', async () => {
  for (const late of [false, true]) {
    const h = await liveOverlay();
    try {
      await h.hold();
      await h.live(1, 'amber caza', { draft: { revision: 1 } });
      await h.advance(1_000);
      await h.live(2, 'amber casa', { draft: { revision: 1, activation: 10 }, changedWords: [{ start: 6, end: 10 }] });
      const answerStop = late ? h.delayStop() : undefined;
      await h.release();
      expect(h.pill()).toBe('amber caza');
      await h.regular(9, '', { changedWords: undefined, status: 'recovered' });
      await answerStop?.();
      await h.advance(500);
      await h.endCorrection(10);
      expect(h.pill()).toBe('amber caza');
    } finally { await h.cleanup(); }
  }
}, 60_000);

test.each(['live', 'regular'] as const)('another capture of the same dictation takes the %s words of the first one away, and nothing of the first comes back', async route => {
  const h = await liveOverlay();
  const next = { sessionId: 'next' }, job = { ...next, jobSequence: JOB + 1 };
  try {
    await h.hold();
    await h.closePiece();
    await h[route](1, 'amber caza', { draft: { revision: 1 } });
    await h[route](2, 'amber casa', { draft: { revision: 1, activation: 10 } });
    await h.advance(1_000);
    expect(h.pill()).toBe('amber casa');
    await h.capture('recording', next);
    expect(h.pill()).toBeUndefined();
    await h[route](4, 'late', { draft: { revision: 2 } });
    await h.job('transcribing', job);
    await h.capture('recording', { ...next, outcome: 'segment_closed' });
    await h[route](1, 'cobalt caza', { ...job, draft: { revision: 1 } });
    await h.advance(1_000);
    expect(h.pill()).toBe('cobalt caza');
    // The end of the first capture and of its job come late.
    await h.capture('stopping');
    await h.capture('idle', { error: 'device_unavailable' });
    await h.job('failed');
    await h[route](2, 'late edit', { draft: { revision: 1, activation: 11 } });
    expect(h.pill()).toBe('cobalt caza');
    await h[route](2, 'cobalt casa', { ...job, draft: { revision: 1, activation: 11 } });
    expect(h.pill()).toBe('cobalt casa');
    expect([h.tone(), h.spoken.alert]).toEqual(['active', []]);
    expect(h.commands).not.toContain('cancel_audio_capture');
  } finally { await h.cleanup(); }
}, 60_000);

// Keep: a notice about one piece says nothing about whether the first speech is finished, so it may not bring text up early.
test('a notice before the first finished piece shows no draft, and the draft shows without the notice once the piece ends', async () => {
  const h = await liveOverlay();
  const retrying = 'Retrying a transcription piece…';
  try {
    await h.hold();
    await h.regular(9, '', { changedWords: undefined, status: 'retrying' });
    expect(h.pill()).toBe(retrying);
    await h.regular(1, 'amber caza', { draft: { revision: 1 } });
    await h.regular(2, 'amber casa', { draft: { revision: 1, activation: 10 } });
    await h.regular(9, '', { changedWords: undefined, status: 'recovered' });
    expect(h.pill()).toBeUndefined();
    await h.regular(10, '', { changedWords: undefined, status: 'gap' });
    expect(h.pill()).toBe('Transcription gap. Other speech is kept.');
    expect(h.target.textContent).not.toContain('amber');
    // The notice keeps its own four seconds when the piece ends beneath it.
    await h.advance(2_000);
    await h.closePiece();
    await h.advance(1_999);
    expect(h.pill()).toStartWith('Transcription gap. Other speech is kept.');
    expect(h.target.querySelector('[data-preview-clip]')!.hasAttribute('hidden')).toBeTrue();
    await h.advance(1);
    expect(h.pill()).toBe('amber casa');
  } finally { await h.cleanup(); }
}, 60_000);

test('the expanded overlay says what the recording does and shows no live words', async () => {
  const h = await liveOverlay();
  try {
    await h.click('.matrix-shell');
    await h.hold();
    expect(h.detail()).toStartWith('Listening');
    await h.live(0, 'Amber kettles');
    expect(h.detail()).toStartWith('Listening');
    expect(h.target.textContent).not.toContain('Amber');
    await h.release();
    expect(h.detail()).toStartWith('Finalizing');
    await h.seal();
    expect(h.detail()).toStartWith('Transcribing');
    await h.finish('Amber kettles whistle');
    expect(h.detail()).toBe('Transcript ready Amber kettles whistle');
    expect(h.spoken).toEqual({ polite: ['Recording', 'Transcribing', 'Transcript ready'], alert: [] });
  } finally { await h.cleanup(); }
}, 60_000);

test('live words of another recording, session or job never show', async () => {
  const h = await liveOverlay(true);
  try {
    await h.hold({ started: false });
    await h.live(0, 'Before its job');
    expect(h.pill()).toBeUndefined();
    await h.job('transcribing');
    await h.live(1, 'Amber kettles');
    for (const more of [{ dictationId: 'another' }, { sessionId: 'another' }, { jobSequence: JOB - 1 }, { jobSequence: JOB + 1 }]) {
      await h.live(2, 'Stale words', more);
      expect([more, h.pill()]).toEqual([more, 'Amber kettles']);
    }
    await h.live(0, 'Older words');
    expect(h.pill()).toBe('Amber kettles');
    await h.live(2, 'Amber kettles whistle');
    expect(h.pill()).toBe('Amber kettles whistle');
  } finally { await h.cleanup(); }
}, 60_000);

test('a live dictation that fails or is canceled takes its words with it, and only the failure alerts, once', async () => {
  const message = 'The provider could not transcribe the recording.';
  for (const canceled of [false, true]) {
    const h = await liveOverlay(true);
    try {
      await h.hold();
      await h.live(0, 'Amber kettles');
      if (canceled) {
        void h.runtime.cancelRecording();
        await h.settle();
      } else {
        await h.release();
        await h.seal();
        await h.fail({ code: 'provider_failed', message });
      }
      await h.live(1, 'Late words');
      expect(h.target.textContent).not.toContain('Amber');
      expect(h.target.textContent).not.toContain('Late');
      expect([canceled, h.spoken.alert]).toEqual([canceled, canceled ? [] : [message]]);
      expect(h.commands).not.toContain('deliver_transcript');
    } finally { await h.cleanup(); }
  }
}, 60_000);

test.each([
  ['words', [[0, 'Amber kettles']], [[1, 'Amber kettles whistle']]],
  ['words and their edits', [[1, 'Amber kettle', { draft: { revision: 1 } }], [2, 'Amber kettles', { draft: { revision: 1, activation: 10 } }]],
    [[4, 'Amber kettles whistle', { draft: { revision: 2 } }], [5, 'Amber kettles whistle', { draft: { revision: 2, activation: 10 } }]]]
] as [string, [number, string, Payload?][], [number, string, Payload?][]][])('a local fallback replaces the live %s, and none of them come back', async (_, heard, late) => {
  const notice = 'Using local fallback…', local = 'Quiet lanterns drift';
  const h = await liveOverlay(true);
  try {
    await h.hold();
    for (const words of heard) await h.live(...words);
    expect(h.pill()).toBe('Amber kettles');
    await h.job('fallback_pending');
    for (const words of late) {
      await h.live(...words);
      expect(h.pill()).toBe(notice);
    }
    await h.endCorrection(10);
    expect(h.pill()).toBe(notice);
    await h.release();
    await h.seal();
    await h.job('fallback_running');
    expect(h.pill()).toBe(notice);
    await h.finish(local, { providerId: 'local', providerModel: 'parakeet-v3-q8-0', fallbackFrom: defaultSettings.providerId });
    expect(h.pill()).toBe(`On this Mac ${local}`);
    expect(h.spoken).toEqual({ polite: ['Recording', notice, 'Transcribed on this Mac.'], alert: [] });
  } finally { await h.cleanup(); }
}, 60_000);

// Keep: what native reports as Live streams and costs more, so the overlay must not name Regular or another provider.
test.each([
  ['ElevenLabs', 'elevenlabs-scribe-v3', 'scribe_v3'], ['Deepgram', 'deepgram-nova-3', 'nova-3']
] as const)('the overlay names the mode that native reports for %s, and a live dictation shows the states it has', async (company, activeProviderId, model) => {
  const liveName = { 'scribe_v3': 'scribe_v3_live', 'nova-3': 'nova-3-live' }[model];
  const selected = { activeProviderId };
  for (const [route, name] of [
    [{ ...selected, live: true }, `${company} / ${liveName}`], [selected, `${company} / ${model}`],
    [{ ...selected, live: true, transcriptionSource: 'local', localModel: 'parakeet-v3-q8-0' }, 'Local · Parakeet v3 Q8_0']
  ] as const) {
    const h = await liveOverlay(false, route);
    try {
      await h.click('.matrix-shell');
      expect(h.target.querySelector('.idle-grid dd')!.textContent).toBe(name);
      await h.hold();
      // Connecting and the first seconds of audio look like any recording.
      await h.advance(2_000);
      expect(h.detail()).toStartWith('Listening');
      expect(h.detail()).toEndWith(`Next recording · ${name}`);
      expect(h.spoken).toEqual({ polite: ['Recording'], alert: [] });
    } finally { await h.cleanup(); }
  }
  const h = await liveOverlay(false, { ...selected, live: true });
  try {
    await h.hold();
    await h.advance(2_000);
    expect([h.pill(), h.tone(), h.spoken.polite]).toEqual([undefined, 'active', ['Recording']]);
    await h.live(0, '');
    await h.advance(500);
    expect([h.pill(), h.tone()]).toEqual([undefined, 'active']);
    await h.live(1, 'Amber kettle');
    await h.advance(1_000);
    const [amber] = h.words();
    await h.live(2, 'Amber lanterns drift', { changedWords: [{ start: 1, end: 2 }] });
    await h.advance(1_000);
    expect(h.pill()).toBe('Amber lanterns drift');
    expect(h.words()[0]).toBe(amber);
    await h.live(3, 'Stale words', { dictationId: 'another' });
    expect(h.pill()).toBe('Amber lanterns drift');
    await h.release();
    await h.seal();
    expect(h.tone()).toBe('loading');
    await h.finish('Amber lanterns drift on', { providerId: activeProviderId, providerModel: liveName });
    await h.advance(6_000);
    expect([h.pill(), h.tone()]).toEqual([undefined, 'idle']);
    expect(h.spoken).toEqual({ polite: ['Recording', 'Transcribing', 'Transcript ready'], alert: [] });
    expect(h.commands.filter(command => ['deliver_transcript', 'transcribe_audio_artifact'].includes(command))).toHaveLength(2);
  } finally { await h.cleanup(); }
}, 60_000);

const hostedFinal = { activation: 11, tailStart: 0 };
const heard = 'Hello, mañana en caza.', accepted = 'Hello, mañana en casa.';
type Overlay = Awaited<ReturnType<typeof liveOverlay>>;
const laidOut = (reducedMotion = false) => liveOverlay(reducedMotion, undefined, { layout: true });
const count = (h: Overlay, command: string) => h.commands.filter(name => name === command).length;

/** A recording with these words on screen, up to the point where native has the finished text. */
async function dictate(h: Overlay, route: 'live' | 'regular' = 'live', words = heard) {
  await h.hold();
  await h.closePiece();
  if (words) await h[route](1, words, route === 'live' ? { draft: { revision: 1 } } : {});
  await h.play(1_500);
  await h.release();
  await h.seal();
}

/** The text went out and was reported once each, as native made it, and nothing took the focus. */
function checkDelivered(h: Overlay, text: string, { delivery = { pasteAfterTranscription: true, restoreClipboard: true }, saved = true } = {}) {
  expect(h.deliveries.map(({ request }) => request)).toEqual([{ text, ...delivery,
    proof: { intentId: expect.any(String), artifactId: 'artifact-1', sessionId: 'session-1', transcriptId: 'result' } }]);
  expect(h.clipboard).toEqual([{ text, isProtected: true }]);
  expect(h.reports).toEqual(saved ? [{ intentId: expect.any(String), sessionId: 'session-1', transcriptId: 'result',
    insertionMode: delivery.pasteAfterTranscription ? 'pasted' : 'copied' }] : []);
  expect(count(h, 'copy_transcript')).toBe(0);
  expect(count(h, 'transcribe_audio_artifact')).toBe(1);
  expect(h.windowCalls.filter(command => command.includes('focus'))).toEqual([]);
  expect(h.window.document.activeElement).toBe(h.window.document.body);
}

// Keep: the user reads what a hosted model made of their words before it goes out, once. The words that stay are the same
// nodes. Without the display the text would go out while the screen still shows the speech, or nothing.
const rows = 'One two tres cuatro cinco seis siete ocho nueve diez. '.repeat(4);
const long = '🎧 dictado ' + 'voz '.repeat(764) + accepted;
test.each([
  ['changed', heard, accepted, accepted],
  ['confirmed unchanged', accepted, accepted, accepted],
  ['without any speech before', '', accepted, accepted],
  ['longer than the preview', heard, rows + accepted, undefined],
  ['longer than native sends', heard, long, undefined],
  ['in two languages', 'Send the informe to Ana mañana', 'Send the informe to Ana, mañana.', 'Send the informe to Ana, mañana.'],
  ['with words taken out', 'we we we should go', 'we should go', 'we should go'],
  ['with its own white space', 'first line second', ' first  line\n\nsecond ', 'first line second']
] as const)('an accepted text %s is on screen before its one delivery', async (_, before, text, seen) => {
  for (const route of ['live', 'regular'] as const) for (const reducedMotion of [false, true]) {
    const h = await laidOut(reducedMotion);
    try {
      await dictate(h, route, before);
      const [first] = h.words();
      const answer = h.holdDelivery();
      const tailStart = text === long ? '🎧 dictado '.length : 0;
      await h.finish(text, {}, { hostedFinal: { ...hostedFinal, tailStart } });
      if (before !== text || reducedMotion) expect(h.deliveries).toEqual([]);
      await h.play(320);
      expect(h.deliveries).toHaveLength(1);
      const [delivery] = h.deliveries;
      if (seen) expect(delivery.seen).toBe(seen);
      else {
        expect(delivery.seen).toEndWith(accepted);
        expect(text.replace(/\s+/g, ' ')).toContain(delivery.seen);
      }
      const shown = h.target.querySelector('[data-preview-content]')!.textContent!;
      expect(shown.trim()).toBe(text.slice(tailStart).trim());
      if (seen === accepted && before && !reducedMotion) expect(h.words()[0]).toBe(first);
      expect(h.target.querySelectorAll('.preview-outgoing, .preview-concealed, [data-preview-caret]')).toHaveLength(0);
      await answer();
      checkDelivered(h, text);
      await h.play(5_000);
      expect([h.pill(), h.tone()]).toEqual([undefined, 'idle']);
    } finally { await h.cleanup(); }
    expect(h.timers.size).toBe(0);
  }
}, 120_000);

// Keep: speech takes two seconds to go after the stop, and a correction can take longer. Its text still shows, and it stays
// while the paste takes its time.
test('a text that comes after the speech has gone shows first, stays for a slow paste, and then fades', async () => {
  const h = await laidOut();
  try {
    await dictate(h, 'regular');
    await h.play(2_600);
    expect(h.pill()).toBeUndefined();
    const answer = h.holdDelivery();
    await h.finish(accepted, {}, { hostedFinal });
    await h.play(400);
    expect(h.deliveries.map(({ seen }) => seen)).toEqual([accepted]);
    await h.play(3_000);
    expect(h.pill()).toBe(accepted);
    await answer();
    await h.play(600);
    expect(h.pill()).toBeUndefined();
    checkDelivered(h, accepted);
  } finally { await h.cleanup(); }
}, 60_000);

// Keep: a strike shows both the old and the new words. The finished text shows neither the strike nor what waited behind it.
test('a pending strike gives way to the finished text, and only its own changes glow', async () => {
  const h = await laidOut();
  const glows = () => [...h.target.querySelectorAll('.preview-replaced')].map(node => node.textContent);
  try {
    await h.hold();
    await h.closePiece();
    await h.regular(1, 'open git hub caza', { draft: { revision: 1 } });
    await h.play(1_000);
    await h.regular(4, 'open GitHub caza', { draft: { revision: 2 }, changedWords: [{ start: 5, end: 11 }],
      corrections: { tailStart: 0, baseOrdinal: 1, edits: [{ start: 5, end: 11, fromStart: 5, fromEnd: 12 }] } });
    await h.play(32);
    expect(h.target.querySelectorAll('.preview-outgoing')).toHaveLength(2);
    await h.release();
    await h.seal();
    await h.finish('open GitHub casa', {}, { hostedFinal, corrections: { tailStart: 0, baseOrdinal: 4,
      edits: [{ start: 12, end: 16, fromStart: 12, fromEnd: 16 }] } });
    expect(h.target.querySelectorAll('.preview-outgoing')).toHaveLength(0);
    await h.play(48);
    expect(h.deliveries.map(({ seen }) => seen)).toEqual(['open GitHub casa']);
    expect(glows()).toEqual(['casa']);
    await h.play(600);
    expect(h.pill()).toBeUndefined();
  } finally { await h.cleanup(); }
}, 60_000);

// Keep: neither a text that the user reads already nor one that no hosted model touched waits for anything. No frame and no
// time passes here between native's answer and the paste.
test.each([
  ['with the correction off', undefined, accepted, undefined],
  ['after a notice only', undefined, accepted, { correctionNotice: 'timeout', correctionActivation: 11 }],
  ['with the answer that is on screen', { draft: { revision: 1, activation: 11 } }, accepted, { hostedFinal }],
  ['with the speech that is on screen', undefined, heard, { hostedFinal }]
] as const)('a text %s goes out at once', async (_, edit, text, result) => {
  const h = await laidOut();
  try {
    await h.hold();
    await h.live(1, heard, { draft: { revision: 1 } });
    await h.play(1_000);
    if (edit) await h.live(2, accepted, { ...edit, changedWords: [{ start: 17, end: 21 }] });
    await h.play(1_000);
    await h.release();
    await h.seal();
    await h.play(32);
    const words = h.words(), glows = h.target.querySelectorAll('.preview-replaced').length;
    await h.finish(text, {}, result);
    checkDelivered(h, text);
    expect(h.deliveries[0].seen).toBe(edit ? accepted : heard);
    if (text === h.pill()) expect(h.words()).toEqual(words);
    expect(h.target.querySelectorAll('.preview-replaced')).toHaveLength(glows);
    await h.play(300);
    expect(h.pill()).toBe(result && 'correctionNotice' in result ? 'AI Correction timed out' : undefined);
  } finally { await h.cleanup(); }
}, 60_000);

// Keep: a display that never comes costs 400 ms at most, whatever holds it, and what missed its time never shows.
test.each(['frames', 'window'] as const)('stalled %s hold the text back for 400 ms and no longer', async stalled => {
  const h = await laidOut();
  try {
    await dictate(h, 'live', '');
    if (stalled === 'window') h.holdWindow();
    await h.finish(accepted, {}, { hostedFinal });
    const pass = (ms: number) => stalled === 'frames' ? h.stall(ms) : h.play(ms);
    await pass(399);
    expect(h.deliveries).toEqual([]);
    await pass(1);
    checkDelivered(h, accepted);
    for (let i = 0; i < 20; i++) {
      await h.play(16);
      expect(h.pill() ?? '').not.toContain('casa');
    }
  } finally { await h.cleanup(); }
  expect(h.timers.size).toBe(0);
}, 60_000);

// Keep: a window that fails cannot show the text any more, so nothing is left to wait for. The user hears of it once, and the
// next text shows first again.
test.each(['plugin:window|set_size', 'position_overlay', 'plugin:window|show'])('a failed %s lets the text go at once, and the next one shows again', async command => {
  for (const hasOlder of [false, true]) for (const reducedMotion of [false, true]) {
    const h = await laidOut(reducedMotion), index = hasOlder ? 1 : 0;
    const next = async (words: string, index: number) => {
      await h.hold({ started: false });
      await h.job('transcribing', { jobSequence: JOB + index });
      await h.closePiece();
      if (words) await h.regular(1, words, { jobSequence: JOB + index });
      await h.play(1_000);
      await h.release();
      await h.seal();
    };
    try {
      await next('', 0);
      if (hasOlder) await next('', 1);
      const fail = h.holdWindow(command);
      await h.finish(accepted, {}, { hostedFinal }, index);
      await h.play(100);
      expect([h.deliveries.length, h.spoken.alert]).toEqual([0, []]);
      await fail();
      expect([h.pill(), h.tone(), h.spoken.alert]).toEqual([undefined, 'error', ['synthetic window failure']]);
      if (hasOlder) {
        expect(h.deliveries).toEqual([]);
        await h.finish('Older words.', { id: 'older' }, { hostedFinal });
      }
      expect(h.deliveries.map(({ request }) => (request as { text: string }).text)).toEqual([...(hasOlder ? ['Older words.'] : []), accepted]);
      expect(h.reports).toHaveLength(index + 1);
      for (let i = 0; i < 40; i++) {
        expect(h.pill()).toBeUndefined();
        await h.play(16);
      }

      await next(heard, index + 1);
      await h.finish('Now in casa.', { id: 'next' }, { hostedFinal }, index + 1);
      expect(h.deliveries).toHaveLength(index + 1);
      await h.play(100);
      expect(h.deliveries.slice(index + 1).map(({ seen }) => seen)).toEqual(['Now in casa.']);
      expect([h.reports.length, h.spoken.alert.length]).toEqual([index + 2, 1]);
      expect(h.commands.filter(name => name.startsWith('cancel'))).toEqual([]);
      expect(h.windowCalls.filter(name => name.includes('focus'))).toEqual([]);
      expect(h.window.document.activeElement).toBe(h.window.document.body);
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Keep: the window can fail before the text comes, and native's next state takes that error away. A text that is the speech
// itself changes nothing in the preview, and still has to get its window back.
test('a text that equals the speech shows first after the window has failed at the stop', async () => {
  const h = await laidOut();
  try {
    await h.hold();
    await h.live(1, heard, { draft: { revision: 1 } });
    await h.play(1_000);
    await h.capture('recording', { elapsedMs: 545_000 });
    await h.play(500);
    expect(h.target.querySelector('[data-recording-limit]')).not.toBeNull();
    const fail = h.holdWindow();
    await h.release();
    await fail();
    await h.seal();
    await h.play(100);
    expect([h.pill(), h.words().length]).toEqual([undefined, 0]);
    await h.finish(heard, {}, { hostedFinal });
    expect(h.deliveries).toEqual([]);
    await h.play(320);
    expect(h.deliveries.map(({ seen }) => seen)).toEqual([heard]);
  } finally { await h.cleanup(); }
}, 60_000);

// Keep: with automatic paste off the text only goes to the clipboard. The user has to see it first all the same, and History
// hears of one copy, if it has the text at all.
test.each([
  ['changed', heard, accepted],
  ['confirmed unchanged', accepted, accepted],
  ['without any speech before', '', accepted],
  ['with its own white space', 'first line second', ' first  line\n\nsecond ']
] as const)('an accepted text %s is on screen before its one protected copy', async (_, before, text) => {
  for (const [saved, restoreClipboard, reducedMotion] of [[true, true, false], [true, false, true], [false, true, false]]) {
    const h = await laidOut(reducedMotion), delivery = { pasteAfterTranscription: false, restoreClipboard };
    try {
      await dictate(h, 'regular', before);
      await h.finish(text, {}, { hostedFinal, delivery,
        persistence: saved ? { saved } : { saved, errorCode: 'history_write_failed' } });
      // The error of a failed save takes the place of the text, so nothing is left to wait for.
      if (saved && (before !== text || reducedMotion)) expect([h.deliveries, h.clipboard]).toEqual([[], []]);
      await h.play(320);
      if (saved) expect(h.deliveries.map(({ seen }) => seen)).toEqual([text.trim().replace(/\s+/g, ' ')]);
      checkDelivered(h, text, { delivery, saved });
      expect(h.spoken.alert).toHaveLength(saved ? 0 : 1);
      await h.play(5_000);
      expect([h.pill(), h.deliveries.length]).toEqual([undefined, 1]);
    } finally { await h.cleanup(); }
    expect(h.timers.size).toBe(0);
  }
}, 60_000);

test('a protected copy waits for the older text, and one that fails is reported and told once', async () => {
  const delivery = { pasteAfterTranscription: false, restoreClipboard: true };
  const h = await laidOut();
  try {
    await dictate(h, 'regular', 'older words');
    await h.hold({ started: false });
    await h.job('transcribing', { jobSequence: JOB + 1 });
    await h.closePiece();
    await h.regular(1, heard, { jobSequence: JOB + 1 });
    await h.play(1_000);
    await h.release();
    await h.seal();
    await h.finish(accepted, { id: 'newest' }, { hostedFinal, delivery }, 1);
    await h.play(1_000);
    expect([h.pill(), h.clipboard]).toEqual([accepted, []]);
    await h.finish('Older words.', {}, { hostedFinal, delivery });
    expect(h.clipboard.map(({ text }) => text)).toEqual(['Older words.', accepted]);
    expect(h.deliveries.map(({ seen }) => seen)).toEqual([accepted, accepted]);
    expect(h.reports.map(report => (report as { insertionMode: string }).insertionMode)).toEqual(['copied', 'copied']);
  } finally { await h.cleanup(); }

  const failing = await laidOut();
  try {
    await dictate(failing);
    const answer = failing.holdDelivery();
    await failing.finish(accepted, {}, { hostedFinal, delivery });
    await failing.play(100);
    expect(failing.deliveries.map(({ seen }) => seen)).toEqual([accepted]);
    await answer({ code: 'clipboard_failed', message: 'Clipboard failed' });
    expect(failing.reports).toEqual([expect.objectContaining({ insertionMode: 'failed', errorCode: 'clipboard_failed' })]);
    expect([failing.tone(), failing.spoken.alert.length, failing.clipboard]).toEqual(['error', 1, []]);
    await failing.play(5_000);
    expect([failing.deliveries.length, failing.pill()]).toEqual([1, undefined]);
  } finally { await failing.cleanup(); }
}, 60_000);

// Keep: the limit is one for the text, whoever asked for the wait first. At its end the overlay keeps words that a frame has
// shown, and takes back those that none has.
test('a wait that another listener never ends stops after 400 ms and spares only words that were on screen', async () => {
  for (const draws of [true, false]) {
    const h = await liveOverlay(false, undefined, { layout: true, first(event) {
      if (event.type === 'transcript_completed') event.hostedFinal?.awaitPaint(new Promise(() => {}));
    } });
    try {
      await dictate(h, 'live', '');
      const answer = h.holdDelivery();
      await h.finish(accepted, {}, { hostedFinal });
      await (draws ? h.play(399) : h.stall(399));
      expect([draws, h.deliveries]).toEqual([draws, []]);
      await (draws ? h.play(1) : h.stall(1));
      expect([draws, h.deliveries.length]).toEqual([draws, 1]);
      await h.play(320);
      expect([draws, h.pill()]).toEqual([draws, draws ? accepted : undefined]);
      await answer();
      checkDelivered(h, accepted);
      await h.play(5_000);
      expect([h.pill(), h.tone()]).toEqual([undefined, 'idle']);
    } finally { await h.cleanup(); }
    expect(h.timers.size).toBe(0);
  }
}, 60_000);

// Keep: the failure before a retry has cleared the preview already. A cancellation takes the finished text of the retry away all
// the same, while it waits to be seen and while its delivery runs.
test('a canceled retry takes its finished text off the screen at once', async () => {
  for (const isPainted of [false, true]) {
    const h = await laidOut();
    try {
      await dictate(h);
      await h.fail({ code: 'local_failed', message: 'Local transcription failed.', stage: 'local',
        recovery: { token: 'claim', expiresInMs: 60_000, destinationEpoch: 0 } });
      let id = 0;
      h.runtime.subscribe(event => { if (event.type === 'dictation_actions_changed' && event.recovery) id = event.recovery.id; })();
      void h.runtime.retryLocal(id);
      await h.settle();
      await h.job('transcribing', { jobSequence: JOB + 1 });
      const answer = h.holdDelivery();
      await h.finish(accepted, {}, { hostedFinal }, 1);
      if (isPainted) await h.play(320);
      expect([h.pill(), h.deliveries.length]).toEqual([accepted, isPainted ? 1 : 0]);
      await h.runtime.cancelRecording();
      await h.settle();
      for (let i = 0; i < 40; i++) {
        expect([isPainted, i, h.pill()]).toEqual([isPainted, i, undefined]);
        await h.play(16);
      }
      await answer();
      expect([h.deliveries.length, h.reports]).toEqual([isPainted ? 1 : 0, []]);
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Keep: whatever takes the place of the text releases its delivery at once, and the text does not come back up. Only the user
// who cancels it, or the end of the overlay, keeps it from going out.
const interruptions: Record<string, [number, (h: Overlay) => unknown]> = {
  'a hidden document': [1, h => {
    Object.defineProperty(h.window.document, 'hidden', { configurable: true, value: true });
    h.hidden(true);
  }],
  'a page that goes away': [1, h => h.window.dispatchEvent(new h.window.Event('pagehide'))],
  'the expanded overlay': [1, h => h.click('.matrix-shell')],
  'the end of its activation': [1, h => h.endCorrection(11)],
  'a new recording': [1, h => h.runtime.startRecording()],
  'another capture of the same dictation': [1, h => h.capture('recording', { sessionId: 'next' })],
  'a listener that fails': [1, h => h.play(320)],
  'a cancel': [0, h => h.runtime.cancelRecording()],
  'a cancel of this job': [0, h => {
    let id: number | undefined;
    h.runtime.subscribe(event => { if (event.type === 'dictation_actions_changed') id = event.pendingJob; })();
    expect(id).toBeDefined();
    return h.runtime.cancelRecording(id);
  }],
  'the end of the overlay': [0, h => h.unmount()]
};
test.each(Object.keys(interruptions))('%s ends the wait for the display', async name => {
  const [delivered, interrupt] = interruptions[name];
  for (const frames of [0, 1]) {
    const h = await laidOut();
    try {
      await dictate(h);
      if (name === 'a listener that fails') h.runtime.subscribe(event => {
        if (event.type === 'transcript_completed') throw new Error('synthetic');
      });
      await h.finish(accepted, {}, { hostedFinal });
      await h.play(16 * frames);
      expect(h.deliveries).toEqual([]);
      await interrupt(h);
      await h.settle();
      expect([frames, h.deliveries.length]).toEqual([frames, delivered]);
      if (name === 'a listener that fails') continue;
      for (let i = 0; i < 40; i++) {
        await h.play(16);
        expect(h.pill() ?? '').not.toContain('casa');
      }
      expect([h.deliveries.length, h.reports.length]).toEqual([delivered, delivered]);
      expect(h.spoken.alert).toEqual([]);
    } finally { await h.cleanup(); }
    expect(h.timers.size).toBe(0);
  }
}, 60_000);

// Keep: another listener hears of everything before the overlay does. When it hangs, or fails at what takes the text away, the
// text still leaves the screen at once, a wait ends with it, and a cancellation reaches native.
test.each(Object.keys(interruptions).filter(name => name !== 'a listener that fails'))('%s takes the text away behind a broken listener', async name => {
  const [delivered, interrupt] = interruptions[name];
  for (const [stage, before, stalls, holds] of [
    ['before a frame', heard, true, false], ['on screen', heard, true, false], ['on screen from before', accepted, true, false],
    ['before a frame', heard, false, false], ['being pasted', heard, false, true], ['from before and being pasted', accepted, false, true]
  ] as const) for (const throws of stalls ? [false, true] : [true]) {
    // A recording that a listener keeps from starting takes nothing away.
    if (throws && name === 'a new recording') continue;
    let isBroken = false;
    const h = await liveOverlay(false, undefined, { layout: true, first(event) {
      if (stalls && event.type === 'transcript_completed') event.hostedFinal?.awaitPaint(new Promise(() => {}));
      if (isBroken) throw new Error('synthetic');
    } });
    const at = [stage, stalls, throws];
    try {
      await dictate(h, 'live', before);
      const answer = holds ? h.holdDelivery() : undefined;
      await h.finish(accepted, {}, { hostedFinal });
      if (stage !== 'before a frame') await h.play(320);
      expect([...at, h.deliveries.length, h.pill()]).toEqual([...at, holds ? 1 : 0, accepted]);
      isBroken = throws;
      await interrupt(h);
      await h.settle();
      isBroken = false;
      expect([...at, h.deliveries.length]).toEqual([...at, holds ? 1 : delivered]);
      expect([...at, count(h, 'cancel_transcription_job')]).toEqual([...at, delivered ? 0 : 1]);
      expect(h.pill() ?? '').not.toContain('casa');
      await h.play(480);
      expect(h.pill() ?? '').not.toContain('casa');
      await answer?.();
      expect([...at, h.deliveries.length, h.reports.length]).toEqual([...at, holds ? 1 : delivered, delivered]);
      expect(h.spoken.alert).toEqual([]);
    } finally { isBroken = false; await h.cleanup(); }
    expect(h.timers.size).toBe(0);
  }
}, 60_000);

// Keep: the end of a permission first puts the speech back and then says why. A listener that fails at either keeps no edit up.
test('an edit whose model ended leaves the screen behind a listener that fails, while the user speaks and after', async () => {
  for (const hasStopped of [false, true]) {
    let isBroken = false;
    const h = await liveOverlay(false, undefined, { layout: true, first() { if (isBroken) throw new Error('synthetic'); } });
    try {
      await h.hold();
      await h.live(1, heard, { draft: { revision: 1 } });
      await h.play(1_000);
      await h.live(2, accepted, { draft: { revision: 1, activation: 11 }, changedWords: [{ start: 17, end: 21 }] });
      await h.play(1_000);
      if (hasStopped) { await h.release(); await h.seal(); }
      expect(h.pill()).toBe(accepted);
      isBroken = true;
      await h.endCorrection(11);
      isBroken = false;
      await h.play(500);
      expect([hasStopped, h.pill()]).toEqual([hasStopped, hasStopped ? undefined : heard]);
    } finally { isBroken = false; await h.cleanup(); }
  }
}, 60_000);

// Keep: an overlay that cannot show the text has nothing to wait for, whatever another listener still waits for.
test('a listener that hangs does not hold back a text that the overlay cannot show', async () => {
  for (const reason of ['a failed window', 'a hidden document']) {
    const h = await liveOverlay(false, undefined, { layout: true, first(event) {
      if (event.type === 'transcript_completed') event.hostedFinal?.awaitPaint(new Promise(() => {}));
    } });
    try {
      await dictate(h, 'live', '');
      const fail = reason === 'a failed window' ? h.holdWindow('position_overlay') : undefined;
      if (!fail) await interruptions[reason][1](h);
      await h.finish(accepted, {}, { hostedFinal });
      if (fail) {
        await h.play(100);
        expect(h.deliveries).toEqual([]);
        await fail();
      }
      expect([reason, h.deliveries.length]).toEqual([reason, 1]);
      await h.play(480);
      expect(h.pill()).toBeUndefined();
      checkDelivered(h, accepted);
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Keep: a word keeps its box when it or what paints its glyphs does not render. It can also lose its box, or stand above the
// clip like the rows that have scrolled out. Such a text is not on screen, and one that was there before is not any more.
// Without the rule the same texts go out at 100 ms, and at once.
test.each([
  ['[data-preview-word]:last-of-type', { opacity: '0' }],
  ['[data-preview-word]:last-of-type .preview-reveal', { opacity: '0' }],
  ['[data-preview-word]:last-of-type .preview-reveal', { display: 'none' }],
  ['[data-preview-word]:last-of-type .preview-reveal::after', { opacity: '0' }],
  ['[data-preview-word]:last-of-type .preview-reveal::after', { display: 'none' }],
  ['[data-preview-word]:nth-of-type(2)', { display: 'none' }],
  ['[data-preview-word]:nth-of-type(2)', { transform: 'translateY(-85px)' }]
] as const)('a text with a word that does not render waits for it: %s %j', async (selector, rule) => {
  for (const before of [heard, accepted]) for (const [isHidden, returns] of [[false, false], [true, true], [true, false]]) {
    const h = await laidOut(), at = [before, isHidden, returns];
    try {
      await dictate(h, 'live', before);
      if (isHidden) h.rules!.set(selector, rule);
      await h.finish(accepted, {}, { hostedFinal });
      expect([...at, h.deliveries.length]).toEqual([...at, !isHidden && before === accepted ? 1 : 0]);
      await h.play(100);
      expect([...at, h.deliveries.length]).toEqual([...at, isHidden ? 0 : 1]);
      if (returns) {
        h.rules!.clear();
        await h.play(48);
      } else if (isHidden) {
        await h.play(299);
        expect([...at, h.deliveries]).toEqual([...at, []]);
        await h.play(1);
      }
      checkDelivered(h, accepted);
      if (returns || !isHidden) expect(h.deliveries[0].seen).toBe(accepted);
      else expect([h.deliveries[0].seen, h.pill()]).toEqual([selector.includes('last') ? 'Hello, mañana en' : 'Hello, en casa.', undefined]);
    } finally { await h.cleanup(); }
  }
}, 60_000);

// Keep: only the rows that have scrolled out of a long text go unread. A word of the rows that show is missed wherever it
// stands in them, also when it looks like the end of the rows above: the first one of its row, lifted by just one row.
test('a long text waits for each word of the rows that show, and for none of those that have scrolled out', async () => {
  const text = rows + accepted, words = text.split(' ');
  // The two rows in the clip start with "tres", and the last of them with "diez.".
  const shown = 'tres cuatro cinco seis siete ocho nueve diez. Hello, mañana en casa.';
  const places = { 'in a row above': 2, 'first in the clip': words.lastIndexOf('tres') + 1, 'in the last row': words.lastIndexOf('mañana') + 1 };
  const early: unknown[] = [], late: unknown[] = [];
  for (const before of [heard, text]) for (const rule of [undefined, { display: 'none' }, { transform: 'translateY(-18px)' }, { transform: 'translateY(-85px)' }]) {
    for (const [where, place] of Object.entries(places)) {
      const h = await laidOut(), at = [before === text ? 'reused' : 'fresh', where, rule];
      try {
        await dictate(h, 'live', before);
        if (rule) h.rules!.set(`[data-preview-word]:nth-of-type(${place})`, rule);
        await h.finish(text, {}, { hostedFinal });
        await h.play(399);
        if (rule && where !== 'in a row above') early.push(...h.deliveries.map(({ seen }) => [...at, seen]));
        else if (!h.deliveries[0]?.seen.endsWith(shown)) late.push([...at, h.deliveries]);
        await h.play(1);
        checkDelivered(h, text);
      } finally { await h.cleanup(); }
    }
  }
  expect({ early, late }).toEqual({ early: [], late: [] });
}, 60_000);

test('an answer of a model that ended before the text came goes out without a display', async () => {
  const h = await laidOut();
  try {
    await dictate(h);
    await h.endCorrection(11);
    await h.finish(accepted, {}, { hostedFinal, corrections: { tailStart: 0, baseOrdinal: 1, edits: [{ start: 17, end: 22 }] } });
    checkDelivered(h, accepted);
    for (let i = 0; i < 20; i++) {
      await h.play(16);
      expect(h.pill() ?? '').not.toContain('casa');
    }
  } finally { await h.cleanup(); }
}, 60_000);

// Keep: texts go out in the order of their recordings. The display of the newest one neither passes an older one nor waits for
// it, and an older one takes no display over.
test('the text of an older recording goes out first, and the newest one keeps its display meanwhile', async () => {
  const h = await laidOut();
  try {
    await dictate(h, 'regular', 'older words');
    await h.hold({ started: false });
    await h.job('transcribing', { jobSequence: JOB + 1 });
    await h.closePiece();
    await h.regular(1, heard, { jobSequence: JOB + 1 });
    await h.play(1_000);
    await h.release();
    await h.seal();
    await h.finish(accepted, { id: 'newest' }, { hostedFinal }, 1);
    await h.play(3_000);
    expect(h.deliveries).toEqual([]);
    expect(h.pill()).toBe(accepted);
    await h.finish('Older words.', {}, { hostedFinal });
    expect(h.deliveries.map(({ request }) => (request as { text: string }).text)).toEqual(['Older words.', accepted]);
    expect(h.deliveries.map(({ seen }) => seen)).toEqual([accepted, accepted]);
    await h.play(600);
    expect(h.pill()).toBeUndefined();
    expect(h.reports).toHaveLength(2);
  } finally { await h.cleanup(); }
}, 60_000);

// Keep: History and the paste each fail on their own. The text goes out either way, once.
test('a text that could not be saved goes out without a report, and a failed paste is reported once', async () => {
  for (const failure of ['save', 'paste']) {
    const h = await laidOut();
    try {
      await dictate(h);
      const answer = h.holdDelivery();
      await h.finish(accepted, {}, { hostedFinal, ...(failure === 'save' && { persistence: { saved: false, errorCode: 'history_write_failed' } }) });
      await h.play(100);
      expect(h.deliveries).toHaveLength(1);
      await answer(failure === 'paste' ? { code: 'insertion_failed', message: 'Paste failed' } : undefined);
      expect(h.reports).toEqual(failure === 'save' ? [] : [expect.objectContaining({ insertionMode: 'failed', errorCode: 'insertion_failed' })]);
      expect([failure, h.tone(), h.spoken.alert.length]).toEqual([failure, 'error', 1]);
      await h.play(5_000);
      expect([h.deliveries.length, h.pill()]).toEqual([1, undefined]);
    } finally { await h.cleanup(); }
  }
}, 60_000);
