import { expect, test } from 'bun:test';
import type { HTMLButtonElement, HTMLElement, HTMLInputElement } from 'happy-dom';
import { defaultSettings, type EchoSettings, type HostedMode } from '../src/lib/core/settings';
import { clientHarness } from './helpers/mount-svelte';
import { companies, nativeKeys } from './helpers/native-keys';

const groq = 'groq-whisper-turbo', deepgram = 'deepgram-nova-3', scribe = 'elevenlabs-scribe-v3';
const card = `#provider-${scribe}`;
// ElevenLabs keeps one key for all its models, under the ID of the model Echo offered first.
const scribeKey = { 'elevenlabs-scribe-v2': true };
const notice = 'Scribe v3 Live sends audio to ElevenLabs as you speak. ElevenLabs bills every second, including silence. Phrasebook terms cost extra.';
const retention = "Zero retention requires an ElevenLabs enterprise account. Echo doesn't request it.";
const regularRate = '$0.20 per audio hour. Key terms from Phrasebook add 20%.';
const liveRate = '$0.22 per audio hour, billed per second.';
const saveFailed = 'Setting could not be saved. Try again.';
const pair = (model: string) => `Next recording · Hosted model ${model} → Local fallback None`;

type Platform = 'macos' | 'windows' | 'linux' | 'unnamed' | 'unread';
type Options = {
  settings?: Partial<EchoSettings>;
  /** What native says about the platform. Its answer can name none, or fail. */
  platform?: Platform;
  /** The read of the permissions fails, or never answers, on whatever platform this is. */
  permissionRead?: 'failed' | 'pending';
  /** Opens Setup at this step in place of the usual page. */
  setup?: number;
};

