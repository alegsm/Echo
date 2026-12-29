import { expect, test } from 'bun:test';
import type { HTMLButtonElement, HTMLOptionElement, HTMLSelectElement } from 'happy-dom';
import { defaultSettings, keyAccount, providerOptions, type EchoSettings, type HostedFallback, type ProviderId } from '../src/lib/core/settings';
import type { AppleSnapshot } from '../src/lib/runtime/desktop/apple-speech-client';
import type { ModelId, ModelStatus } from '../src/lib/runtime/desktop/local-model-client';
import { clientHarness } from './helpers/mount-svelte';
import { companies, nativeKeys } from './helpers/native-keys';

const q4 = 'parakeet-v3-q4-k-m', q8 = 'parakeet-v3-q8-0';
const groq = 'groq-whisper-turbo', openai = 'openai-gpt-4o-mini-transcribe', scribe = 'elevenlabs-scribe-v3';
const apple = (locale: string): HostedFallback => ({ model: 'apple-speech', locale });
const british = 'Apple Speech · English (United Kingdom) · en-GB';
const american = 'Apple Speech · English (United States) · en-US';
const saveFailed = 'Fallback couldn’t be saved. Check Local models and try again.';
const notInstalled = 'Not installed. Choose another fallback or None.';
const notReady = 'Not ready. Check Local models.';
const checking = 'Checking local models…';
const unsupported = 'Local fallback isn’t available on this device.';
const install = 'Install a local model to use fallback.';
// Native says "unsupported" before macOS 26 and off Apple silicon, "unavailable" for a missing helper and some failures, and "failed" for the rest, such as a timeout.
const none = { availability: 'unsupported', generation: null, locales: {} } as const;
const noHelper = { ...none, availability: 'unavailable' } as const;

type State = ModelStatus['state'];
type Options = {
  settings?: Partial<EchoSettings>;
  /** The file state of each model, or how its status read ends. */
  models?: Partial<Record<ModelId, State | 'failed' | 'pending'>>;
  engine?: boolean;
  speech?: Partial<AppleSnapshot> | 'failed' | 'pending';
  platform?: 'macos' | 'windows' | 'linux';
  history?: (string | undefined)[];
};

