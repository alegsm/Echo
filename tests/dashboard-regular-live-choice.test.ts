import { expect, test } from 'bun:test';
import type { HTMLButtonElement, HTMLElement, HTMLInputElement } from 'happy-dom';
import { defaultSettings, type EchoSettings, type HostedMode } from '../src/lib/core/settings';
import { clientHarness } from './helpers/mount-svelte';
import { companies, nativeKeys } from './helpers/native-keys';

const groq = 'groq-whisper-turbo', deepgram = 'deepgram-nova-3', scribe = 'elevenlabs-scribe-v3';
/** What the page says about each model that has a Live version, and where its mode is stored. */
const models = {
  [scribe]: {
    id: scribe, card: `#provider-${scribe}`, field: 'scribeMode', legend: 'Scribe mode', company: 'ElevenLabs', name: 'Scribe v3',
    // ElevenLabs keeps one key for all its models, under the ID of the model Echo offered first.
    account: 'elevenlabs-scribe-v2', refusal: 'scribe_live_unavailable', option: 'scribeKeepFillers',
    notice: 'Scribe v3 Live sends audio to ElevenLabs as you speak. ElevenLabs bills every second, including silence. Phrasebook terms cost extra.',
    regularRate: '$0.20 per audio hour. Key terms from Phrasebook add 20%.',
    liveRate: '$0.22 per audio hour, billed per second.'
  },
  [deepgram]: {
    id: deepgram, card: `#provider-${deepgram}`, field: 'deepgramMode', legend: 'Nova-3 mode', company: 'Deepgram', name: 'Nova-3',
    account: deepgram, refusal: 'deepgram_live_unavailable', option: 'deepgramShareAudio',
    notice: 'Nova-3 Live sends audio to Deepgram as you speak, including silence. Deepgram bills per second of processed audio. Phrasebook terms cost extra.',
    regularRate: '$0.26 per audio hour in one language ($0.0043 per minute) or $0.31 multilingual ($0.0052 per minute). Key terms from Phrasebook add $0.0013 per minute.',
    liveRate: '$0.29 per audio hour in one language ($0.0048 per minute) or $0.35 multilingual ($0.0058 per minute), billed per second. Key terms from Phrasebook add $0.0013 per minute. Checked 2026-12-26.'
  }
} as const;
type Model = (typeof models)[keyof typeof models];
const both = [models[scribe], models[deepgram]] as const;
const ids = [scribe, deepgram] as const;
const otherThan = (model: Model) => both.find(other => other !== model)!;
const label = (model: Model, mode: HostedMode) => `${model.company} ${model.name}${mode === 'live' ? ' Live' : ''}`;
const sharing = 'Share audio for training is on for Deepgram.';
const retention = "Zero retention requires an ElevenLabs enterprise account. Echo doesn't request it.";
const saveFailed = 'Setting could not be saved. Try again.';
const pair = (model: string) => `Next recording · Hosted model ${model} → Local fallback None`;