// Mounts the whole dashboard over a simulated native side that keeps the rules for the mode: a change needs
// the current revision, a Mac for Live and no running dictation, and the snapshot says when Live is in force.
async function mount(options: Options = {}) {
  const h = await clientHarness(new URL('../src/lib/ui/dashboard/DashboardApp.svelte', import.meta.url));
  const callbacks = new Map<number, (value: unknown) => void>();
  const listeners = new Map<string, number>();
  const calls: string[] = [];
  const writes: { expectedRevision: number; patch: Record<string, unknown> }[] = [];
  let platform = options.platform ?? 'macos';
  let settings: EchoSettings = { ...defaultSettings, providerKeySaved: { [groq]: true }, ...options.settings };
  let revision = 7, sequence = 1, callbackId = 0;
  let state = 'idle';
  let barrier: Promise<void> | undefined;
  let failure: string | undefined, late = false;
  const emit = (event: string, payload: unknown) => callbacks.get(listeners.get(event)!)?.({ payload });
  const live = () => platform === 'macos' && settings.transcriptionSource === 'hosted' && settings.providerId === scribe
    && settings.scribeMode === 'live';
  const snapshot = () => ({ mode: 'desktop', state, activeProviderId: settings.providerId, activeShortcut: 'Fn',
    ...(live() && { live: true }) });
  function commit(patch: Partial<EchoSettings>) { settings = { ...settings, ...patch }; revision++; }
  function announce() {
    emit('echo-settings-committed', { revision, changedFields: [] });
    emit('echo-desktop-state', { sequence: ++sequence, snapshot: snapshot() });
  }
  const native = nativeKeys({
    items: Object.fromEntries(companies.map(company => [company, `invented-${company}`])), settings: () => settings,
    commit(patch) { commit(patch); announce(); }, emit
  });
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
          source: 'source', revision: 'r', sha256: 's', notice: 'n', license: 'l' }, modelId: args.modelId, sequence: ++sequence,
          engineAvailable: true, status: { state: 'installed', downloadedBytes: 0, totalBytes: 100,
            generation: `${args.modelId}-1`, operationId: null, error: null } };
        case 'get_apple_speech_status': return { sequence: ++sequence, availability: 'available', generation: 'g1', revision,
          locales: { 'en-GB': 'installed' }, operation: null, outcome: null };
        case 'get_local_engine_status': return { sequence: 1, state: 'stopped', modelId: null, idleGeneration: null, footprintBytes: null };
        case 'get_desktop_runtime_snapshot': return { sequence, snapshot: snapshot() };
        case 'get_desktop_permissions':
          if (platform === 'unread' || options.permissionRead === 'failed') throw new Error('private native detail');
          if (options.permissionRead === 'pending') return new Promise(() => {});
          return platform === 'unnamed' ? {} : { platform };
        case 'get_persisted_settings': return { revision, settings };
        case 'list_persisted_history': return { records: [], totalCount: 0, revision: 1, cleanupStatus: 'complete' };
        case 'update_persisted_settings': {
          writes.push(args);
          await barrier;
          if (failure && !late) throw failure;
          if (args.expectedRevision !== revision) throw 'storage revision conflict';
          if (state !== 'idle') throw 'dictation_busy';
          if (args.patch.scribeMode === 'live' && platform !== 'macos') throw 'scribe_live_unavailable';
          const previous = { revision, settings };
          commit(args.patch);
          if (failure) throw failure;
          announce();
          return { previous, current: { revision, settings }, changedFields: Object.keys(args.patch), cleanupStatus: 'complete' };
        }
        default: throw new Error('Unavailable');
      }
    }
  };
  (h.window as any).__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
  // Every text a live region takes after the mount, in order.
  const spoken: string[] = [];
  const heard = new Map<unknown, string>();
  async function settle() {
    h.settleEvents();
    for (let i = 0; i < 60; i++) {
      await Promise.resolve();
      h.flush();
      for (const region of h.target.querySelectorAll('[role="status"], [role="alert"]')) {
        const text = region.textContent.replace(/\s+/g, ' ').trim();
        if (text && heard.get(region) !== text) spoken.push(text);
        heard.set(region, text);
      }
    }
  }
  h.mount({ initialState: { providerPresenceKnown: true, ...(options.setup && { tab: 'setup', setup: { step: options.setup } }) } });
  await settle();
  const one = (selector: string) => h.target.querySelector<HTMLButtonElement>(selector)!;
  const text = (selector: string) => one(selector)?.textContent.replace(/\s+/g, ' ').trim();
  const radio = (mode: string) => h.target.querySelector<HTMLInputElement>(`${card} input[type="radio"][value="${mode}"]`)!;
  const radios = () => [...h.target.querySelectorAll<HTMLInputElement>(`${card} input[type="radio"]`)];
  const label = (input: HTMLInputElement) => input.closest('label')!.textContent.trim();
  function focused() {
    const node = h.window.document.activeElement as unknown as HTMLInputElement;
    return node.type === 'radio' ? label(node) : node.getAttribute('aria-label') ?? node.tagName;
  }
  async function click(selector: string) {
    one(selector).focus();
    one(selector).click();
    await settle();
  }
  return {
    h, native, calls, writes, spoken, settle, click, one, text, radio, radios, live, read: () => settings, revision: () => revision,
    hosted: async () => { await click('nav [aria-label="Transcription"]'); await click('[data-section="hosted"]'); },
    /** The labels of all choices, and of the checked ones. */
    choices: () => radios().map(label),
    checked: () => radios().filter(input => input.checked).map(label),
    /** Clicks a choice the way a user does, and looks at the screen before native has answered. */
    async choose(mode: HostedMode, during?: () => void | Promise<void>) {
      radio(mode).focus();
      radio(mode).click();
      h.flush();
      await during?.();
      await settle();
    },
    facts: () => [...h.target.querySelectorAll(`${card} .model-facts li`)].map(item => item.textContent),
    pair: () => text('.destination'),
    /** Whether the page shows these words anywhere. */
    shows: (words: string) => h.target.textContent.replace(/\s+/g, ' ').includes(words),
    description: (node: HTMLElement) => (node.getAttribute('aria-describedby') ?? '').split(' ').filter(Boolean)
      .map(id => h.window.document.getElementById(id)!.textContent.replace(/\s+/g, ' ').trim()),
    alerts: () => [...h.target.querySelectorAll('[role="alert"]')].map(node => node.textContent.trim()).filter(Boolean),
    /** What has the focus: a choice by its label, anything else by its name or its tag. */
    focused,
    /** A browser drops the focus of a field that is disabled. happy-dom keeps it there until something else has it. */
    dropFocus() {
      one('nav [aria-label="History"]').focus();
      one('nav [aria-label="History"]').blur();
      expect(focused()).toBe('BODY');
    },
    hold() { let release!: () => void; barrier = new Promise(resolve => { release = () => { barrier = undefined; resolve(); }; }); return release; },
    /** Native refuses the next saves with this code, or commits them and then loses its reply. */
    fail(code?: string, afterCommit = false) { failure = code; late = afterCommit; },
    async external(patch: Partial<EchoSettings>, told = true) { commit(patch); if (told) announce(); await settle(); },
    async state(next: string) { state = next; announce(); await settle(); },
    /** Native answers the next read of the permissions with another platform. */
    async platform(next: Platform) { platform = next; h.focus(true); await settle(); }
  };
}
type Dashboard = Awaited<ReturnType<typeof mount>>;