// Mounts the whole dashboard over a simulated native side with real revisions, inventories and History.
async function mount(options: Options = {}) {
  const h = await clientHarness(new URL('../src/lib/ui/dashboard/DashboardApp.svelte', import.meta.url));
  const callbacks = new Map<number, (value: unknown) => void>();
  const listeners = new Map<string, number>();
  const calls: string[] = [];
  const writes: { expectedRevision: number; patch: Record<string, unknown>; consent?: unknown }[] = [];
  const models = { [q4]: 'installed', [q8]: 'installed', ...options.models } as Record<ModelId, State | 'failed' | 'pending'>;
  let speech = options.speech ?? {};
  let engineAvailable = options.engine ?? true;
  let history = options.history ?? [];
  let revision = 7, sequence = 1, callbackId = 0;
  let barrier: Promise<void> | undefined;
  let historyBarrier: Promise<void> | undefined;
  let failure: 'refused' | 'after commit' | undefined;
  let settings: EchoSettings = { ...defaultSettings, providerKeySaved: { [groq]: true }, ...options.settings };
  const emit = (event: string, payload: unknown) => callbacks.get(listeners.get(event)!)?.({ payload });
  function commit(patch: Record<string, unknown>) {
    const next: Record<string, unknown> = { ...settings, ...patch };
    // Native storage leaves the key out of the row while no fallback is chosen.
    if (next.hostedFallback === null) delete next.hostedFallback;
    settings = next as EchoSettings;
    revision++;
  }
  const announce = () => emit('echo-settings-committed', { revision, changedFields: [] });
  const native = nativeKeys({
    items: Object.fromEntries(companies.map(company => [company, `invented-${company}`])), settings: () => settings,
    commit(patch) { commit(patch); announce(); }, emit
  });
  function modelStatus(modelId: ModelId) {
    const state = models[modelId];
    if (state === 'pending') return new Promise<object>(() => {});
    if (state === 'failed') throw new Error('private native detail');
    return { modelId, sequence: ++sequence, engineAvailable, status: {
      state, downloadedBytes: 0, totalBytes: 100, generation: `${modelId}-${sequence}`, operationId: null, error: null } };
  }
  function speechStatus() {
    if (speech === 'pending') return new Promise(() => {});
    if (speech === 'failed') throw new Error('private native detail');
    return { sequence: ++sequence, availability: 'available', generation: `g${sequence}`, revision,
      locales: { 'en-GB': 'installed', 'en-US': 'installed', 'es-ES': 'supported', 'fr-CA': 'unsupported' },
      operation: null, outcome: null, ...speech };
  }
  const page = () => history.map((fallbackFrom, i) => ({ revision: 1, record: {
    id: `t${history.length - i}`, text: 'Invented line', durationMs: 300, source: 'desktop', insertionMode: 'pasted',
    createdAt: new Date(Date.UTC(2026, 10, 6, 15) - i * 60_000).toISOString(),
    ...(fallbackFrom ? { providerId: 'local', providerModel: q8, fallbackFrom } : { providerId: groq }),
    timings: { recordingMs: 300, blobReadyMs: 0, stopToTranscriptMs: 10, uploadMs: 0 },
    audio: { byteSize: 20, mimeType: 'audio/wav' } } }));
  const desktop = { mode: 'desktop', state: 'idle', activeProviderId: groq, activeShortcut: 'Fn' };
  (h.window as any).__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: 'dashboard' } },
    transformCallback(callback: (value: unknown) => void) { callbacks.set(++callbackId, callback); return callbackId; },
    unregisterCallback(id: number) { callbacks.delete(id); },
    async invoke(command: string, args: any) {
      if (command === 'plugin:event|listen') { listeners.set(args.event, args.handler); return args.handler; }
      if (command.startsWith('plugin:')) return false;
      calls.push(command);
      if (native.handles(command)) return native.invoke(command, args);
      switch (command) {
        case 'get_local_model_status': return { catalog: { modelId: args.modelId, bytes: 100, languages: ['English'], filename: 'model',
          source: 'source', revision: 'r', sha256: 's', notice: 'n', license: 'l' }, ...await modelStatus(args.modelId) };
        case 'get_apple_speech_status': return speechStatus();
        case 'get_local_engine_status': return { sequence: 1, state: 'stopped', modelId: null, idleGeneration: null, footprintBytes: null };
        case 'get_desktop_runtime_snapshot': return { sequence: 1, snapshot: desktop };
        case 'get_desktop_permissions': return { platform: options.platform ?? 'macos' };
        case 'get_persisted_settings': return { revision, settings };
        case 'list_persisted_history': {
          const answer = { records: page().slice(0, args.limit), totalCount: history.length, revision: 1, cleanupStatus: 'complete' };
          const held = historyBarrier;
          historyBarrier = undefined;
          await held;
          return answer;
        }
        case 'update_persisted_settings': {
          writes.push(args);
          await barrier;
          if (failure === 'refused') throw 'local_unavailable';
          if (args.expectedRevision !== revision) throw 'storage revision conflict';
          const previous = { revision, settings };
          commit(args.patch);
          if (failure) throw 'engine_shutdown_failed';
          return { previous, current: { revision, settings }, changedFields: Object.keys(args.patch), cleanupStatus: 'complete' };
        }
        default: throw new Error('Unavailable');
      }
    }
  };
  (h.window as any).__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
  async function settle() {
    h.settleEvents();
    for (let i = 0; i < 60; i++) await Promise.resolve();
    h.flush();
  }
  h.mount({ initialState: { providerPresenceKnown: true } });
  await settle();
  const one = (selector: string) => h.target.querySelector<HTMLButtonElement>(selector)!;
  const text = (selector: string) => one(selector)?.textContent.replace(/\s+/g, ' ').trim();
  const select = () => h.target.querySelector('select#hosted-fallback') as unknown as HTMLSelectElement;
  async function click(selector: string) {
    one(selector).focus();
    one(selector).click();
    await settle();
  }
  const offered = () => [...select().options] as unknown as HTMLOptionElement[];
  const m = {
    h, native, calls, writes, settle, click, one, text, select, read: () => settings, revision: () => revision,
    hosted: async () => { await click('nav [aria-label="Transcription"]'); await click('[data-section="hosted"]'); },
    options: () => offered().map(({ textContent, disabled }) => disabled ? `${textContent} (disabled)` : textContent),
    shown: () => offered().find(option => option.selected)?.textContent,
    /** What assistive technology reads after the name of a control. */
    description: (selector = '#hosted-fallback') => (one(selector).getAttribute('aria-describedby') ?? '').split(' ').filter(Boolean)
      .map(id => h.window.document.getElementById(id)!.textContent.replace(/\s+/g, ' ').trim()),
    pair: () => text('.destination'),
    alerts: () => [...h.target.querySelectorAll('[role="alert"]')].map(node => node.textContent.trim()).filter(Boolean),
    focused: () => h.window.document.activeElement as unknown,
    /** Picks an option the way a browser does: the field changes first, then its event fires. */
    async pick(label: string, during?: () => void | Promise<void>) {
      const field = select();
      field.focus();
      field.value = offered().find(option => option.textContent === label)?.value ?? 'gone';
      field.dispatchEvent(new h.window.Event('change', { bubbles: true }));
      h.flush();
      await during?.();
      await settle();
    },
    hold() { let release!: () => void; barrier = new Promise(resolve => { release = () => { barrier = undefined; resolve(); }; }); return release; },
    /** Keeps the answer of the next History read until it is released. Later reads answer at once. */
    holdHistory() { const held = Promise.withResolvers<void>(); historyBarrier = held.promise; return held.resolve; },
    fail(next?: typeof failure) { failure = next; },
    /** Another window saves. Without its event this window still shows the older revision. */
    async external(patch: Record<string, unknown>, told = true) { commit(patch); if (told) announce(); await settle(); },
    async state(state: string) { emit('echo-desktop-state', { sequence: ++sequence, snapshot: { ...desktop, state } }); await settle(); },
    async model(modelId: ModelId, state: State) { models[modelId] = state; emit('echo-local-model-status', modelStatus(modelId)); await settle(); },
    /** The file changes on disk before Echo reports it. */
    replaceFile(modelId: ModelId, state: State) { models[modelId] = state; },
    /** The next read of the Apple Speech status fails. */
    failSpeech() { speech = 'failed'; },
    async speech(next: Partial<AppleSnapshot>) { speech = next; emit('echo-apple-speech-status', speechStatus()); await settle(); },
    async saved(...rows: (string | undefined)[]) {
      history = [...rows, ...history];
      emit('echo-history-committed', { action: 'append', historyRevision: ++sequence });
      await settle();
    }
  };
  return m;
}