type Platform = 'macos' | 'windows' | 'linux' | 'unnamed' | 'unread';
type Options = {
  /** The card that the helpers below look at. */
  model?: Model;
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
  const live = () => platform === 'macos' && settings.transcriptionSource === 'hosted'
    && both.some(({ id, field }) => settings.providerId === id && settings[field] === 'live');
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
          for (const { field, refusal } of both) if (args.patch[field] === 'live' && platform !== 'macos') throw refusal;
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
  const word = (input: HTMLInputElement) => input.closest('label')!.textContent.trim();
  /** The choice and the facts on one card. */
  function on({ card }: Model) {
    const radio = (mode: string) => h.target.querySelector<HTMLInputElement>(`${card} input[type="radio"][value="${mode}"]`)!;
    const radios = () => [...h.target.querySelectorAll<HTMLInputElement>(`${card} input[type="radio"]`)];
    return {
      radio, radios,
      group: () => h.target.querySelector<HTMLElement>(`${card} fieldset`)!,
      /** The labels of all choices, and of the checked ones. */
      choices: () => radios().map(word),
      checked: () => radios().filter(input => input.checked).map(word),
      /** Clicks a choice the way a user does, and looks at the screen before native has answered. */
      async choose(mode: HostedMode, during?: () => void | Promise<void>) {
        radio(mode).focus();
        await this.point(mode, during);
      },
      /** WebKit leaves the focus where it was when a mouse chooses a radio button. */
      async point(mode: HostedMode, during?: () => void | Promise<void>) {
        radio(mode).click();
        h.flush();
        await during?.();
        await settle();
      },
      facts: () => [...h.target.querySelectorAll(`${card} .model-facts li`)].map(item => item.textContent)
    };
  }
  function focused() {
    const node = h.window.document.activeElement as unknown as HTMLInputElement;
    return node.type === 'radio' ? word(node) : node.getAttribute('aria-label') ?? node.tagName;
  }
  async function click(selector: string) {
    one(selector).focus();
    one(selector).click();
    await settle();
  }
  return {
    ...on(options.model ?? models[scribe]), on,
    h, native, calls, writes, spoken, settle, click, one, text, live, read: () => settings, revision: () => revision,
    hosted: async () => { await click('nav [aria-label="Transcription"]'); await click('[data-section="hosted"]'); },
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

/** The card of a model names, prices and explains the mode that is stored for it. */
function expectCard(m: Dashboard, model: Model, mode: HostedMode) {
  const live = mode === 'live';
  const card = m.on(model);
  expect(card.checked()).toEqual([live ? 'Live' : 'Regular']);
  expect(m.one(model.card).getAttribute('aria-label')).toBe(label(model, mode));
  expect(card.facts().at(-1)).toBe(live ? model.liveRate : model.regularRate);
  expect(m.shows(model.regularRate)).toBe(!live);
  expect(m.shows(model.liveRate)).toBe(live);
  expect(m.shows(model.notice)).toBe(live);
  // Only ElevenLabs offers zero retention to some accounts.
  expect(m.text(model.card)!.includes(retention)).toBe(model.id === scribe);
}

// Keep: this click turns on a paid mode that streams. It must save the mode, nothing else, and touch no key.
test.each(ids)('Live and Regular of %s each save the mode alone, while another model is in use and no key is saved for this one', async (id) => {
  const model = models[id];
  const m = await mount({ model });
  try {
    await m.hosted();
    expectCard(m, model, 'regular');
    expect(m.choices()).toEqual(['Regular', 'Live']);
    m.calls.length = 0;
    await m.choose('live');
    expect(m.writes).toEqual([{ expectedRevision: 7, patch: { [model.field]: 'live' } }]);
    expectCard(m, model, 'live');
    expectCard(m, otherThan(model), 'regular');
    await m.choose('regular');
    expect(m.writes.slice(1)).toEqual([{ expectedRevision: 8, patch: { [model.field]: 'regular' } }]);
    expectCard(m, model, 'regular');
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

// Keep: both cards are on one page, so a shared name, ID or setting would change or describe the wrong model.
test.each(ids)('with %s active, each model has its own choice, name, price and notice', async (id) => {
  const model = models[id], other = otherThan(model);
  const m = await mount({ model, settings: { providerId: id, providerKeySaved: { [models[scribe].account]: true, [models[deepgram].account]: true } } });
  const unique = (values: string[]) => expect(new Set(values).size).toBe(values.length);
  try {
    await m.hosted();
    for (const [chosen, mode] of [[model, 'live'], [other, 'live'], [model, 'regular'], [other, 'regular']] as const) {
      m.spoken.length = 0;
      const before = m.on(otherThan(chosen)).checked();
      await m.on(chosen).choose(mode);
      expect(m.writes.at(-1)!.patch).toEqual({ [chosen.field]: mode });
      expect(m.on(otherThan(chosen)).checked()).toEqual(before);
      for (const each of both) {
        const stored = m.read()[each.field];
        expectCard(m, each, stored);
        expect(m.description(m.on(each).group())).toEqual(stored === 'live' ? [each.liveRate, each.notice] : [each.regularRate]);
      }
      expect(m.spoken.filter(words => both.some(({ notice }) => notice === words))).toEqual(mode === 'live' ? [chosen.notice] : []);
      expect(m.pair()).toBe(pair(label(model, m.read()[model.field])));
      // The button of the model that is not active tells what choosing it would start.
      const use = m.description(m.one(`${other.card} .use-model`));
      expect(use.filter(words => both.some(({ notice }) => notice === words))).toEqual(m.read()[other.field] === 'live' ? [other.notice] : []);
      unique([...m.h.target.querySelectorAll('[id]')].map(node => node.id));
      unique(both.map(each => m.on(each).radios()[0].name));
    }
    expect(m.writes).toHaveLength(4);
    expect(m.read()).toMatchObject({ providerId: id, transcriptionSource: 'hosted', deepgramShareAudio: false, scribeKeepFillers: false });
  } finally { await m.h.cleanup(); }
}, 60_000);

test.each(ids)('a stored Live of %s survives navigation, another model, a Local round trip and a restart, and a new install has Regular', async (id) => {
  const model = models[id];
  const m = await mount({ model, settings: { providerId: id, providerKeySaved: { [groq]: true, [model.account]: true } } });
  let restarted: Dashboard | undefined;
  try {
    expect(defaultSettings[model.field]).toBe('regular');
    await m.hosted();
    await m.choose('live');
    expect(m.pair()).toBe(pair(label(model, 'live')));
    await m.click('nav [aria-label="History"]');
    await m.hosted();
    expectCard(m, model, 'live');
    await m.click(`#provider-${groq} .use-model`);
    expect(m.pair()).toBe(pair('Groq Whisper Large v3 Turbo'));
    expectCard(m, model, 'live');
    await m.external({ transcriptionSource: 'local' });
    expect(m.pair()).toStartWith('Next recording · Local · ');
    expectCard(m, model, 'live');
    await m.external({ transcriptionSource: 'hosted', providerId: id });
    expect(m.pair()).toBe(pair(label(model, 'live')));
    // Installing a local model keeps this one, so its name stands there too.
    await m.click('[data-section="local"]');
    expect(m.shows(`Installing a model keeps ${label(model, 'live')} selected.`)).toBe(true);
    const settings = m.read();
    await m.h.cleanup();
    restarted = await mount({ model, settings });
    await restarted.hosted();
    expectCard(restarted, model, 'live');
    expect(restarted.pair()).toBe(pair(label(model, 'live')));
    expect(restarted.writes).toEqual([]);
    await restarted.choose('regular');
    expectCard(restarted, model, 'regular');
    expect(restarted.pair()).toBe(pair(label(model, 'regular')));
  } finally { await (restarted ?? m).h.cleanup(); }
}, 60_000);

// Keep: the choice shows what is stored and never what was asked for.
test.each(ids)('the choice of %s shows the stored mode while a save runs, and the lock stops a second one', async (id) => {
  const model = models[id];
  const m = await mount({ model, settings: { providerId: id, providerKeySaved: { [model.account]: true } } });
  try {
    await m.hosted();
    for (const [stored, next] of [['regular', 'live'], ['live', 'regular']] as const) {
      const release = m.hold();
      await m.choose(next, async () => {
        expectCard(m, model, stored);
        expect(both.flatMap(each => m.on(each).radios()).map(input => input.disabled)).toEqual([true, true, true, true]);
        await m.settle();
        expectCard(m, model, stored);
        m.radio(next).click();
        m.dropFocus();
        release();
      });
      expectCard(m, model, next);
      expect(m.focused()).toBe(next === 'live' ? 'Live' : 'Regular');
      expect(m.group().contains(m.h.window.document.activeElement)).toBe(true);
    }
    expect(m.writes).toHaveLength(2);
  } finally { await m.h.cleanup(); }
}, 60_000);

// Keep: a mouse choice must not pull the focus, and the page with it, to the group.
test.each(ids.flatMap(id => [[id, 'page'], [id, 'other card']] as const))('a mouse choice on %s with the focus on the %s does not take the focus, saved or not', async (id, start) => {
  const model = models[id];
  const m = await mount({ model, settings: { providerId: id, providerKeySaved: { [model.account]: true } } });
  try {
    await m.hosted();
    for (const saved of [true, false]) {
      m.fail(saved ? undefined : 'storage unavailable');
      m.dropFocus();
      if (start === 'other card') m.on(otherThan(model)).radio('regular').focus();
      // The lock drops the focus of the other card's choice.
      await m.point(saved ? 'live' : 'regular', () => { if (start === 'other card') m.dropFocus(); });
      expectCard(m, model, 'live');
      expect(m.alerts()).toEqual(saved ? [] : [saveFailed]);
      expect(m.focused()).toBe('BODY');
    }
  } finally { await m.h.cleanup(); }
}, 60_000);

test.each(ids)('the choice of %s obeys the lock of the other Hosted settings', async (id) => {
  const model = models[id];
  const m = await mount({ model, settings: { providerId: id, providerKeySaved: { [model.account]: true } } });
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
    m.one(`${model.card} [role="switch"]`).click();
    m.h.flush();
    expect(locked()).toEqual([true, true, true]);
    release();
    await m.settle();
    expect(m.writes.map(({ patch }) => patch)).toEqual([{ [model.option]: true }]);
    expectCard(m, model, 'regular');
  } finally { await m.h.cleanup(); }
}, 60_000);

// Keep: after a failure the screen shows the stored mode, one message and the focus where the user left it.
test.each(both.flatMap(({ id, refusal }) => ([
  ['dictation_busy', 'live'], [refusal, 'live'], ['storage unavailable', 'regular'], ['stale revision', 'live']
] as const).map(([code, next]) => [code, id, next] as const)))('a save that fails with "%s" keeps the stored mode of %s', async (code, id, next) => {
  const model = models[id];
  const stored = next === 'live' ? 'regular' : 'live';
  const m = await mount({ model, settings: { providerId: id, providerKeySaved: { [model.account]: true }, [model.field]: stored } });
  try {
    await m.hosted();
    if (code === 'stale revision') await m.external({ pasteAfterTranscription: false }, false);
    else m.fail(code);
    m.spoken.length = 0;
    await m.choose(next, m.dropFocus);
    expect(m.writes).toEqual([{ expectedRevision: 7, patch: { [model.field]: next } }]);
    expectCard(m, model, stored);
    expect(m.alerts()).toEqual([saveFailed]);
    expect(m.spoken).toEqual([saveFailed]);
    expect(m.focused()).toBe(stored === 'live' ? 'Live' : 'Regular');
    expect(m.group().contains(m.h.window.document.activeElement)).toBe(true);
    // Native can answer before the browser drops the focus. It must not stay on the refused choice.
    if (code !== 'stale revision') {
      await m.choose(next);
      expect(m.alerts()).toEqual([saveFailed]);
      expect(m.focused()).toBe(stored === 'live' ? 'Live' : 'Regular');
    }
    // The next try starts clean, and focus that has moved on stays where it is.
    m.fail();
    await m.choose(next, () => m.one('nav [aria-label="History"]').focus());
    expectCard(m, model, next);
    expect(m.alerts()).toEqual([]);
    expect(m.focused()).toBe('History');
  } finally { await m.h.cleanup(); }
}, 60_000);

test.each(ids)('a mode of %s that was stored although its reply was lost shows without an error', async (id) => {
  const model = models[id];
  const m = await mount({ model, settings: { providerId: id, providerKeySaved: { [model.account]: true } } });
  try {
    await m.hosted();
    m.fail('engine_shutdown_failed', true);
    await m.choose('live');
    expect(m.read()[model.field]).toBe('live');
    expectCard(m, model, 'live');
    expect(m.alerts()).toEqual([]);
    // Another window's choice shows as well.
    m.fail();
    await m.external({ [model.field]: 'regular' });
    expectCard(m, model, 'regular');
  } finally { await m.h.cleanup(); }
}, 60_000);

test.each(ids)('the choice of %s is a named group whose price, notice and key warning are its description', async (id) => {
  const model = models[id];
  const { regularRate, liveRate, notice, account } = model;
  const m = await mount({ model, settings: { providerId: id } });
  const required = 'A key is required. Select Add key to paste one or find a saved key.';
  // No state of the key takes the choice away.
  const described = () => { expect(m.radios().map(input => input.disabled)).toEqual([false, false]); return m.description(m.group()); };
  try {
    await m.hosted();
    expect(m.group().querySelector('legend')!.textContent).toBe(model.legend);
    expect(m.radios().every(input => m.group().contains(input) && input.name === m.radios()[0].name && input.name !== '')).toBe(true);
    expect(described()).toEqual([regularRate, required]);
    // It stands above the switch that holds for both modes.
    const order = [...m.h.target.querySelectorAll(`${model.card} fieldset, ${model.card} [role="switch"]`)].map(node => node.tagName);
    expect(order).toEqual(['FIELDSET', 'BUTTON']);
    m.spoken.length = 0;
    await m.choose('live');
    expect(m.spoken.filter(words => words === notice)).toEqual([notice]);
    expect(described()).toEqual([liveRate, notice, required]);
    await m.external({ hostedFallback: { model: 'parakeet-v3-q8-0' } });
    expect(described()).toEqual([liveRate, notice, 'Add a key to use Hosted.']);
    await m.external({ providerKeySaved: { [account]: true }, providerKeyStatuses: { [account]: 'invalid' } });
    expect(described()).toEqual([liveRate, notice, 'Check or replace this key to use Hosted.']);
    await m.external({ providerKeyStatuses: { [account]: 'valid' } });
    expect(described()).toEqual([liveRate, notice]);
    expect(m.spoken.filter(words => words === notice)).toEqual([notice]);
  } finally { await m.h.cleanup(); }
}, 60_000);

// happy-dom sends key events but has no native radio keys. This adds what a browser does when nothing prevents a key.
test.each(ids)('the native keys of the choice of %s reach it, and each change saves once', async (id) => {
  const model = models[id];
  const m = await mount({ model, settings: { providerId: id, providerKeySaved: { [model.account]: true } } });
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
    expectCard(m, model, 'live');
    expect(m.focused()).toBe('Live');
    await key('ArrowLeft', 'regular');
    expectCard(m, model, 'regular');
    m.radio('live').focus();
    await key(' ', 'live');
    expectCard(m, model, 'live');
    expect(m.writes.map(({ patch }) => patch)).toEqual([{ [model.field]: 'live' }, { [model.field]: 'regular' }, { [model.field]: 'live' }]);
  } finally { await m.h.cleanup(); }
}, 60_000);

// Keep: a stored Live must never start to stream without its notice in the place where the user switches.
test.each(ids.flatMap(id => [[id, 'hosted'], [id, 'local']] as const))('Use model for %s from a %s source shows the notice of a stored Live and keeps the mode', async (id, transcriptionSource) => {
  const model = models[id];
  const m = await mount({ model, settings: { transcriptionSource, providerKeySaved: { [groq]: true, [model.account]: true }, [model.field]: 'live' } });
  try {
    await m.hosted();
    const use = m.one(`${model.card} .use-model`);
    expect(use.getAttribute('aria-label')).toBe(`Use model ${model.name} Live`);
    expect(m.description(use)).toContain(model.notice);
    await m.click(`${model.card} .use-model`);
    if (transcriptionSource === 'local') {
      expect(m.writes).toEqual([]);
      expect(m.description(m.one('dialog[open]'))[0]).toContain(model.notice);
      await m.click('dialog[open] button:last-child');
    }
    expect(m.writes.map(({ patch }) => patch)).toEqual([{ providerId: id, transcriptionSource: 'hosted' }]);
    expectCard(m, model, 'live');
    expect(m.pair()).toBe(pair(label(model, 'live')));
  } finally { await m.h.cleanup(); }
}, 60_000);

const stored = ids.flatMap(id => [[id, 'live'], [id, 'regular']] as const);

test.each(stored)('the switch from Local to Hosted for %s names and explains a stored %s mode', async (id, mode) => {
  const model = models[id];
  const live = mode === 'live';
  const name = live ? `${model.name} Live` : model.name;
  // The other model has the other mode, which must not show.
  const m = await mount({ setup: 2, settings: { transcriptionSource: 'local', providerId: id, providerKeySaved: { [model.account]: true },
    [model.field]: mode, [otherThan(model).field]: live ? 'regular' : 'live' } });
  try {
    expect(m.text('#setup-hosted')).toBe(`Hosted · ${model.company} ${name}`);
    await m.click('#setup-hosted');
    const dialog = m.h.target.querySelector<HTMLElement>('dialog[open]')!;
    const [detail] = m.description(dialog);
    expect(detail).toContain(`Echo will upload future recordings to ${model.company} for ${name}.`);
    expect(detail.includes(model.notice)).toBe(live);
    expect(detail).not.toContain(otherThan(model).notice);
    await m.click('dialog[open] button:last-child');
    expect(m.writes.map(({ patch }) => patch)).toEqual([{ transcriptionSource: 'hosted' }]);
    expect(m.read()[model.field]).toBe(mode);
    expect(m.shows(`Hosted selected. New recordings go to ${model.company} ${name}.${live ? ` ${model.notice}` : ''}`)).toBe(true);
  } finally { await m.h.cleanup(); }
}, 60_000);

test.each(stored)('Setup names, prices and explains %s with a stored %s mode before and after it is chosen', async (id, mode) => {
  const model = models[id];
  const live = mode === 'live';
  const name = label(model, mode);
  const m = await mount({ model, setup: 2, settings: { providerId: otherThan(model).id, [model.field]: mode } });
  try {
    const tile = m.one(model.card);
    expect(tile.getAttribute('aria-label')).toBe(name);
    const [facts] = m.description(tile);
    expect(facts).toContain(live ? model.liveRate : model.regularRate);
    expect(facts).not.toContain(live ? model.regularRate : model.liveRate);
    expect(facts.includes(model.notice)).toBe(live);
    // Setup has no choice of its own.
    expect(both.flatMap(each => m.on(each).choices())).toEqual([]);
    await m.click(model.card);
    expect(m.writes.map(({ patch }) => patch)).toEqual([{ providerId: id }]);
    expect(m.read()[model.field]).toBe(mode);
    expect(m.shows(`Hosted selected. New recordings go to ${name}.${live ? ` ${model.notice}` : ''}`)).toBe(true);
    expect(m.text('#setup-hosted')).toBe(`Hosted · ${name}`);
  } finally { await m.h.cleanup(); }
}, 60_000);

// Keep: Live and training are two facts about the same audio. One must not hide the other.
test.each([['live', true], ['live', false], ['regular', true], ['regular', false]] as const)('Setup and the switch dialog show each notice that holds for Deepgram, with %s and sharing %p', async (mode, deepgramShareAudio) => {
  const { id, notice, account } = models[deepgram];
  const notices = [...(mode === 'live' ? [notice] : []), ...(deepgramShareAudio ? [sharing] : [])];
  const settings = { providerId: id, providerKeySaved: { [account]: true }, deepgramMode: mode, deepgramShareAudio } as const;
  const m = await mount({ setup: 2, settings: { ...settings, transcriptionSource: 'local' } });
  const shown = (words: string) => [notice, sharing].filter(each => words.includes(each));
  try {
    await m.click('#setup-hosted');
    expect(shown(m.description(m.one('dialog[open]'))[0])).toEqual(notices);
    await m.click('dialog[open] button:last-child');
    expect(m.shows(['Hosted selected. New recordings go to', `${label(models[deepgram], mode)}.`, ...notices].join(' '))).toBe(true);
    expect(shown(m.description(m.one(models[deepgram].card))[0])).toEqual(notices);
  } finally { await m.h.cleanup(); }
}, 60_000);

test('the notice about the move from Scribe v2 names and prices the stored mode', async () => {
  const { notice, liveRate, regularRate, account } = models[scribe];
  for (const scribeMode of ['live', 'regular'] as const) {
    const live = scribeMode === 'live';
    const m = await mount({ settings: { providerId: scribe, movedFromScribeV2: true, providerKeySaved: { [account]: true }, scribeMode,
      deepgramMode: live ? 'regular' : 'live' } });
    try {
      const moved = m.text('section[aria-labelledby="notice-scribe"]')!;
      expect(moved).toContain(`so Echo changed your Hosted model to ${live ? 'Scribe v3 Live' : 'Scribe v3'}.`);
      expect(moved).toContain(live ? `${liveRate} ${notice}` : regularRate);
      expect(moved).not.toContain(live ? regularRate : liveRate);
      expect(moved).not.toContain('Nova-3');
      await m.click('section[aria-labelledby="notice-scribe"] button');
      expect(m.writes.map(({ patch }) => patch)).toEqual([{ providerId: scribe }]);
      expect(m.read().scribeMode).toBe(scribeMode);
    } finally { await m.h.cleanup(); }
  }
}, 60_000);

/** A stored Live that is not in force shows as Regular on both cards, with no choice and no notice. */
async function expectNoLive(m: Dashboard, active: Model) {
  await m.hosted();
  expect(m.pair()).toBe(pair(label(active, 'regular')));
  for (const model of both) {
    expect(m.on(model).choices()).toEqual([]);
    expect(m.shows(model.legend)).toBe(false);
    expect(m.one(model.card).getAttribute('aria-label')).toBe(label(model, 'regular'));
    expect(m.on(model).facts().at(-1)).toBe(model.regularRate);
    expect([m.shows(model.notice), m.shows(model.liveRate), m.shows(`${model.name} Live`)]).toEqual([false, false, false]);
  }
  if (active.id === scribe) expect(m.text('section[aria-labelledby="notice-scribe"]')).toContain(active.regularRate);
}

/** Both models have a stored Live. Only Scribe v3 can come with the notice about its move. */
const bothLive = (model: Model): Partial<EchoSettings> => ({ providerId: model.id, providerKeySaved: { [model.account]: true },
  scribeMode: 'live', deepgramMode: 'live', ...(model.id === scribe && { movedFromScribeV2: true }) });

// Keep: Live runs only on a Mac, and native records Regular elsewhere. A platform that is not known is not a Mac.
test.each(ids.flatMap(id => (['windows', 'linux', 'unnamed', 'unread'] as const).map(platform => [platform, id] as const)))('with the platform %s a stored Live of %s shows as Regular and nothing saves the mode', async (platform, id) => {
  const model = models[id];
  const settings = bothLive(model);
  const m = await mount({ model, platform, settings });
  let setup: Dashboard | undefined;
  try {
    await expectNoLive(m, model);
    expect(m.text(models[scribe].card)).toContain(retention);
    expect(m.writes).toEqual([]);
    await m.h.cleanup();
    setup = await mount({ model, platform, setup: 2, settings });
    expect(setup.text('#setup-hosted')).toBe(`Hosted · ${label(model, 'regular')}`);
    for (const each of both) {
      expect(setup.description(setup.one(each.card))[0]).toContain(each.regularRate);
      expect([setup.shows(each.notice), setup.shows(each.liveRate), setup.shows(`${each.name} Live`)]).toEqual([false, false, false]);
    }
    expect(setup.writes).toEqual([]);
    expect(setup.read()).toMatchObject({ scribeMode: 'live', deepgramMode: 'live' });
  } finally { await (setup ?? m).h.cleanup(); }
}, 60_000);

// Keep: native streams here, so Settings must say so and offer the way back, although it never learned the platform.
test.each(ids.flatMap(id => (['failed', 'pending'] as const).map(permissionRead => [permissionRead, id] as const)))('with a %s read of the permissions, a snapshot that says Live for %s gives the name, the price, the notice and the way back', async (permissionRead, id) => {
  const model = models[id];
  const settings = bothLive(model);
  const m = await mount({ model, permissionRead, settings });
  let other: Dashboard | undefined;
  try {
    expect(m.live()).toBe(true);
    await m.hosted();
    expect(m.choices()).toEqual(['Regular', 'Live']);
    expectCard(m, model, 'live');
    expect(m.pair()).toBe(pair(label(model, 'live')));
    if (id === scribe) expect(m.text('section[aria-labelledby="notice-scribe"]')).toContain(`${model.liveRate} ${model.notice}`);
    await m.choose('regular');
    expect(m.writes).toEqual([{ expectedRevision: 7, patch: { [model.field]: 'regular' } }]);
    // Nothing says Mac any more, so the choice goes with the Live it ended.
    expect(m.live()).toBe(false);
    expect(m.shows(saveFailed)).toBe(false);
    await expectNoLive(m, model);
    expect(m.writes).toHaveLength(1);
    await m.h.cleanup();
    other = await mount({ model, permissionRead, platform: 'windows', settings });
    expect(other.live()).toBe(false);
    await expectNoLive(other, model);
    expect(other.writes).toEqual([]);
  } finally { await (other ?? m).h.cleanup(); }
}, 60_000);

// Keep: the dashboard decides from the settings, native from its own. They must say the same.
test('the pair names Live exactly when the native snapshot says that Live is in force', async () => {
  const seen: string[] = [];
  const modes = ['live', 'regular'] as const;
  for (const platform of ['macos', 'windows', 'linux'] as const) {
    const m = await mount({ platform, settings: { providerKeySaved: { [groq]: true, [models[scribe].account]: true, [deepgram]: true } } });
    try {
      await m.hosted();
      for (const transcriptionSource of ['hosted', 'local'] as const) for (const providerId of [scribe, deepgram, groq] as const) {
        for (const scribeMode of modes) for (const deepgramMode of modes) {
          await m.external({ transcriptionSource, providerId, scribeMode, deepgramMode });
          const model = both.find(({ id }) => id === providerId);
          const name = model ? label(model, m.live() ? 'live' : 'regular') : 'Groq Whisper Large v3 Turbo';
          if (transcriptionSource === 'hosted') expect(m.pair()).toBe(pair(name));
          expect(m.pair()!.includes('Live')).toBe(m.live());
          if (m.live()) seen.push(name);
        }
      }
    } finally { await m.h.cleanup(); }
  }
  expect(seen).toEqual(['ElevenLabs Scribe v3 Live', 'ElevenLabs Scribe v3 Live', 'Deepgram Nova-3 Live', 'Deepgram Nova-3 Live']);
}, 60_000);