/** The Scribe v3 card names, prices and explains the mode that is in force. */
function expectCard(m: Dashboard, mode: HostedMode) {
  const live = mode === 'live';
  expect(m.checked()).toEqual([live ? 'Live' : 'Regular']);
  expect(m.one(card).getAttribute('aria-label')).toBe(live ? 'ElevenLabs Scribe v3 Live' : 'ElevenLabs Scribe v3');
  expect(m.facts().at(-1)).toBe(live ? liveRate : regularRate);
  expect(m.shows(regularRate)).toBe(!live);
  expect(m.shows(liveRate)).toBe(live);
  expect(m.shows(notice)).toBe(live);
  expect(m.text(card)).toContain(retention);
}

// Keep: this click turns on a paid mode that streams. It must save the mode, nothing else, and touch no key.
test('Live and Regular each save the mode alone, while another model is in use and no ElevenLabs key is saved', async () => {
  const m = await mount();
  try {
    await m.hosted();
    expectCard(m, 'regular');
    expect(m.choices()).toEqual(['Regular', 'Live']);
    m.calls.length = 0;
    await m.choose('live');
    expect(m.writes).toEqual([{ expectedRevision: 7, patch: { scribeMode: 'live' } }]);
    expectCard(m, 'live');
    await m.choose('regular');
    expect(m.writes.slice(1)).toEqual([{ expectedRevision: 8, patch: { scribeMode: 'regular' } }]);
    expectCard(m, 'regular');
    // Only the two writes, then reads of saved metadata for the new revisions.
    expect(m.calls.filter(command => !/^get_|^provider_api_key_presence$/.test(command)))
      .toEqual(['update_persisted_settings', 'update_persisted_settings']);
    expect([m.native.reads, m.native.requests, m.native.writes]).toEqual([[], [], []]);
    expect(m.pair()).toBe(pair('Groq Whisper Large v3 Turbo'));
    expect(m.read()).toMatchObject({ transcriptionSource: 'hosted', providerId: groq });
    expect(m.h.target.querySelector('dialog[open]')).toBeNull();
    expect(m.alerts()).toEqual([]);
  } finally { await m.h.cleanup(); }
}, 60_000);

test('a stored Live survives navigation, another model, a Local round trip and a restart, and a new install has Regular', async () => {
  const m = await mount({ settings: { providerId: scribe, providerKeySaved: { [groq]: true, ...scribeKey } } });
  let restarted: Dashboard | undefined;
  try {
    expect(defaultSettings.scribeMode).toBe('regular');
    await m.hosted();
    await m.choose('live');
    expect(m.pair()).toBe(pair('ElevenLabs Scribe v3 Live'));
    await m.click('nav [aria-label="History"]');
    await m.hosted();
    expectCard(m, 'live');
    await m.click(`#provider-${groq} .use-model`);
    expect(m.pair()).toBe(pair('Groq Whisper Large v3 Turbo'));
    expectCard(m, 'live');
    await m.external({ transcriptionSource: 'local' });
    expect(m.pair()).toStartWith('Next recording · Local · ');
    expectCard(m, 'live');
    await m.external({ transcriptionSource: 'hosted', providerId: scribe });
    expect(m.pair()).toBe(pair('ElevenLabs Scribe v3 Live'));
    // Installing a local model keeps this one, so its name stands there too.
    await m.click('[data-section="local"]');
    expect(m.shows('Installing a model keeps ElevenLabs Scribe v3 Live selected.')).toBe(true);
    const settings = m.read();
    await m.h.cleanup();
    restarted = await mount({ settings });
    await restarted.hosted();
    expectCard(restarted, 'live');
    expect(restarted.pair()).toBe(pair('ElevenLabs Scribe v3 Live'));
    expect(restarted.writes).toEqual([]);
    await restarted.choose('regular');
    expectCard(restarted, 'regular');
    expect(restarted.pair()).toBe(pair('ElevenLabs Scribe v3'));
  } finally { await (restarted ?? m).h.cleanup(); }
}, 60_000);