// Keep: the pair names what the next recording uses, and choosing a fallback saves that choice and does nothing else.
test('a chosen fallback saves alone, pairs with the Hosted model and survives navigation, a model change and a restart', async () => {
  const m = await mount({ settings: { providerKeySaved: { [groq]: true, [openai]: true } } });
  let restarted: typeof m | undefined;
  try {
    await m.hosted();
    expect(m.h.target.querySelectorAll('select#hosted-fallback')).toHaveLength(1);
    expect(m.select().closest('article')!.id).toBe(`provider-${groq}`);
    expect(m.options()).toEqual(['None', 'Parakeet v3 Q4_K_M', 'Parakeet v3 Q8_0', british, american]);
    expect(m.shown()).toBe('None');
    expect(m.pair()).toBe('Next recording · Hosted model Groq Whisper Large v3 Turbo → Local fallback None');
    expect(m.description()).toEqual(['Recommended', 'Applies to all Hosted models.']);

    const live = () => [...m.h.target.querySelectorAll('[role="status"], [aria-live]')].map(node => node.textContent);
    const before = live();
    m.calls.length = 0;
    await m.pick('Parakeet v3 Q8_0');
    expect(m.writes).toEqual([{ expectedRevision: 7, patch: { hostedFallback: { model: q8 } } }]);
    // Only the write itself, then reads of saved metadata and of the language list for the new revision.
    expect(m.calls.filter(command => !/^get_|^provider_api_key_presence$/.test(command))).toEqual(['update_persisted_settings']);
    expect([m.native.reads, m.native.requests, m.native.writes]).toEqual([[], [], []]);
    expect(live().filter((words, index) => words !== before[index])).toEqual([m.one('.destination').textContent]);
    expect(m.pair()).toBe('Next recording · Hosted model Groq Whisper Large v3 Turbo → Local fallback Parakeet v3 Q8_0');
    expect(m.description()).toEqual(['Ready on this Mac.', 'Applies to all Hosted models.']);
    expect(m.alerts()).toEqual([]);

    await m.pick(british);
    expect(m.read().hostedFallback).toEqual(apple('en-GB'));
    expect(m.pair()).toEndWith('→ Local fallback Apple Speech · en-GB');
    expect(m.read()).toMatchObject({ transcriptionSource: 'hosted', localModel: q4, providerId: groq });
    expect(m.read().appleSpeechLocale).toBeUndefined();

    await m.click(`#provider-${openai} .use-model`);
    expect(m.select().closest('article')!.id).toBe(`provider-${openai}`);
    expect([m.shown(), m.pair()]).toEqual([british, 'Next recording · Hosted model OpenAI GPT-Transcribe → Local fallback Apple Speech · en-GB']);
    await m.click('nav [aria-label="History"]');
    await m.hosted();
    expect(m.shown()).toBe(british);
    const settings = m.read();
    await m.h.cleanup();
    restarted = await mount({ settings });
    await restarted.hosted();
    expect([restarted.shown(), restarted.pair()]).toEqual([british, 'Next recording · Hosted model OpenAI GPT-Transcribe → Local fallback Apple Speech · en-GB']);
    expect(restarted.writes).toEqual([]);
  } finally { await (restarted ?? m).h.cleanup(); }
}, 60_000);