// Keep: the choice shows what is stored and never what was asked for.
test('the choice shows the stored mode while a save runs, and the lock stops a second one', async () => {
  const m = await mount({ settings: { providerId: scribe, providerKeySaved: scribeKey } });
  try {
    await m.hosted();
    for (const [stored, next] of [['regular', 'live'], ['live', 'regular']] as const) {
      const release = m.hold();
      await m.choose(next, async () => {
        expectCard(m, stored);
        expect(m.radios().map(input => input.disabled)).toEqual([true, true]);
        await m.settle();
        expectCard(m, stored);
        m.radio(next).click();
        m.dropFocus();
        release();
      });
      expectCard(m, next);
      expect(m.focused()).toBe(next === 'live' ? 'Live' : 'Regular');
    }
    expect(m.writes).toHaveLength(2);
  } finally { await m.h.cleanup(); }
}, 60_000);

test('the choice obeys the lock of the other Hosted settings', async () => {
  const m = await mount({ settings: { providerId: scribe, providerKeySaved: scribeKey } });
  const locked = () => [...m.radios().map(input => input.disabled), m.one('#hosted-fallback').disabled];
  try {
    await m.hosted();
    expect(locked()).toEqual([false, false, false]);
    for (const state of ['requesting_microphone', 'recording', 'stopping', 'transcribing', 'inserting']) {
      await m.state(state);
      expect(locked()).toEqual([true, true, true]);
      await m.choose('live');
    }
    await m.state('idle');
    expect(locked()).toEqual([false, false, false]);
    const release = m.hold();
    m.one(`${card} [role="switch"]`).click();
    m.h.flush();
    expect(locked()).toEqual([true, true, true]);
    release();
    await m.settle();
    expect(m.writes.map(({ patch }) => patch)).toEqual([{ scribeKeepFillers: true }]);
    expectCard(m, 'regular');
  } finally { await m.h.cleanup(); }
}, 60_000);

// Keep: after a failure the screen shows the stored mode, one message and the focus where the user left it.
test.each([
  ['dictation_busy', 'live'], ['scribe_live_unavailable', 'live'], ['storage unavailable', 'regular'], ['stale revision', 'live']
] as const)('a save that fails with "%s" keeps the stored mode', async (code, next) => {
  const stored = next === 'live' ? 'regular' : 'live';
  const m = await mount({ settings: { providerId: scribe, providerKeySaved: scribeKey, scribeMode: stored } });
  try {
    await m.hosted();
    if (code === 'stale revision') await m.external({ pasteAfterTranscription: false }, false);
    else m.fail(code);
    m.spoken.length = 0;
    await m.choose(next, m.dropFocus);
    expect(m.writes).toEqual([{ expectedRevision: 7, patch: { scribeMode: next } }]);
    expectCard(m, stored);
    expect(m.alerts()).toEqual([saveFailed]);
    expect(m.spoken).toEqual([saveFailed]);
    expect(m.focused()).toBe(stored === 'live' ? 'Live' : 'Regular');
    // The next try starts clean, and focus that has moved on stays where it is.
    m.fail();
    await m.choose(next, () => m.one('nav [aria-label="History"]').focus());
    expectCard(m, next);
    expect(m.alerts()).toEqual([]);
    expect(m.focused()).toBe('History');
  } finally { await m.h.cleanup(); }
}, 60_000);

test('a mode that was stored although its reply was lost shows without an error', async () => {
  const m = await mount({ settings: { providerId: scribe, providerKeySaved: scribeKey } });
  try {
    await m.hosted();
    m.fail('engine_shutdown_failed', true);
    await m.choose('live');
    expect(m.read().scribeMode).toBe('live');
    expectCard(m, 'live');
    expect(m.alerts()).toEqual([]);
    // Another window's choice shows as well.
    m.fail();
    await m.external({ scribeMode: 'regular' });
    expectCard(m, 'regular');
  } finally { await m.h.cleanup(); }
}, 60_000);