test('None clears the stored key, and Local mode shows neither the pair nor the select', async () => {
  const m = await mount({ settings: { hostedFallback: { model: q4 } } });
  try {
    await m.hosted();
    expect(m.shown()).toBe('Parakeet v3 Q4_K_M');
    await m.pick('None');
    expect(m.writes.map(({ patch }) => patch)).toEqual([{ hostedFallback: null }]);
    expect('hostedFallback' in m.read()).toBe(false);
    expect([m.shown(), m.pair()]).toEqual(['None', 'Next recording · Hosted model Groq Whisper Large v3 Turbo → Local fallback None']);
    expect(m.description()[0]).toBe('Recommended');
    await m.external({ transcriptionSource: 'local', hostedFallback: { model: q8 } });
    expect(m.pair()).toBe('Next recording · Local · Parakeet v3 Q4_K_M');
    expect(m.select()).toBeNull();
  } finally { await m.h.cleanup(); }
}, 60_000);

// Keep: a saved choice stays on screen when its files go, so the user can see it and clear it.
test.each<[string, HostedFallback, Options, string, string]>([
  ['a removed Parakeet file', { model: q8 }, { models: { [q8]: 'missing' } }, 'Parakeet v3 Q8_0', notInstalled],
  ['an interrupted download', { model: q8 }, { models: { [q8]: 'partial' } }, 'Parakeet v3 Q8_0', notInstalled],
  ['an unverified file', { model: q8 }, { models: { [q8]: 'present_unverified' } }, 'Parakeet v3 Q8_0', notReady],
  ['an invalid file', { model: q8 }, { models: { [q8]: 'invalid' } }, 'Parakeet v3 Q8_0', notReady],
  ['a failed model read', { model: q8 }, { models: { [q8]: 'failed' } }, 'Parakeet v3 Q8_0', notReady],
  ['a build without the Parakeet engine', { model: q8 }, { engine: false }, 'Parakeet v3 Q8_0', notReady],
  ['a language macOS removed', apple('es-ES'), {}, 'Apple Speech · Spanish (Spain) · es-ES', notInstalled],
  ['a language macOS no longer lists', apple('de-DE'), {}, 'Apple Speech · German (Germany) · de-DE', notInstalled],
  ['a failed language read', apple('en-GB'), { speech: 'failed' }, british, notReady],
  ['an unavailable language service', apple('en-GB'), { speech: { availability: 'unavailable', locales: {} } }, british, notReady],
  ['a failed language service without the Parakeet engine', apple('en-GB'), { engine: false, speech: { ...none, availability: 'failed' } }, british, notReady]
])('%s keeps the saved fallback visible, disabled and removable', async (_, hostedFallback, options, label, status) => {
  const m = await mount({ ...options, settings: { hostedFallback } });
  try {
    await m.hosted();
    expect(m.shown()).toBe(label);
    expect(m.options().filter(option => option.endsWith('(disabled)'))).toEqual([`${label} (disabled)`]);
    expect(m.description()[0]).toBe(status);
    // Every other option is one the user can have.
    expect(m.options()[0]).toBe('None');
    await m.pick('None');
    expect(m.writes.map(({ patch }) => patch)).toEqual([{ hostedFallback: null }]);
    expect([m.shown(), m.options().includes(`${label} (disabled)`), m.options().includes(label)]).toEqual(['None', false, false]);
  } finally { await m.h.cleanup(); }
}, 60_000);

test('a model that is not verified cannot be newly chosen, also when it goes while the list is open', async () => {
  const m = await mount({ models: { [q4]: 'present_unverified' }, speech: { availability: 'unsupported', locales: {} } });
  try {
    await m.hosted();
    expect(m.options()).toEqual(['None', 'Parakeet v3 Q8_0']);
    await m.model(q4, 'installed');
    expect(m.options()).toEqual(['None', 'Parakeet v3 Q4_K_M', 'Parakeet v3 Q8_0']);
    await m.model(q8, 'missing');
    await m.pick('Parakeet v3 Q8_0');
    expect([m.shown(), m.alerts(), m.writes]).toEqual(['None', [saveFailed], []]);
    await m.pick('Parakeet v3 Q4_K_M');
    expect([m.shown(), m.alerts(), m.writes.length]).toEqual(['Parakeet v3 Q4_K_M', [], 1]);
  } finally { await m.h.cleanup(); }
}, 60_000);

test('checking the local models keeps the saved choice until the answer arrives', async () => {
  const m = await mount({ settings: { hostedFallback: { model: q8 } }, models: { [q4]: 'pending', [q8]: 'pending' }, speech: 'pending' });
  try {
    await m.hosted();
    expect([m.shown(), m.description()[0]]).toEqual(['Parakeet v3 Q8_0', checking]);
    expect(m.options()).toEqual(['None', 'Parakeet v3 Q8_0 (disabled)']);
    await m.pick('None');
    expect([m.shown(), m.description()[0]]).toEqual(['None', checking]);
    await m.speech({});
    expect(m.description()[0]).toBe('Recommended');
    expect(m.options()).toEqual(['None', british, american]);
  } finally { await m.h.cleanup(); }
}, 60_000);

test('a device is called unsupported only once both helpers have answered', async () => {
  const m = await mount({ settings: { hostedFallback: { model: q8 } }, engine: false, speech: 'pending' });
  try {
    await m.hosted();
    expect(m.description()[0]).toBe(checking);
    await m.speech(none);
    expect(m.description()[0]).toBe(unsupported);
  } finally { await m.h.cleanup(); }
}, 60_000);

test('with the Parakeet engine, an unavailable Apple Speech still leaves a local model to install', async () => {
  const m = await mount({ models: { [q4]: 'missing', [q8]: 'missing' }, speech: noHelper });
  try {
    await m.hosted();
    expect([m.options(), m.description()[0], m.text('.fallback button')]).toEqual([['None'], install, 'Local models']);
  } finally { await m.h.cleanup(); }
}, 60_000);

test('without the Parakeet engine, only an answered Apple Speech status calls the device unsupported', async () => {
  const m = await mount({ settings: { hostedFallback: apple('en-GB') }, engine: false, speech: 'failed' });
  try {
    await m.hosted();
    expect(m.description()[0]).toBe(notReady);
    await m.speech(noHelper);
    expect([m.shown(), m.options(), m.description()[0]]).toEqual([british, ['None', `${british} (disabled)`], unsupported]);
    // A refused save reads the status again, and that read fails.
    m.failSpeech();
    m.fail('refused');
    await m.pick('None');
    expect([m.shown(), m.description()[0]]).toEqual([british, notReady]);
    m.fail();
    await m.speech(noHelper);
    await m.pick('None');
    expect([m.shown(), m.options(), m.description()[0], 'hostedFallback' in m.read()]).toEqual(['None', ['None'], unsupported, false]);
  } finally { await m.h.cleanup(); }
}, 60_000);

test('without an installed model the card links to Local models by keyboard', async () => {
  const m = await mount({ models: { [q4]: 'missing', [q8]: 'partial' }, speech: { locales: { 'en-GB': 'supported' } } });
  try {
    await m.hosted();
    expect([m.options(), m.description()]).toEqual([['None'], [install, 'Applies to all Hosted models.']]);
    const link = m.one('.fallback button');
    expect([link.tagName, link.type, link.textContent, link.disabled, link.hasAttribute('tabindex')]).toEqual(['BUTTON', 'button', 'Local models', false, false]);
    // The select, then the link, follow the key button in the order of the page, which Tab uses.
    const stops = [...m.h.target.querySelectorAll(`#provider-${groq} :is(button, select, input, a)`)];
    expect(stops.map(node => node.getAttribute('aria-label') ?? (node.id || node.textContent))).toEqual(['Manage key for Groq', 'hosted-fallback', 'Local models']);
    // A browser turns Enter and Space on a focused button into this click.
    await m.click('.fallback button');
    expect(m.focused()).toBe(m.one('.section-heading h2'));
    expect(m.text('.section-heading h2')).toBe('Local models');
    expect(m.writes).toEqual([]);
  } finally { await m.h.cleanup(); }
}, 60_000);