test('the choice is a named group whose price, notice and key warning are its description', async () => {
  const m = await mount({ settings: { providerId: scribe } });
  const group = () => m.h.target.querySelector<HTMLElement>(`${card} fieldset`)!;
  const required = 'A key is required. Select Add key to paste one or find a saved key.';
  try {
    await m.hosted();
    expect(group().querySelector('legend')!.textContent).toBe('Scribe mode');
    expect(m.radios().every(input => group().contains(input) && input.name === m.radios()[0].name && input.name !== '')).toBe(true);
    expect(m.description(group())).toEqual([regularRate, required]);
    // It stands above the switch that holds for both modes.
    const order = [...m.h.target.querySelectorAll(`${card} fieldset, ${card} [role="switch"]`)].map(node => node.tagName);
    expect(order).toEqual(['FIELDSET', 'BUTTON']);
    m.spoken.length = 0;
    await m.choose('live');
    expect(m.spoken.filter(words => words === notice)).toEqual([notice]);
    expect(m.description(group())).toEqual([liveRate, notice, required]);
    await m.external({ hostedFallback: { model: 'parakeet-v3-q8-0' } });
    expect(m.description(group())).toEqual([liveRate, notice, 'Add a key to use Hosted.']);
    await m.external({ providerKeySaved: scribeKey, providerKeyStatuses: { 'elevenlabs-scribe-v2': 'invalid' } });
    expect(m.description(group())).toEqual([liveRate, notice, 'Check or replace this key to use Hosted.']);
    await m.external({ providerKeyStatuses: { 'elevenlabs-scribe-v2': 'valid' } });
    expect(m.description(group())).toEqual([liveRate, notice]);
    expect(m.spoken.filter(words => words === notice)).toEqual([notice]);
  } finally { await m.h.cleanup(); }
}, 60_000);

// happy-dom sends key events but has no native radio keys. This adds what a browser does when nothing prevents a key.
test('the native keys of the choice reach it, and each change saves once', async () => {
  const m = await mount({ settings: { providerId: scribe, providerKeySaved: scribeKey } });
  async function key(name: string, change?: HostedMode) {
    const event = new m.h.window.KeyboardEvent('keydown', { key: name, bubbles: true, cancelable: true });
    m.h.window.document.activeElement!.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(false);
    if (change) {
      m.radio(change).focus();
      m.radio(change).checked = true;
      m.radio(change).dispatchEvent(new m.h.window.Event('input', { bubbles: true }));
      m.radio(change).dispatchEvent(new m.h.window.Event('change', { bubbles: true }));
    }
    await m.settle();
  }
  try {
    await m.hosted();
    expect(m.radios().map(input => input.tabIndex)).toEqual([0, 0]);
    m.radio('regular').focus();
    await key('Tab');
    await key('ArrowRight', 'live');
    expectCard(m, 'live');
    expect(m.focused()).toBe('Live');
    await key('ArrowLeft', 'regular');
    expectCard(m, 'regular');
    m.radio('live').focus();
    await key(' ', 'live');
    expectCard(m, 'live');
    expect(m.writes.map(({ patch }) => patch)).toEqual([{ scribeMode: 'live' }, { scribeMode: 'regular' }, { scribeMode: 'live' }]);
  } finally { await m.h.cleanup(); }
}, 60_000);

// Keep: a stored Live must never start to stream without its notice in the place where the user switches.
test.each(['hosted', 'local'] as const)('Use model from a %s source shows the notice of a stored Live and keeps the mode', async (transcriptionSource) => {
  const m = await mount({ settings: { transcriptionSource, providerKeySaved: { [groq]: true, ...scribeKey }, scribeMode: 'live' } });
  try {
    await m.hosted();
    const use = m.one(`${card} .use-model`);
    expect(use.getAttribute('aria-label')).toBe('Use model Scribe v3 Live');
    expect(m.description(use)).toContain(notice);
    await m.click(`${card} .use-model`);
    if (transcriptionSource === 'local') {
      expect(m.writes).toEqual([]);
      expect(m.description(m.one('dialog[open]'))[0]).toContain(notice);
      await m.click('dialog[open] button:last-child');
    }
    expect(m.writes.map(({ patch }) => patch)).toEqual([{ providerId: scribe, transcriptionSource: 'hosted' }]);
    expectCard(m, 'live');
    expect(m.pair()).toBe(pair('ElevenLabs Scribe v3 Live'));
  } finally { await m.h.cleanup(); }
}, 60_000);

test.each(['live', 'regular'] as const)('the switch from Local to Hosted names and explains a stored %s mode', async (scribeMode) => {
  const live = scribeMode === 'live';
  const name = live ? 'Scribe v3 Live' : 'Scribe v3';
  const m = await mount({ setup: 2, settings: { transcriptionSource: 'local', providerId: scribe, providerKeySaved: scribeKey, scribeMode } });
  try {
    expect(m.text('#setup-hosted')).toBe(`Hosted · ElevenLabs ${name}`);
    await m.click('#setup-hosted');
    const dialog = m.h.target.querySelector<HTMLElement>('dialog[open]')!;
    const [detail] = m.description(dialog);
    expect(detail).toContain(`Echo will upload future recordings to ElevenLabs for ${name}.`);
    expect(detail.includes(notice)).toBe(live);
    await m.click('dialog[open] button:last-child');
    expect(m.writes.map(({ patch }) => patch)).toEqual([{ transcriptionSource: 'hosted' }]);
    expect(m.read().scribeMode).toBe(scribeMode);
    expect(m.shows(`Hosted selected. New recordings go to ElevenLabs ${name}.${live ? ` ${notice}` : ''}`)).toBe(true);
  } finally { await m.h.cleanup(); }
}, 60_000);

test.each(['live', 'regular'] as const)('Setup names, prices and explains a stored %s mode before and after Scribe is chosen', async (scribeMode) => {
  const live = scribeMode === 'live';
  const name = live ? 'ElevenLabs Scribe v3 Live' : 'ElevenLabs Scribe v3';
  const m = await mount({ setup: 2, settings: { providerId: deepgram, scribeMode } });
  try {
    const tile = m.one(card);
    expect(tile.getAttribute('aria-label')).toBe(name);
    const [facts] = m.description(tile);
    expect(facts).toContain(live ? liveRate : regularRate);
    expect(facts).not.toContain(live ? regularRate : liveRate);
    expect(facts.includes(notice)).toBe(live);
    // Setup has no choice of its own.
    expect(m.choices()).toEqual([]);
    await m.click(card);
    expect(m.writes.map(({ patch }) => patch)).toEqual([{ providerId: scribe }]);
    expect(m.read().scribeMode).toBe(scribeMode);
    expect(m.shows(`Hosted selected. New recordings go to ${name}.${live ? ` ${notice}` : ''}`)).toBe(true);
    expect(m.text('#setup-hosted')).toBe(`Hosted · ${name}`);
  } finally { await m.h.cleanup(); }
}, 60_000);

test('the notice about the move from Scribe v2 names and prices the stored mode', async () => {
  for (const scribeMode of ['live', 'regular'] as const) {
    const live = scribeMode === 'live';
    const m = await mount({ settings: { providerId: scribe, movedFromScribeV2: true, providerKeySaved: scribeKey, scribeMode } });
    try {
      const moved = m.text('section[aria-labelledby="notice-scribe"]')!;
      expect(moved).toContain(`so Echo changed your Hosted model to ${live ? 'Scribe v3 Live' : 'Scribe v3'}.`);
      expect(moved).toContain(live ? `${liveRate} ${notice}` : regularRate);
      expect(moved).not.toContain(live ? regularRate : liveRate);
      await m.click('section[aria-labelledby="notice-scribe"] button');
      expect(m.writes.map(({ patch }) => patch)).toEqual([{ providerId: scribe }]);
      expect(m.read().scribeMode).toBe(scribeMode);
    } finally { await m.h.cleanup(); }
  }
}, 60_000);