test.each<[string, Options, string[], string]>([
  ['Apple silicon with both helpers', {}, ['None', 'Parakeet v3 Q4_K_M', 'Parakeet v3 Q8_0', british, american], 'Recommended'],
  ['Apple silicon before macOS 26', { speech: none }, ['None', 'Parakeet v3 Q4_K_M', 'Parakeet v3 Q8_0'], 'Recommended'],
  ['Apple silicon without the Parakeet helper', { engine: false }, ['None', british, american], 'Recommended'],
  ['Apple silicon without helpers', { engine: false, speech: noHelper }, ['None'], unsupported],
  ['Apple silicon without the Parakeet helper before macOS 26', { engine: false, speech: none }, ['None'], unsupported],
  ['an Intel Mac', { engine: false, speech: none, models: { [q4]: 'missing', [q8]: 'missing' } }, ['None'], unsupported],
  ['Windows', { engine: false, speech: none, platform: 'windows' }, ['None'], unsupported],
  ['Linux', { engine: false, speech: none, platform: 'linux' }, ['None'], unsupported]
])('%s offers only what it can run', async (_, options, offered, status) => {
  const m = await mount(options);
  try {
    await m.hosted();
    expect([m.options(), m.description()]).toEqual([offered, [status, 'Applies to all Hosted models.']]);
    expect(m.one('.fallback button')).toBeNull();
    if (status !== unsupported) return;
    // A database from another Mac can hold a choice this device cannot run.
    await m.external({ hostedFallback: { model: q8 } });
    expect([m.options(), m.description()[0]]).toEqual([['None', 'Parakeet v3 Q8_0 (disabled)'], unsupported]);
    await m.pick('None');
    expect('hostedFallback' in m.read()).toBe(false);
  } finally { await m.h.cleanup(); }
}, 60_000);

test('the label, its help and the arrow read correctly to assistive technology', async () => {
  const m = await mount({ settings: { hostedFallback: { model: q4 } } });
  try {
    await m.hosted();
    const label = m.one('label[for="hosted-fallback"]');
    expect(label.textContent).toBe('Local fallback');
    expect(m.select().hasAttribute('aria-label')).toBe(false);
    const pair = m.one('.destination');
    expect(pair.getAttribute('role')).toBe('status');
    expect([...pair.querySelectorAll('[aria-hidden="true"]')].map(node => node.textContent)).toEqual(['→']);
    expect([...pair.querySelectorAll('.sr-only')].map(node => node.textContent.trim())).toEqual(['Hosted model', 'Local fallback']);
  } finally { await m.h.cleanup(); }
}, 60_000);

test('a recording, an installation or another save locks the select, and the committed value stays on screen', async () => {
  const m = await mount({ settings: { hostedFallback: { model: q4 } } });
  try {
    await m.hosted();
    await m.state('recording');
    expect(m.select().disabled).toBe(true);
    // The list can already be open when the recording starts.
    await m.pick('Parakeet v3 Q8_0');
    expect([m.shown(), m.writes, m.alerts()]).toEqual(['Parakeet v3 Q4_K_M', [], []]);
    await m.state('idle');
    await m.speech({ generation: null, operation: { operationId: 'job', locale: 'es-ES', phase: 'installing' } });
    expect(m.select().disabled).toBe(true);
    await m.speech({});
    expect(m.select().disabled).toBe(false);

    const release = m.hold();
    await m.pick('Parakeet v3 Q8_0');
    expect([m.select().disabled, m.shown(), m.one(`#provider-${groq} .manage`).disabled]).toEqual([true, 'Parakeet v3 Q4_K_M', true]);
    expect(m.pair()).toEndWith('Parakeet v3 Q4_K_M');
    await m.pick('None');
    release();
    await m.settle();
    expect([m.select().disabled, m.shown(), m.writes.length]).toEqual([false, 'Parakeet v3 Q8_0', 1]);
  } finally { await m.h.cleanup(); }
}, 60_000);

// Keep: the select must never claim a fallback that is not saved, or write over a newer choice.
test('a failed save restores the committed value, shows one alert and returns focus only when it was lost', async () => {
  const m = await mount({ settings: { hostedFallback: { model: q4 } } });
  try {
    await m.hosted();
    m.fail('refused');
    // Browsers move focus to the page when the focused field is disabled.
    const blur = () => (m.focused() as { blur(): void }).blur();
    await m.pick('Parakeet v3 Q8_0', blur);
    expect([m.shown(), m.alerts()]).toEqual(['Parakeet v3 Q4_K_M', [saveFailed]]);
    expect(m.description()).toEqual(['Ready on this Mac.', 'Applies to all Hosted models.', saveFailed]);
    expect(m.focused()).toBe(m.select());
    await m.pick('None', () => m.one('[data-section="local"]').focus());
    expect([m.shown(), m.alerts()]).toEqual(['Parakeet v3 Q4_K_M', [saveFailed]]);
    expect(m.focused()).toBe(m.one('[data-section="local"]'));

    // The save reached the disk and only the reply failed.
    m.fail('after commit');
    await m.pick('Parakeet v3 Q8_0', blur);
    expect([m.shown(), m.alerts(), m.pair()!.endsWith('Parakeet v3 Q8_0')]).toEqual(['Parakeet v3 Q8_0', [], true]);
    expect(m.focused()).toBe(m.select());
    m.fail();

    // Another window saved first and this one has not heard of it yet.
    const seen = m.revision();
    await m.external({ hostedFallback: apple('en-US') }, false);
    await m.pick('None');
    expect(m.writes.at(-1)).toEqual({ expectedRevision: seen, patch: { hostedFallback: null } });
    expect(m.read().hostedFallback).toEqual(apple('en-US'));
    expect([m.shown(), m.alerts(), m.pair()!.endsWith('Apple Speech · en-US')]).toEqual([american, [saveFailed], true]);
    await m.pick('None');
    expect([m.shown(), m.alerts()]).toEqual(['None', []]);
  } finally { await m.h.cleanup(); }
}, 60_000);