/** A stored Live that is not in force shows as Regular, with no choice and no notice. */
async function expectNoLive(m: Dashboard) {
  await m.hosted();
  expect(m.choices()).toEqual([]);
  expect(m.shows('Scribe mode')).toBe(false);
  expect(m.pair()).toBe(pair('ElevenLabs Scribe v3'));
  expect(m.one(card).getAttribute('aria-label')).toBe('ElevenLabs Scribe v3');
  expect(m.facts().at(-1)).toBe(regularRate);
  expect(m.text('section[aria-labelledby="notice-scribe"]')).toContain(regularRate);
  expect([m.shows(notice), m.shows(liveRate), m.shows('Scribe v3 Live')]).toEqual([false, false, false]);
}

// Keep: Live runs only on a Mac, and native records Regular elsewhere. A platform that is not known is not a Mac.
test.each(['windows', 'linux', 'unnamed', 'unread'] as const)('with the platform %s a stored Live shows as Regular and nothing saves the mode', async (platform) => {
  const settings = { providerId: scribe, providerKeySaved: scribeKey, movedFromScribeV2: true, scribeMode: 'live' } as const;
  const m = await mount({ platform, settings });
  let setup: Dashboard | undefined;
  try {
    await expectNoLive(m);
    expect(m.text(card)).toContain(retention);
    expect(m.writes).toEqual([]);
    await m.h.cleanup();
    setup = await mount({ platform, setup: 2, settings });
    expect(setup.text('#setup-hosted')).toBe('Hosted · ElevenLabs Scribe v3');
    expect(setup.description(setup.one(card))[0]).toContain(regularRate);
    expect([setup.shows(notice), setup.shows(liveRate), setup.shows('Scribe v3 Live')]).toEqual([false, false, false]);
    expect(setup.writes).toEqual([]);
    expect(setup.read().scribeMode).toBe('live');
  } finally { await (setup ?? m).h.cleanup(); }
}, 60_000);

// Keep: native streams here, so Settings must say so and offer the way back, although it never learned the platform.
test.each(['failed', 'pending'] as const)('with a %s read of the permissions, a snapshot that says Live gives the name, the price, the notice and the way back', async (permissionRead) => {
  const settings = { providerId: scribe, providerKeySaved: scribeKey, movedFromScribeV2: true, scribeMode: 'live' } as const;
  const m = await mount({ permissionRead, settings });
  let other: Dashboard | undefined;
  try {
    expect(m.live()).toBe(true);
    await m.hosted();
    expect(m.choices()).toEqual(['Regular', 'Live']);
    expectCard(m, 'live');
    expect(m.pair()).toBe(pair('ElevenLabs Scribe v3 Live'));
    expect(m.text('section[aria-labelledby="notice-scribe"]')).toContain(`${liveRate} ${notice}`);
    await m.choose('regular');
    expect(m.writes).toEqual([{ expectedRevision: 7, patch: { scribeMode: 'regular' } }]);
    // Nothing says Mac any more, so the choice goes with the Live it ended.
    expect(m.live()).toBe(false);
    expect(m.shows(saveFailed)).toBe(false);
    await expectNoLive(m);
    expect(m.writes).toHaveLength(1);
    await m.h.cleanup();
    other = await mount({ permissionRead, platform: 'windows', settings });
    expect(other.live()).toBe(false);
    await expectNoLive(other);
    expect(other.writes).toEqual([]);
  } finally { await (other ?? m).h.cleanup(); }
}, 60_000);

// Keep: the dashboard decides from the settings, native from its own. They must say the same.
test('the pair names Live exactly when the native snapshot says that Live is in force', async () => {
  const seen: boolean[] = [];
  for (const platform of ['macos', 'windows', 'linux'] as const) {
    const m = await mount({ platform, settings: { providerKeySaved: { [groq]: true, ...scribeKey } } });
    try {
      await m.hosted();
      for (const transcriptionSource of ['hosted', 'local'] as const) for (const providerId of [scribe, groq] as const) {
        for (const scribeMode of ['live', 'regular'] as const) {
          await m.external({ transcriptionSource, providerId, scribeMode });
          expect(m.pair()!.includes('Scribe v3 Live')).toBe(m.live());
          seen.push(m.live());
        }
      }
    } finally { await m.h.cleanup(); }
  }
  expect(seen.filter(Boolean)).toHaveLength(1);
}, 60_000);