test('a save refused because the file changed shows what is on disk now', async () => {
  const m = await mount({ settings: { hostedFallback: { model: q4 } } });
  try {
    await m.hosted();
    m.replaceFile(q8, 'missing');
    m.fail('refused');
    await m.pick('Parakeet v3 Q8_0');
    expect([m.shown(), m.alerts()]).toEqual(['Parakeet v3 Q4_K_M', [saveFailed]]);
    expect(m.options()).toEqual(['None', 'Parakeet v3 Q4_K_M', british, american]);
    expect(m.calls.filter(command => /download|install_|verify|discard|remove|stop|probe|find/.test(command))).toEqual([]);
  } finally { await m.h.cleanup(); }
}, 60_000);

// Keep: with a fallback a bad key no longer stops a recording, so the notice must not say so, and must not go away.
test.each<[ProviderId, 'invalid' | 'missing']>([[groq, 'invalid'], [scribe, 'invalid'], [groq, 'missing']])(
  'the %s card keeps its %s key notice and stops calling it a recording blocker', async (providerId, key) => {
  const m = await mount({ settings: { providerId, providerKeySaved: { [keyAccount(providerId)]: key === 'invalid' },
    providerKeyStatuses: { [keyAccount(providerId)]: 'invalid' } } });
  const [blocker, replacement] = key === 'invalid'
    ? ['Key needs attention. Check or replace it before recording.', 'Check or replace this key to use Hosted.']
    : ['A key is required. Select Add key to paste one or find a saved key.', 'Add a key to use Hosted.'];
  const notices = () => [...m.h.target.querySelectorAll('.model-card .warning')].map(node => node.textContent);
  try {
    await m.hosted();
    expect(notices()).toEqual([blocker]);
    expect(m.pair()!.endsWith('Key required')).toBe(key === 'missing');
    await m.pick('Parakeet v3 Q8_0');
    expect(notices()).toEqual([replacement]);
    expect(m.pair()).toEndWith(key === 'missing' ? 'Parakeet v3 Q8_0 · Add a key to use Hosted.' : 'Parakeet v3 Q8_0');
    await m.saved(providerId);
    await m.click('nav [aria-label="History"]');
    await m.hosted();
    expect(notices()).toEqual([replacement]);
    if (key === 'invalid') {
      expect(m.native.requests).toEqual([]);
      await m.click(`#provider-${providerId} .manage`);
      await m.click('.check-key');
      expect(m.native.requests).toHaveLength(1);
      expect(notices()).toEqual([]);
    }
  } finally { await m.h.cleanup(); }
}, 60_000);

// Keep: a missing key starts the fallback, so with one saved nothing may call the key a condition for recording.
test.each<[string, Partial<EchoSettings>, string, string, string]>([
  ['with a fallback', { hostedFallback: { model: q8 } }, 'Add a key to use Hosted.', 'Add a key to use Hosted.', 'Parakeet v3 Q8_0 · Add a key to use Hosted.'],
  ['without a fallback', {}, 'Add one before recording.', 'Hosted needs an API key to transcribe.', 'None · Key required']
])('switching from Local to Hosted %s describes a missing key truthfully', async (_, fallback, dialog, help, pair) => {
  const m = await mount({ settings: { ...fallback, transcriptionSource: 'local', providerKeySaved: {} } });
  const asked = () => [...m.h.target.querySelectorAll('dialog[open] #switch-detail p')].map(node => node.textContent.trim()).filter(line => /key/i.test(line));
  const warned = [[help], [`No API key is saved for Groq. ${dialog}`]];
  try {
    await m.click('nav [aria-label="Transcription"]');
    await m.click('[data-section="local"]');
    await m.click(`#${q4}-hosted`);
    expect([m.description(`#${q4}-hosted`), asked()]).toEqual(warned);
    await m.click('dialog[open] .actions button:first-child');
    expect([asked(), m.writes]).toEqual([[], []]);
    await m.external({ localModel: 'apple-speech', appleSpeechLocale: 'en-GB' });
    await m.click('#apple-speech [data-action="hosted"]');
    expect([m.description('#apple-speech [data-action="hosted"]'), asked()]).toEqual(warned);
    await m.click('dialog[open] .actions button:last-child');
    expect(m.read().transcriptionSource).toBe('hosted');
    expect(m.pair()).toEndWith(pair);
  } finally { await m.h.cleanup(); }
}, 60_000);

test('the setup entry stops calling setup a condition for transcribing while a fallback is saved, and still opens Setup', async () => {
  const m = await mount({ settings: { hostedFallback: { model: q8 }, providerKeySaved: {} } });
  const entry = async (page: string): Promise<string | undefined> => { await m.click(`nav [aria-label="${page}"]`); return m.text('.setup-entry'); };
  try {
    for (const page of ['History', 'Settings']) {
      expect(await entry(page)).toBe('Add a key to use Hosted.');
      await m.click('.setup-entry');
      expect(m.text('h1')).toBe('Welcome to Echo');
      await m.external({ hostedFallback: null });
      expect(await entry(page)).toBe('Finish setup to start transcribing');
      await m.external({ hostedFallback: { model: q8 } });
    }
    // With a key, or in Local mode, nothing is left to set up.
    await m.external({ providerKeySaved: { [groq]: true } });
    expect([await entry('History'), await entry('Settings')]).toEqual([undefined, 'Run setup again']);
    await m.external({ transcriptionSource: 'local', providerKeySaved: {} });
    expect([await entry('History'), await entry('Settings')]).toEqual([undefined, 'Run setup again']);
  } finally { await m.h.cleanup(); }
}, 60_000);

// Keep: the fallback does not cover a removed Hosted model, so recording stays blocked until the user chooses one.
test('the setup entry still calls setup a condition for transcribing while the saved Hosted model is removed', async () => {
  const m = await mount({ settings: { hostedFallback: { model: q8 }, providerId: 'xai-stt', providerKeySaved: {} } });
  try {
    for (const page of ['History', 'Settings']) {
      await m.click(`nav [aria-label="${page}"]`);
      expect(m.text('.setup-entry')).toBe('Finish setup to start transcribing');
      await m.external({ providerId: groq });
      expect(m.text('.setup-entry')).toBe('Add a key to use Hosted.');
      await m.external({ providerId: 'xai-stt' });
    }
  } finally { await m.h.cleanup(); }
}, 60_000);

// Keep: the notice comes from saved History alone, so one ordinary Hosted dictation ends it.
test('three consecutive saved fallbacks of the active model show the notice until a Hosted row follows', async () => {
  const m = await mount({ settings: { hostedFallback: { model: q8 }, providerKeySaved: { [groq]: true, [openai]: true } },
    history: [groq, groq, undefined, groq] });
  const card = `#provider-${groq}`;
  const notice = () => m.h.target.querySelector('#hosted-attention')?.textContent;
  try {
    await m.hosted();
    expect(notice()).toBeUndefined();
    m.calls.length = 0;
    await m.saved(groq);
    expect(notice()).toBe('Hosted needs attention');
    expect(m.one('#hosted-attention').closest('article')!.id).toBe(`provider-${groq}`);
    expect([m.one(card).getAttribute('aria-label'), m.description(card)]).toEqual(['Groq Whisper Large v3 Turbo', ['Hosted needs attention']]);
    expect([m.select().disabled, m.shown(), m.writes]).toEqual([false, 'Parakeet v3 Q8_0', []]);
    expect(new Set(m.calls)).toEqual(new Set(['list_persisted_history']));

    // The rows name the model that failed. Another active model has no such rows.
    await m.click(`#provider-${openai} .use-model`);
    expect(notice()).toBeUndefined();
    await m.click(`${card} .use-model`);
    expect(notice()).toBe('Hosted needs attention');
    await m.saved(undefined);
    expect(notice()).toBeUndefined();
    expect(m.one(card).hasAttribute('aria-describedby')).toBe(false);
    await m.saved(groq, groq);
    expect(notice()).toBeUndefined();
    await m.saved(groq);
    expect(notice()).toBe('Hosted needs attention');

    // An older read that answers last must not bring the notice back.
    const release = m.holdHistory();
    await m.saved(groq);
    await m.saved(undefined);
    expect(notice()).toBeUndefined();
    release();
    await m.settle();
    expect(notice()).toBeUndefined();
  } finally { await m.h.cleanup(); }
}, 60_000);
